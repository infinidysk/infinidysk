//! The admin routes of the debrid accounts: how each one is doing, a test of a token
//! before it is saved, and the way back after a suspension. Tokens and anything that
//! names the provider user stay out of every answer.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use infinidysk_db::now_ms;
use infinidysk_db::torrents::{AccountState, DebridAccount};
use infinidysk_debrid::{Account, Profile, Suspension};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::{Debrid, Entry, Look, ask, identity, refused, unix_ms, unusable};
use crate::admin::{Admin, ApiError, Fail};
use crate::config::{self, DebridService, Secret};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DebridState {
    /// It serves its files and takes torrents.
    Ready,
    /// The service has not confirmed yet whose token this is. It serves nothing until then.
    Checking,
    /// The service rejected the token, or the token belongs to another user.
    Unauthorized,
    /// The plan or the account's state does not allow access.
    Plan,
    /// Its allowance or its slots are used up. Files may still play, new torrents wait.
    Quota,
    /// Switched off in the settings.
    Disabled,
    /// No longer in the settings, but files still belong to it. They work again once the
    /// same user is added.
    Removed,
}

/// What a plan allows, as the service says. Absent parts are unknown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct DebridPlan {
    /// The plan as the service calls it.
    name: String,
    /// Whether it is a paid plan that is still running.
    paid: bool,
    expires_at: Option<i64>,
    /// The service starts no new downloads before this time.
    cooldown_until: Option<i64>,
    /// The largest torrent it takes.
    max_torrent_bytes: Option<u64>,
}

impl From<&Profile> for DebridPlan {
    fn from(profile: &Profile) -> Self {
        let ms = |seconds: Option<i64>| seconds.map(|s| s.saturating_mul(1000));
        Self {
            name: profile.plan.clone(),
            paid: profile.paid,
            expires_at: ms(profile.expires_at),
            cooldown_until: ms(profile.cooldown_until),
            max_torrent_bytes: profile.max_torrent_bytes,
        }
    }
}

/// What the account did since infinidysk started or its token changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, ToSchema)]
pub struct DebridUsage {
    /// Received from the service's file hosts.
    fetched_bytes: u64,
    /// Given to players and checks.
    served_bytes: u64,
    /// Received and thrown away unread.
    abandoned_bytes: u64,
    api_requests: u64,
    file_requests: u64,
    open_reads: usize,
    /// Reads that had to wait for bytes, and for how long in total.
    waits: u64,
    waited_ms: u64,
}

#[derive(Clone, Debug, Serialize, ToSchema)]
pub struct DebridAccountView {
    pub(super) id: Uuid,
    /// Its name in the settings; absent once it left them.
    pub(super) name: Option<String>,
    pub(super) service: DebridService,
    pub(super) state: DebridState,
    /// Why it is not `ready`, and what to do about it, for a person.
    pub(super) reason: Option<String>,
    /// Since when it is in this state, when that is known.
    pub(super) since: Option<i64>,
    /// When infinidysk tries again by itself: the next look at a suspended or unconfirmed
    /// account, or the end of a quota.
    retry_at: Option<i64>,
    /// Why the last look at the account got no answer, until one does. That alone suspends
    /// nothing.
    pub(super) unanswered: Option<String>,
    /// When the service last answered a look at the account.
    checked_at: Option<i64>,
    /// When the service last confirmed the user.
    verified_at: Option<i64>,
    plan: Option<DebridPlan>,
    usage: DebridUsage,
    /// Files this account serves. All of them are unavailable unless it is `ready` or
    /// `quota`.
    files: i64,
    /// Files a person can do something about: lost, back again, or a read of them failed.
    /// `GET /api/v1/health/hosted/files` also lists those that only wait for another check.
    troubled_files: i64,
    /// When the last complete listing of the account's content ended.
    pub(super) listed_at: Option<i64>,
    /// When the listing under way began.
    pub(super) listing_since: Option<i64>,
}

