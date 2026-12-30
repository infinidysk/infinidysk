//! What a speed test may spend before it starts. A preview tells the user the route,
//! download limit, remaining quota, estimated cost and whether a block account needs
//! consent. [`admit`] checks a start request against the same rules.
//!
//! Nothing here does I/O or reads a secret. Quota numbers come from the live usage
//! counters the provider pools already charge; this module adds no counter of its own.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use infinidysk_nntp::{OpenPlan, QUIT_MAX_BYTES, Reserve, SETUP_ATTEMPT_MAX_BYTES, Usage};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::window::{MEASURED, WARMUP};
use super::{Route, Speed};
use crate::admin::Fail;
use crate::config::{self, QuotaPeriod, Settings};

/// The largest integer a JavaScript number holds exactly, `2^53 - 1`. A larger budget
/// would reach the UI rounded.
pub(crate) const MAX_BUDGET_BYTES: u64 = (1 << 53) - 1;
/// Time for ramping up and settling outside the two windows.
const SETTLE: Duration = Duration::from_secs(1);
/// Bytes allowed per BODY still owed when the window closes.
// ponytail: a fixed upper bound for one Usenet article with yEnc framing. Use the
// median declared size of the test manifest once the manifest records sizes.
const OWED_BODY_BYTES: u64 = 1_000_000;
/// An older speed does not predict the next test.
const COMPARABLE_FOR_MS: i64 = 30 * 86_400_000;
const MB: u64 = 1_000_000;

/// What a speed test of one saved provider would run under, computed when asked.
#[derive(Clone, Debug, PartialEq, Serialize, ToSchema)]
pub struct SpeedTestPreview {
    /// The settings `revision` this preview was computed from. A start sends it back.
    revision: Uuid,
    /// How a test would reach the provider now.
    route: Route,
    /// Connections the test sends requests on if every configured connection opens
    /// (configured connections minus the playback reserve).
    tested_connections: usize,
    /// Requests in flight per tested connection.
    depth: usize,
    /// Upper bound on the budget a test needs before it sends any BODY: one full
    /// pipeline for the saved connections (minus the playback reserve) and depth, one
    /// more article per tested connection, plus closing the sockets (or opening and
    /// closing them, whichever is larger). The runner refuses a budget below its own
    /// version of this floor. A full-capacity test needs room above this for the
    /// 12-second download.
    in_flight_bytes: u64,
    /// This entry or a likely sibling has a block quota, so a start needs `allow_block`.
    block_consent_required: bool,
    /// Bytes left before the tightest quota of this entry and its likely siblings; `null`
    /// when none has a quota. Other clients' use of the account is unknown.
    remaining_quota_bytes: Option<u64>,
    /// Likely bytes a speed test uses, from the latest speed on the same route; `null`
    /// when no comparable speed exists.
    estimate_bytes: Option<u64>,
    /// The download limit a test runs under unless the start ignores it; `null` for no
    /// limit.
    limit_mb_per_s: Option<u32>,
}

/// First enabled priority level in `settings`, or `None` when every provider is disabled.
pub(crate) fn primary_priority(settings: &Settings) -> Option<u32> {
    settings
        .providers
        .iter()
        .filter(|p| p.enabled)
        .map(|p| p.priority)
        .min()
}

/// Playback reserve role of `provider` given the settings' `primary` priority level.
pub(crate) const fn reserve_for(provider: &config::Provider, primary: Option<u32>) -> Reserve {
    if !provider.enabled {
        Reserve::None
    } else if matches!(primary, Some(level) if level == provider.priority) {
        Reserve::Primary
    } else {
        Reserve::Fallback
    }
}