impl Debrid {
    pub(crate) async fn view(&self) -> Result<Vec<DebridAccountView>, infinidysk_db::Error> {
        let mut rows: BTreeMap<Uuid, DebridAccount> = self
            .db
            .debrid_accounts()
            .await?
            .into_iter()
            .map(|row| (row.id, row))
            .collect();
        let files: BTreeMap<Uuid, (i64, i64)> = if rows.is_empty() {
            BTreeMap::new()
        } else {
            self.db
                .debrid_account_files()
                .await?
                .into_iter()
                .map(|f| (f.account, (f.files, f.troubled)))
                .collect()
        };
        let entries = self.entries.lock().await;
        let mut views: Vec<DebridAccountView> = entries
            .iter()
            .map(|entry| self.view_of(entry, rows.remove(&entry.config.id).as_ref()))
            .collect();
        drop(entries);
        // Without files there is nothing to bring back.
        views.extend(
            rows.values()
                .filter(|row| files.contains_key(&row.id))
                .filter_map(removed),
        );
        for view in &mut views {
            (view.files, view.troubled_files) = files.get(&view.id).copied().unwrap_or_default();
        }
        Ok(views)
    }

    fn view_of(&self, entry: &Entry, row: Option<&DebridAccount>) -> DebridAccountView {
        let account = self.accounts.get(entry.config.id);
        let quota = row.filter(|r| {
            r.state == AccountState::Quota && r.retry_at.is_none_or(|at| at > now_ms())
        });
        let used_up = account.as_ref().and_then(Account::used_up_until);
        let state = if entry.config.enabled {
            match account.as_ref().and_then(Account::suspension) {
                None if quota.is_some() || used_up.is_some() => DebridState::Quota,
                None => DebridState::Ready,
                Some(Suspension::Unauthorized) => DebridState::Unauthorized,
                Some(Suspension::Plan) => DebridState::Plan,
                Some(_) => DebridState::Checking,
            }
        } else {
            DebridState::Disabled
        };
        let look = Some(unix_ms(entry.next_look));
        let told = |state| {
            let outage = entry.outage.as_ref().map(|o| o.reason.clone());
            outage.or_else(|| Some(refused(entry.config.service, state)))
        };
        let (reason, retry_at) = match state {
            DebridState::Unauthorized => (told(AccountState::Unauthorized), look),
            DebridState::Plan => (told(AccountState::Plan), look),
            DebridState::Checking => (Some(super::UNCONFIRMED.to_owned()), look),
            DebridState::Quota => quota.map_or_else(
                || (Some(super::USED_UP.to_owned()), used_up.map(unix_ms)),
                |r| (r.state_reason.clone(), r.retry_at),
            ),
            DebridState::Disabled => (Some(super::DISABLED.to_owned()), None),
            DebridState::Removed => (Some(super::REMOVED.to_owned()), None),
            DebridState::Ready => (None, None),
        };
        let stored = match state {
            DebridState::Ready => Some(AccountState::Ready),
            DebridState::Unauthorized => Some(AccountState::Unauthorized),
            DebridState::Plan => Some(AccountState::Plan),
            DebridState::Quota => Some(AccountState::Quota),
            DebridState::Disabled => Some(AccountState::Disabled),
            DebridState::Checking | DebridState::Removed => None,
        };
        let usage = account.map_or_default(|a| a.usage());
        DebridAccountView {
            id: entry.config.id,
            name: Some(entry.name.clone()),
            service: entry.config.service.into(),
            state,
            reason,
            since: row.filter(|r| Some(r.state) == stored).map(|r| r.state_at),
            retry_at,
            unanswered: entry.silence.clone(),
            checked_at: entry.profile.as_ref().map(|(_, at)| *at),
            verified_at: row.map(|r| r.verified_at),
            plan: entry.profile.as_ref().map(|(profile, _)| profile.into()),
            usage: DebridUsage {
                fetched_bytes: usage.fetched_bytes,
                served_bytes: usage.served_bytes,
                abandoned_bytes: usage.abandoned_bytes,
                api_requests: usage.api_requests,
                file_requests: usage.file_requests,
                open_reads: usage.open_reads,
                waits: usage.waits,
                waited_ms: u64::try_from(usage.waited.as_millis()).unwrap_or(u64::MAX),
            },
            files: 0,
            troubled_files: 0,
            listed_at: row.and_then(|r| r.listed_at),
            listing_since: row.and_then(|r| r.listing_started_at),
        }
    }
}