/// Tested connections, effective depth and the upper-bound budget floor for a
/// full-capacity test of `provider` under `reserve`. The floor counts one full pipeline
/// plus one more article per tested connection, as the runner's pipeline check does,
/// at an upper-bound article size, so a budget the dialog accepts is never refused
/// there for want of room.
pub(crate) fn plan_shape(provider: &config::Provider, reserve: Reserve) -> (usize, usize, u64) {
    let configured = usize::from(provider.max_connections);
    let reserved = reserve.protected(configured);
    let tested = configured.saturating_sub(reserved);
    // One enabled connection has no spare for playback and runs at depth 1. A disabled
    // entry serves no playback and keeps its depth.
    let depth = if provider.enabled && configured <= 1 {
        1
    } else {
        crate::app::pipeline_depth(provider)
    };
    let bodies = (tested as u64)
        .saturating_mul(depth.saturating_add(1) as u64)
        .saturating_mul(OWED_BODY_BYTES);
    let quit = (tested as u64).saturating_mul(QUIT_MAX_BYTES);
    let pipeline = bodies.saturating_add(quit);
    let attempts = OpenPlan {
        connections: configured,
        parallel: 1,
        starts_per_second: 1,
    }
    .max_attempts() as u64;
    let open_and_close = attempts
        .saturating_mul(SETUP_ATTEMPT_MAX_BYTES)
        .saturating_add((configured as u64).saturating_mul(QUIT_MAX_BYTES));
    (tested, depth, pipeline.max(open_and_close))
}

/// Who a provider entry likely logs in as. Two entries likely share an account when the
/// usernames match and either the catalog profiles or the hostnames match. A backbone
/// alone never matches. An entry without a username matches nothing.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AccountKey {
    username: String,
    profile: Option<String>,
    host: String,
}

impl AccountKey {
    pub(crate) fn of(provider: &config::Provider) -> Self {
        Self {
            username: provider.username.trim().to_owned(),
            profile: provider
                .profile
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_owned),
            host: normalize_host(&provider.hostname),
        }
    }

    pub(crate) fn shares_account(&self, other: &Self) -> bool {
        !self.username.is_empty()
            && self.username == other.username
            && ((self.profile.is_some() && self.profile == other.profile)
                || (!self.host.is_empty() && self.host == other.host))
    }
}

/// Lowercase, without surrounding space or a trailing root dot.
fn normalize_host(hostname: &str) -> String {
    hostname.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// One saved entry of an account, enabled or not.
pub(crate) struct Member {
    pub(crate) id: Uuid,
    /// Has a block quota.
    pub(crate) block: bool,
    /// The live counter the entry's pools charge; it outlives pool rebuilds.
    pub(crate) usage: Arc<Usage>,
}

impl Member {
    fn of(provider: &config::Provider, usage: Arc<Usage>) -> Self {
        Self {
            id: provider.id,
            block: provider
                .quota
                .is_some_and(|q| q.period == QuotaPeriod::Block),
            usage,
        }
    }
}

/// A target entry and the saved entries that likely share its account.
pub(crate) struct Account {
    pub(crate) target: Member,
    pub(crate) siblings: Vec<Member>,
}

impl Account {
    /// The account of entry `target` in `providers`; `None` for an unknown id. `usage`
    /// returns an entry's live quota counter.
    pub(crate) fn of(
        providers: &[config::Provider],
        target: Uuid,
        usage: impl Fn(Uuid) -> Arc<Usage>,
    ) -> Option<Self> {
        let provider = providers.iter().find(|p| p.id == target)?;
        let key = AccountKey::of(provider);
        let siblings = providers
            .iter()
            .filter(|p| p.id != target && key.shares_account(&AccountKey::of(p)))
            .map(|p| Member::of(p, usage(p.id)))
            .collect();
        Some(Self {
            target: Member::of(provider, usage(target)),
            siblings,
        })
    }

    pub(crate) fn members(&self) -> impl Iterator<Item = &Member> {
        std::iter::once(&self.target).chain(&self.siblings)
    }

    /// A block quota on the target or a likely sibling needs the user's consent.
    pub(crate) fn block_consent_required(&self) -> bool {
        self.members().any(|m| m.block)
    }

    /// Bytes left now before the tightest quota of the account; `None` when no entry
    /// has one. `job_received` is what the running job has read from the target. The
    /// target's counter already holds those bytes; a sibling's does not, so they are
    /// taken off its allowance here. Read again before every admission.
    pub(crate) fn remaining_quota_bytes(&self, job_received: u64) -> Option<u64> {
        let left = |m: &Member, job: u64| {
            m.usage
                .cap()
                .map(|cap| cap.saturating_sub(m.usage.used()).saturating_sub(job))
        };
        std::iter::once(left(&self.target, 0))
            .chain(self.siblings.iter().map(|m| left(m, job_received)))
            .flatten()
            .min()
    }
}

/// Previews for every saved provider, enabled or not, keyed by provider id.
pub(crate) fn previews(
    settings: &Settings,
    revision: Uuid,
    route: Route,
    speeds: &HashMap<Uuid, Speed>,
    now_ms: i64,
    usage: impl Fn(Uuid) -> Arc<Usage>,
) -> HashMap<Uuid, SpeedTestPreview> {
    let limit_mb_per_s = settings.network.download_limit_mb_per_s;
    let primary = primary_priority(settings);
    settings
        .providers
        .iter()
        .filter_map(|p| {
            let account = Account::of(&settings.providers, p.id, &usage)?;
            let reserve = reserve_for(p, primary);
            let (tested_connections, depth, in_flight_bytes) = plan_shape(p, reserve);
            let preview = SpeedTestPreview {
                revision,
                route,
                tested_connections,
                depth,
                in_flight_bytes,
                block_consent_required: account.block_consent_required(),
                remaining_quota_bytes: account.remaining_quota_bytes(0),
                estimate_bytes: estimate_bytes(
                    p,
                    reserve,
                    speeds.get(&p.id),
                    route,
                    limit_mb_per_s,
                    now_ms,
                ),
                limit_mb_per_s,
            };
            Some((p.id, preview))
        })
        .collect()
}

/// Likely bytes one speed test of `provider` downloads: the timed schedule at the
/// latest comparable speed, held to `limit_mb_per_s`, plus every BODY that may still be
/// owed when the window closes, which cleanup reads. `None` without a positive speed on
/// `route` from the last 30 days; speeds saved before routes were recorded do not count.
///
/// A speed measured under a download limit says nothing above that limit, so it counts
/// only while the limit now is the same or lower. This is what the test likely spends,
/// not what it reserves: the start also holds budget room for every setup attempt and
/// every QUIT until it settles them, and that room is not downloaded.
pub(crate) fn estimate_bytes(
    provider: &config::Provider,
    reserve: Reserve,
    speed: Option<&Speed>,
    route: Route,
    limit_mb_per_s: Option<u32>,
    now_ms: i64,
) -> Option<u64> {
    let speed = speed.filter(|s| {
        s.route == Some(route)
            && now_ms.saturating_sub(s.at) <= COMPARABLE_FOR_MS
            && s.mb_per_s.is_finite()
            && s.mb_per_s > 0.0
            && s.limit_mb_per_s
                .is_none_or(|then| limit_mb_per_s.is_some_and(|now| now <= then))
    })?;
    let mut mb_per_s = speed.mb_per_s;
    if let Some(limit) = limit_mb_per_s {
        mb_per_s = mb_per_s.min(f64::from(limit));
    }
    #[allow(clippy::cast_precision_loss)] // MB is exact in an f64.
    let timed = mb_per_s * MB as f64 * (WARMUP + MEASURED + SETTLE).as_secs_f64();
    let (tested, depth, _) = plan_shape(provider, reserve);
    let owed = (tested as u64)
        .saturating_mul(depth as u64)
        .saturating_mul(OWED_BODY_BYTES);
    // `as` saturates: a positive finite rate gives a byte count in range.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let timed = timed.ceil() as u64;
    Some(timed.saturating_add(owed))
}

/// The body of `POST /api/v1/providers/{id}/speed-test`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SpeedTestRequest {
    /// Most bytes the test may download from this provider, `1..=2^53-1`. It is held to
    /// the remaining quota.
    budget_bytes: u64,
    /// The `revision` of the preview the user saw.
    revision: Uuid,
    /// Consent to spend a block quota of this provider or a likely sibling.
    #[serde(default)]
    allow_block: bool,
    /// Run this one test without the download limit.
    #[serde(default)]
    ignore_download_limit: bool,
}