/// An account that left the settings while files still name it. `None` for a service this
/// version does not know.
fn removed(row: &DebridAccount) -> Option<DebridAccountView> {
    let service: infinidysk_debrid::Service = row.service.parse().ok()?;
    Some(DebridAccountView {
        id: row.id,
        name: None,
        service: service.into(),
        state: DebridState::Removed,
        reason: Some(super::REMOVED.to_owned()),
        since: (row.state == AccountState::Disabled).then_some(row.state_at),
        retry_at: None,
        unanswered: None,
        checked_at: None,
        verified_at: Some(row.verified_at),
        plan: None,
        usage: DebridUsage::default(),
        files: 0,
        troubled_files: 0,
        listed_at: row.listed_at,
        listing_since: row.listing_started_at,
    })
}

/// Every debrid account: its state, plan, use and files, and accounts that are gone from
/// the settings while files still belong to them. Asks no service.
#[utoipa::path(get, path = "/api/v1/debrid/accounts", tag = "debrid",
    responses((status = 200, body = Vec<DebridAccountView>)))]
pub async fn get_debrid_accounts(
    State(admin): State<Arc<Admin>>,
) -> Result<Json<Vec<DebridAccountView>>, Fail> {
    Ok(Json(admin.debrid.view().await?))
}

#[derive(Deserialize, ToSchema)]
pub struct DebridTestRequest {
    service: DebridService,
    /// The token to test. The mask stands for the saved token of the account `id`.
    token: Secret,
    /// The saved account that is to get this token, if any.
    id: Option<Uuid>,
}

#[derive(Serialize, ToSchema)]
pub struct DebridTest {
    /// Why this token does not work for this account; absent when it does.
    error: Option<String>,
    /// The plan of the user the token belongs to, when the service named one.
    plan: Option<DebridPlan>,
    /// This user's account was removed while files still belonged to it. Adding it again
    /// brings them back.
    known: bool,
    /// How many files that are. 0 unless `known`.
    files: i64,
}

/// Asks the service whose token this is. Changes nothing.
#[utoipa::path(post, path = "/api/v1/debrid/test", tag = "debrid",
    request_body = DebridTestRequest,
    responses((status = 200, body = DebridTest), (status = 400, body = ApiError)))]