/// Why a start request is refused before any network work.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Refusal {
    #[error(
        "expected a JSON object with budget_bytes, revision and the optional allow_block and ignore_download_limit"
    )]
    Body,
    #[error("budget_bytes must be a whole number from 1 to 9007199254740991")]
    Budget,
    #[error("the settings changed after this preview was read; read it again")]
    StaleRevision,
    #[error("no saved provider has this id")]
    NotFound,
    #[error(
        "this provider or one that likely shares its account has a block quota; confirm with allow_block to spend it"
    )]
    BlockConsent,
    #[error("the download quota of this provider or one that likely shares its account is used up")]
    QuotaUsedUp,
}

impl From<Refusal> for Fail {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::NotFound => Self::NotFound,
            Refusal::StaleRevision | Refusal::QuotaUsedUp => Self::Conflict(refusal.to_string()),
            Refusal::Body | Refusal::Budget | Refusal::BlockConsent => {
                Self::Bad(refusal.to_string())
            }
        }
    }
}

/// A start request that passed [`admit`], with what the runner needs to recheck it.
pub(crate) struct Admission {
    pub(crate) provider: config::Provider,
    pub(crate) nzb_user_agent: config::NzbUserAgent,
    pub(crate) route: Route,
    /// The requested budget, held to the remaining quota when admitted. Never raised.
    pub(crate) budget_bytes: u64,
    /// The download limit this run keeps; `None` for no limit or when ignored.
    pub(crate) limit_mb_per_s: Option<u32>,
    pub(crate) ignore_download_limit: bool,
    /// Live quota counters of the target and its likely siblings.
    pub(crate) account: Account,
}