pub async fn post_debrid_test(
    State(admin): State<Arc<Admin>>,
    body: Result<Json<DebridTestRequest>, JsonRejection>,
) -> Result<Json<DebridTest>, Fail> {
    let Ok(Json(request)) = body else {
        return Err(Fail::Bad(
            "expected a JSON object with a service and a token".to_owned(),
        ));
    };
    let settings = admin.config.read().await.settings().debrid.clone();
    let saved = settings
        .accounts
        .iter()
        .find(|a| Some(a.id) == request.id && a.service == request.service);
    let mut token = request.token;
    if token.0 == config::MASK {
        let saved = saved.ok_or_else(|| Fail::Bad("no saved token for this account".to_owned()))?;
        token = saved.token.clone();
    }
    config::check_token(&mut token).map_err(|problem| Fail::Bad(problem.to_owned()))?;
    let service: infinidysk_debrid::Service = request.service.into();
    let debrid = &admin.debrid;
    let failed = |why: String| DebridTest {
        error: Some(why),
        plan: None,
        known: false,
        files: 0,
    };
    let rows = debrid.db.debrid_accounts().await?;
    let row = rows.iter().find(|row| Some(row.id) == request.id);
    if let Some(why) = row.and_then(|row| super::other_service(row, service)) {
        return Ok(Json(failed(why)));
    }
    let profile = match ask(&debrid.accounts.unsaved(service, token.0)).await {
        Ok(profile) => profile,
        Err(error) => {
            tracing::warn!(
                target: "infinidysk::admin",
                service = service.title(),
                reason = %error,
                "debrid account test failed",
            );
            return Ok(Json(failed(unusable(service, &error))));
        }
    };
    let user = identity(service, &profile.user_id);
    let earlier = rows.iter().find(|r| r.identity == user).map(|r| r.id);
    let has_user = |id: Uuid| rows.iter().any(|r| r.id == id);
    let listed = |id: Uuid| settings.accounts.iter().any(|a| a.id == id);
    let error = match (earlier, request.id) {
        (earlier, Some(id)) if earlier != Some(id) && has_user(id) => {
            Some(super::OTHER_USER.to_owned())
        }
        (Some(earlier), id) if id != Some(earlier) && listed(earlier) => {
            Some(super::IN_LIST.to_owned())
        }
        // Without a plan the service answers this question and refuses everything about
        // torrents. An account that serves goes on until it is refused: a renewal can show late.
        _ if !profile.paid => Some(format!(
            "The token is right, but this account has no paid plan. {} gives no access to \
             torrents without one.",
            service.title()
        )),
        _ => None,
    };
    let removed = earlier.filter(|&id| error.is_none() && !listed(id));
    let files = match removed {
        Some(id) => {
            let counts = debrid.db.debrid_account_files().await?;
            counts
                .iter()
                .find(|f| f.account == id)
                .map_or(0, |f| f.files)
        }
        None => 0,
    };
    Ok(Json(DebridTest {
        error,
        plan: Some((&profile).into()),
        known: files > 0,
        files,
    }))
}

/// Checks a suspended account again now. When the same user answers with a plan that allows
/// access, it serves again and its torrents go on. Readers that ended stay ended.
#[utoipa::path(post, path = "/api/v1/debrid/accounts/{id}/reconnect", tag = "debrid",
    params(("id" = Uuid, Path)),
    responses(
        (status = 200, body = DebridAccountView),
        (status = 404, body = ApiError),
        (status = 409, body = ApiError, description = "Switched off, or the service refuses the account"),
        (status = 503, body = ApiError, description = "The service did not answer"),
    ))]
pub async fn post_debrid_reconnect(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<Json<DebridAccountView>, Fail> {
    let debrid = &admin.debrid;
    let find = |views: Vec<DebridAccountView>| {
        views
            .into_iter()
            .find(|v| v.id == id && v.state != DebridState::Removed)
            .ok_or(Fail::NotFound)
    };
    let before = find(debrid.view().await?)?;
    if before.state == DebridState::Disabled {
        return Err(Fail::Conflict(super::DISABLED.to_owned()));
    }
    // A caller that goes away must not leave the account half resumed.
    let look = {
        let debrid = Arc::clone(debrid);
        tokio::spawn(async move { debrid.look(id, true).await })
    };
    match look.await.map_err(|_| Fail::Internal)? {
        Look::Serves => Ok(Json(find(debrid.view().await?)?)),
        Look::Suspended(why) => Err(Fail::Conflict(why)),
        Look::Silent(why) => Err(Fail::Unavailable(why)),
        Look::Outdated => Err(Fail::Conflict(
            "The account changed in the meantime. Try again.".to_owned(),
        )),
    }
}

impl From<super::Refusal> for Fail {
    fn from(refusal: super::Refusal) -> Self {
        match refusal {
            super::Refusal::Token(index, why) => {
                Self::Setting(config::Debrid::path(index, "token"), why)
            }
            super::Refusal::Settings(error) => error.into(),
            super::Refusal::Db(error) => error.into(),
        }
    }
}