/// Checks a start of provider `id` against `settings` at `revision`, before any network
/// work. Call it under the config read guard that `settings` and `revision` come from,
/// so no save lands between the check and the snapshot. `usage` returns an entry's live
/// quota counter.
pub(crate) fn admit(
    body: Result<Json<SpeedTestRequest>, JsonRejection>,
    id: Uuid,
    settings: &Settings,
    revision: Uuid,
    route: Route,
    usage: impl Fn(Uuid) -> Arc<Usage>,
) -> Result<Admission, Refusal> {
    let Ok(Json(request)) = body else {
        return Err(Refusal::Body);
    };
    if !(1..=MAX_BUDGET_BYTES).contains(&request.budget_bytes) {
        return Err(Refusal::Budget);
    }
    if request.revision != revision {
        return Err(Refusal::StaleRevision);
    }
    let provider = settings
        .providers
        .iter()
        .find(|p| p.id == id)
        .ok_or(Refusal::NotFound)?;
    let account = Account::of(&settings.providers, id, usage).ok_or(Refusal::NotFound)?;
    if account.block_consent_required() && !request.allow_block {
        return Err(Refusal::BlockConsent);
    }
    let budget_bytes = match account.remaining_quota_bytes(0) {
        Some(0) => return Err(Refusal::QuotaUsedUp),
        Some(left) => request.budget_bytes.min(left),
        None => request.budget_bytes,
    };
    Ok(Admission {
        provider: provider.clone(),
        nzb_user_agent: settings.queue.nzb_user_agent,
        route,
        budget_bytes,
        limit_mb_per_s: settings
            .network
            .download_limit_mb_per_s
            .filter(|_| !request.ignore_download_limit),
        ignore_download_limit: request.ignore_download_limit,
        account,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Provider, Quota};

    const GB: u64 = 1_000_000_000;
    const NOW: i64 = 1_800_000_000_000;

    fn provider(n: u128, username: &str, hostname: &str) -> Provider {
        Provider {
            id: Uuid::from_u128(n),
            hostname: hostname.to_owned(),
            username: username.to_owned(),
            ..Provider::default()
        }
    }

    const fn quota(gb: u32, period: QuotaPeriod) -> Quota {
        Quota {
            gb,
            period,
            reset_day: 1,
        }
    }

    /// Live counters by id, capped as [`crate::quota::Quotas::configure`] caps them.
    fn counters(providers: &[Provider]) -> HashMap<Uuid, Arc<Usage>> {
        providers
            .iter()
            .map(|p| {
                let usage = Arc::new(Usage::default());
                usage.set_cap(p.quota.map(|q| u64::from(q.gb) * GB));
                (p.id, usage)
            })
            .collect()
    }

    fn lookup(counters: &HashMap<Uuid, Arc<Usage>>) -> impl Fn(Uuid) -> Arc<Usage> {
        |id| Arc::clone(&counters[&id])
    }

    fn settings(providers: Vec<Provider>) -> Settings {
        Settings {
            providers,
            ..Settings::default()
        }
    }

    fn body(json: &str) -> Result<Json<SpeedTestRequest>, JsonRejection> {
        Json::from_bytes(json.as_bytes())
    }

    fn ids(account: &Account) -> Vec<Uuid> {
        account.siblings.iter().map(|m| m.id).collect()
    }

    #[test]
    fn likely_siblings_need_the_username_and_a_profile_or_hostname() {
        // Same profile and backbone as entry 2, which has another hostname.
        let mut target = provider(1, "user", "News.Example.com.");
        target.profile = Some("example".to_owned());
        target.backbone = Some("shared".to_owned());
        let mut by_profile = provider(2, "user", "eu.other.example");
        by_profile.profile = Some("example".to_owned());
        let mut disabled_same_host = provider(3, " user ", "news.example.com");
        disabled_same_host.enabled = false;
        let other_user = provider(4, "someone", "news.example.com");
        let mut same_backbone = provider(5, "user", "news.elsewhere.example");
        same_backbone.backbone = Some("shared".to_owned());
        let providers = vec![
            target,
            by_profile,
            disabled_same_host,
            other_user,
            same_backbone,
        ];
        let usage = counters(&providers);
        let account = Account::of(&providers, Uuid::from_u128(1), lookup(&usage))
            .expect("the target is saved");
        assert_eq!(ids(&account), [Uuid::from_u128(2), Uuid::from_u128(3)]);

        // Without a username nothing matches, not even the same hostname.
        let anonymous = vec![provider(1, "", "a.example"), provider(2, "", "a.example")];
        let usage = counters(&anonymous);
        let account = Account::of(&anonymous, Uuid::from_u128(1), lookup(&usage))
            .expect("the target is saved");
        assert!(account.siblings.is_empty());
        assert!(Account::of(&anonymous, Uuid::from_u128(9), lookup(&usage)).is_none());
    }

    #[test]
    fn the_preview_takes_the_tightest_quota_and_block_consent_from_siblings() {
        let mut target = provider(1, "user", "news.example.com");
        target.quota = Some(quota(100, QuotaPeriod::Monthly));
        let mut block = provider(2, "user", "news.example.com");
        block.quota = Some(quota(5, QuotaPeriod::Block));
        block.enabled = false;
        let unrelated = provider(3, "other", "news.example.com");
        let providers = vec![target, block, unrelated];
        let usage = counters(&providers);
        usage[&Uuid::from_u128(1)].set_used(10 * GB);
        usage[&Uuid::from_u128(2)].set_used(2 * GB);
        let mut settings = settings(providers);
        settings.network.download_limit_mb_per_s = Some(50);
        let revision = Uuid::from_u128(77);
        let previews = previews(
            &settings,
            revision,
            Route::Direct,
            &HashMap::new(),
            NOW,
            lookup(&usage),
        );
        assert_eq!(previews.len(), 3);
        let target = &previews[&Uuid::from_u128(1)];
        let default_in_flight = 8 * 5 * OWED_BODY_BYTES + 8 * QUIT_MAX_BYTES;
        assert_eq!(
            *target,
            SpeedTestPreview {
                revision,
                route: Route::Direct,
                tested_connections: 8,
                depth: 4,
                in_flight_bytes: default_in_flight,
                block_consent_required: true,
                remaining_quota_bytes: Some(3 * GB),
                estimate_bytes: None,
                limit_mb_per_s: Some(50),
            }
        );
        let unrelated = &previews[&Uuid::from_u128(3)];
        assert!(!unrelated.block_consent_required);
        assert_eq!(unrelated.remaining_quota_bytes, None);
        assert_eq!(
            serde_json::to_value(unrelated).ok(),
            Some(serde_json::json!({
                "revision": revision,
                "route": "direct",
                "tested_connections": 8,
                "depth": 4,
                "in_flight_bytes": default_in_flight,
                "block_consent_required": false,
                "remaining_quota_bytes": null,
                "estimate_bytes": null,
                "limit_mb_per_s": 50,
            }))
        );
        // A disabled entry keeps no playback reserve, so all 10 connections are tested.
        let disabled = &previews[&Uuid::from_u128(2)];
        assert_eq!(disabled.tested_connections, 10);
        assert_eq!(
            disabled.in_flight_bytes,
            10 * 5 * OWED_BODY_BYTES + 10 * QUIT_MAX_BYTES
        );
    }

    #[test]
    fn a_sibling_allowance_counts_the_job_bytes_its_counter_misses() {
        let mut target = provider(1, "user", "news.example.com");
        target.quota = Some(quota(10, QuotaPeriod::Monthly));
        let mut sibling = provider(2, "user", "news.example.com");
        sibling.quota = Some(quota(4, QuotaPeriod::Monthly));
        let providers = vec![target, sibling];
        let usage = counters(&providers);
        let account = Account::of(&providers, Uuid::from_u128(1), lookup(&usage))
            .expect("the target is saved");
        assert_eq!(account.remaining_quota_bytes(0), Some(4 * GB));
        // The job read 1 GB from the target: its counter has it, the sibling's does not.
        usage[&Uuid::from_u128(1)].set_used(GB);
        assert_eq!(account.remaining_quota_bytes(GB), Some(3 * GB));
        // A live change to a counter shows on the next read.
        usage[&Uuid::from_u128(1)].set_used(8 * GB);
        assert_eq!(account.remaining_quota_bytes(GB), Some(2 * GB));
        usage[&Uuid::from_u128(2)].set_used(9 * GB);
        assert_eq!(account.remaining_quota_bytes(GB), Some(0));
    }

    #[test]
    fn the_estimate_uses_a_recent_speed_on_the_same_route_held_to_the_limit() {
        let mut p = provider(1, "user", "news.example.com");
        p.max_connections = 4;
        p.pipeline_depth = 2;
        let speed = |route, at| Speed {
            mb_per_s: 100.0,
            at,
            route,
            ..Speed::default()
        };
        // Primary with 4 connections reserves 1 for playback, testing 3 at depth 2.
        let owed = 3 * 2 * OWED_BODY_BYTES;
        let recent = speed(Some(Route::Direct), NOW - 1000);
        // 13 s at 100 MB/s, then 6 owed bodies.
        assert_eq!(
            estimate_bytes(
                &p,
                Reserve::Primary,
                Some(&recent),
                Route::Direct,
                None,
                NOW
            ),
            Some(1_300_000_000 + owed)
        );
        assert_eq!(
            estimate_bytes(
                &p,
                Reserve::Primary,
                Some(&recent),
                Route::Direct,
                Some(10),
                NOW
            ),
            Some(130_000_000 + owed)
        );
        for unknown in [
            speed(Some(Route::Socks5), NOW),
            speed(None, NOW),
            speed(Some(Route::Direct), NOW - COMPARABLE_FOR_MS - 1),
        ] {
            assert_eq!(
                estimate_bytes(
                    &p,
                    Reserve::Primary,
                    Some(&unknown),
                    Route::Direct,
                    None,
                    NOW
                ),
                None
            );
        }
        assert_eq!(
            estimate_bytes(&p, Reserve::Primary, None, Route::Direct, None, NOW),
            None
        );
        p.max_connections = 1;
        assert_eq!(
            estimate_bytes(
                &p,
                Reserve::Primary,
                Some(&recent),
                Route::Direct,
                None,
                NOW
            ),
            Some(1_300_000_000 + OWED_BODY_BYTES),
            "one enabled connection runs at depth 1"
        );
        p.enabled = false;
        assert_eq!(
            estimate_bytes(&p, Reserve::None, Some(&recent), Route::Direct, None, NOW),
            Some(1_300_000_000 + 2 * OWED_BODY_BYTES),
            "a disabled entry keeps its depth on one connection"
        );
    }

    #[test]
    fn a_speed_held_to_a_limit_predicts_nothing_above_it() {
        let mut p = provider(1, "user", "news.example.com");
        p.max_connections = 4;
        p.pipeline_depth = 2;
        let owed = 3 * 2 * OWED_BODY_BYTES;
        let capped = Speed {
            mb_per_s: 10.0,
            at: NOW,
            route: Some(Route::Direct),
            limit_mb_per_s: Some(10),
            ..Speed::default()
        };
        let estimate = |limit| {
            estimate_bytes(
                &p,
                Reserve::Primary,
                Some(&capped),
                Route::Direct,
                limit,
                NOW,
            )
        };
        // The limit was removed or raised: the provider may be much faster now.
        assert_eq!(estimate(None), None);
        assert_eq!(estimate(Some(11)), None);
        // The same or a lower limit still holds the test.
        assert_eq!(estimate(Some(10)), Some(130_000_000 + owed));
        assert_eq!(estimate(Some(5)), Some(65_000_000 + owed));
        // A test that ignored the limit ran without one and stays comparable.
        let ignored = Speed {
            mb_per_s: 100.0,
            limit_mb_per_s: None,
            ignore_download_limit: Some(true),
            ..capped
        };
        assert_eq!(
            estimate_bytes(
                &p,
                Reserve::Primary,
                Some(&ignored),
                Route::Direct,
                None,
                NOW
            ),
            Some(1_300_000_000 + owed)
        );
    }

    #[test]
    fn plan_shape_accounts_for_fallback_reserve_and_setup_floor() {
        let mut fallback = provider(1, "user", "news.example.com");
        fallback.max_connections = 150;
        fallback.pipeline_depth = 16;
        let (tested, depth, in_flight) = plan_shape(&fallback, Reserve::Fallback);
        assert_eq!((tested, depth), (149, 16));
        assert_eq!(in_flight, 149 * 17 * OWED_BODY_BYTES + 149 * QUIT_MAX_BYTES);

        // With 2 primary connections at depth 1 (1 reserved, 1 tested), the floor is
        // one body in flight plus one more article, which tops setup + quit for both.
        let mut narrow = provider(2, "user", "news.example.com");
        narrow.max_connections = 2;
        narrow.pipeline_depth = 1;
        let (tested, depth, in_flight) = plan_shape(&narrow, Reserve::Primary);
        assert_eq!((tested, depth), (1, 1));
        assert_eq!(in_flight, 2 * OWED_BODY_BYTES + QUIT_MAX_BYTES);
        assert!(in_flight > 3 * SETUP_ATTEMPT_MAX_BYTES + 2 * QUIT_MAX_BYTES);

        // One enabled connection keeps no playback reserve and clamps depth to 1.
        let mut single = provider(3, "user", "news.example.com");
        single.max_connections = 1;
        single.pipeline_depth = 16;
        let (tested, depth, in_flight) = plan_shape(&single, Reserve::Primary);
        assert_eq!((tested, depth), (1, 1));
        assert_eq!(in_flight, 2 * OWED_BODY_BYTES + QUIT_MAX_BYTES);
    }

    #[test]
    fn a_start_needs_a_budget_and_the_revision_in_a_json_body() {
        let providers = vec![provider(1, "user", "news.example.com")];
        let usage = counters(&providers);
        let settings = settings(providers);
        let revision = Uuid::from_u128(77);
        let check = |json: &str| {
            admit(
                body(json),
                Uuid::from_u128(1),
                &settings,
                revision,
                Route::Direct,
                lookup(&usage),
            )
            .map(|a| a.budget_bytes)
        };
        let r = revision;
        let refused = [
            (String::new(), Refusal::Body),
            (format!(r#"{{"revision":"{r}"}}"#), Refusal::Body),
            (r#"{"budget_bytes":1}"#.to_owned(), Refusal::Body),
            (
                format!(r#"{{"budget_bytes":-1,"revision":"{r}"}}"#),
                Refusal::Body,
            ),
            (
                format!(r#"{{"budget_bytes":1.5,"revision":"{r}"}}"#),
                Refusal::Body,
            ),
            (
                format!(r#"{{"budget_bytes":1,"revision":"{r}","budget":2}}"#),
                Refusal::Body,
            ),
            (
                format!(r#"{{"budget_bytes":0,"revision":"{r}"}}"#),
                Refusal::Budget,
            ),
            (
                format!(r#"{{"budget_bytes":9007199254740992,"revision":"{r}"}}"#),
                Refusal::Budget,
            ),
            (
                format!(r#"{{"budget_bytes":1,"revision":"{}"}}"#, Uuid::nil()),
                Refusal::StaleRevision,
            ),
        ];
        for (json, refusal) in refused {
            assert_eq!(check(&json), Err(refusal), "{json}");
        }
        assert_eq!(
            check(&format!(
                r#"{{"budget_bytes":9007199254740991,"revision":"{r}"}}"#
            )),
            Ok(MAX_BUDGET_BYTES)
        );
        let unknown = admit(
            body(&format!(r#"{{"budget_bytes":1,"revision":"{r}"}}"#)),
            Uuid::from_u128(9),
            &settings,
            revision,
            Route::Direct,
            lookup(&usage),
        );
        assert_eq!(unknown.err(), Some(Refusal::NotFound));
    }

    #[test]
    fn a_start_needs_block_consent_and_quota_and_keeps_the_limit_unless_ignored() {
        let mut target = provider(1, "user", "news.example.com");
        target.enabled = false;
        target.quota = Some(quota(10, QuotaPeriod::Monthly));
        let mut block = provider(2, "user", "news.example.com");
        block.quota = Some(quota(5, QuotaPeriod::Block));
        let providers = vec![target, block];
        let usage = counters(&providers);
        let mut settings = settings(providers);
        settings.network.download_limit_mb_per_s = Some(40);
        settings.queue.nzb_user_agent = config::NzbUserAgent::Infinidysk;
        let revision = Uuid::from_u128(77);
        let start = |json: String| {
            admit(
                body(&json),
                Uuid::from_u128(1),
                &settings,
                revision,
                Route::Socks5,
                lookup(&usage),
            )
        };
        let request = |budget: u64, extra: &str| {
            format!(r#"{{"budget_bytes":{budget},"revision":"{revision}"{extra}}}"#)
        };
        assert_eq!(
            start(request(GB, "")).err(),
            Some(Refusal::BlockConsent),
            "a sibling's block quota needs consent"
        );
        assert_eq!(
            start(request(GB, r#","allow_block":false"#)).err(),
            Some(Refusal::BlockConsent)
        );

        // The budget is held to the sibling's remaining 1 GB.
        usage[&Uuid::from_u128(2)].set_used(4 * GB);
        let admitted = start(request(3 * GB, r#","allow_block":true"#))
            .expect("consent and quota are present");
        assert_eq!(admitted.budget_bytes, GB);
        assert_eq!(admitted.limit_mb_per_s, Some(40));
        assert_eq!(admitted.nzb_user_agent, config::NzbUserAgent::Infinidysk);
        assert_eq!(admitted.route, Route::Socks5);
        assert_eq!(admitted.provider.id, Uuid::from_u128(1));
        assert!(!admitted.provider.enabled, "a disabled entry can be tested");
        // The admission reads the live counters, not a copy.
        usage[&Uuid::from_u128(2)].set_used(4 * GB + 1);
        assert_eq!(admitted.account.remaining_quota_bytes(0), Some(GB - 1));

        let ignored = start(request(
            GB / 2,
            r#","allow_block":true,"ignore_download_limit":true"#,
        ))
        .expect("consent and quota are present");
        assert_eq!(ignored.budget_bytes, GB / 2);
        assert_eq!(ignored.limit_mb_per_s, None);
        assert!(ignored.ignore_download_limit);

        usage[&Uuid::from_u128(2)].set_used(5 * GB);
        assert_eq!(
            start(request(GB, r#","allow_block":true"#)).err(),
            Some(Refusal::QuotaUsedUp)
        );
        assert!(matches!(
            Fail::from(Refusal::QuotaUsedUp),
            Fail::Conflict(_)
        ));
        assert!(matches!(Fail::from(Refusal::BlockConsent), Fail::Bad(_)));
        assert!(matches!(
            Fail::from(Refusal::StaleRevision),
            Fail::Conflict(_)
        ));
        assert!(matches!(Fail::from(Refusal::NotFound), Fail::NotFound));
    }
}
