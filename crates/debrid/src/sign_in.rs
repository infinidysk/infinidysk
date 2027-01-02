//! Signing in at a service with a code that a person confirms there, and the tokens that such
//! a sign-in gives at Real-Debrid.
//!
//! The settings keep one string for an account. That is the token of the person, or what a
//! sign-in at Real-Debrid gave: the id and the secret of an app that belongs to this person,
//! and a refresh token. It stays the same until the person withdraws the permission. The
//! access tokens it is good for last a day and live in memory only.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::account::{Accounts, Service};
use crate::api::{Answer, exchange};
use crate::error::Error;

/// Real-Debrid's own app id for open-source programs.
const APP: &str = "X245A4XAIBGVM";
const GRANT: &str = "http://oauth.net/grant_type/device/1.0";
/// A new access token is due this long before the old one ends.
const AHEAD: Duration = Duration::from_hours(1);
/// After a failed renewal the next one waits.
const PAUSE: Duration = Duration::from_secs(15);
/// The longest life that an answer can give to anything here.
const LONGEST: Duration = Duration::from_hours(30 * 24);

/// What a person allowed infinidysk at Real-Debrid.
#[derive(Clone, PartialEq, Eq)]
struct Grant {
    app: String,
    secret: String,
    refresh: String,
}

impl Grant {
    /// `None` for a token that Real-Debrid shows its users: it has no colon.
    fn parse(saved: &str) -> Option<Self> {
        let mut parts = saved.split(':').map(str::to_owned);
        let grant = Self {
            app: parts.next()?,
            secret: parts.next()?,
            refresh: parts.next()?,
        };
        parts.next().is_none().then_some(grant)
    }

    fn saved(&self) -> String {
        format!("{}:{}:{}", self.app, self.secret, self.refresh)
    }
}

/// The sessions in use. Accounts with the same saved sign-in share one, so a test or a save
/// of an account that plays gets no token of its own.
#[derive(Debug, Default)]
pub(crate) struct Sessions(Mutex<Vec<Weak<Session>>>);

impl Sessions {
    /// The session of a saved sign-in, `None` for a plain token. `base` is the service's API.
    pub(crate) fn of(&self, saved: &str, http: &Client, base: &Url) -> Option<Arc<Session>> {
        let grant = Grant::parse(saved)?;
        let url = base.join("/oauth/v2/token").ok()?;
        let mut open = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        open.retain(|session| session.strong_count() > 0);
        let known = open
            .iter()
            .filter_map(Weak::upgrade)
            .find(|s| s.grant == grant);
        let session = known.unwrap_or_else(|| {
            let session = Arc::new(Session {
                http: http.clone(),
                url,
                grant,
                held: Mutex::default(),
                renewing: tokio::sync::Mutex::default(),
            });
            open.push(Arc::downgrade(&session));
            session
        });
        drop(open);
        Some(session)
    }
}

/// The access tokens of one [`Grant`].
pub(crate) struct Session {
    http: Client,
    url: Url,
    grant: Grant,
    held: Mutex<Held>,
    /// One renewal at a time.
    renewing: tokio::sync::Mutex<()>,
}

/// Never shows a part of it.
impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Held {
    key: Option<Key>,
    /// Why the last renewal failed, and when the next one may start.
    failed: Option<(Instant, Error)>,
}

/// An access token.
#[derive(Clone)]
struct Key {
    token: String,
    /// When a new one is due, and when this one ends.
    due: Instant,
    end: Instant,
}

impl Session {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The access token for a request that is sent now. Nobody waits for a new one while the
    /// old one serves.
    pub(crate) async fn key(self: &Arc<Self>) -> Result<String, Error> {
        let now = Instant::now();
        let (key, paused) = {
            let held = self.held();
            let paused = held.failed.as_ref().is_some_and(|(next, _)| now < *next);
            (held.key.clone().filter(|key| now < key.end), paused)
        };
        if let Some(key) = &key
            && (now < key.due || paused || self.renewing.try_lock().is_err())
        {
            return Ok(key.token.clone());
        }
        // It goes on when the call that started it goes away.
        let (session, old) = (Arc::clone(self), key.as_ref().map(|k| k.token.clone()));
        let renewal = tokio::spawn(async move { session.renew(old.as_deref()).await });
        if let Some(key) = key {
            return Ok(key.token);
        }
        let broke = |_| Err(Error::unavailable("the renewal of a sign-in broke off"));
        renewal.await.unwrap_or_else(broke)
    }

    /// Gets a new access token, unless another call did since this one saw `old`.
    async fn renew(&self, old: Option<&str>) -> Result<String, Error> {
        let _turn = self.renewing.lock().await;
        let now = Instant::now();
        {
            let held = self.held();
            let other = |key: &&Key| now < key.end && Some(key.token.as_str()) != old;
            if let Some(key) = held.key.as_ref().filter(other) {
                return Ok(key.token.clone());
            }
            if let Some((_, why)) = held.failed.as_ref().filter(|(next, _)| now < *next) {
                return Err(why.clone());
            }
        }
        let Grant {
            app,
            secret,
            refresh,
        } = &self.grant;
        let request = self.http.post(self.url.clone());
        match tokens(request, app, secret, refresh).await {
            Ok(given) => {
                let life = Duration::from_secs(given.expires_in).min(LONGEST);
                let token = given.access_token;
                let key = Key {
                    token: token.clone(),
                    due: now + life.saturating_sub(AHEAD.min(life / 4)),
                    end: now + life,
                };
                *self.held() = Held {
                    key: Some(key),
                    failed: None,
                };
                Ok(token)
            }
            Err(error) => {
                self.held().failed = Some((Instant::now() + PAUSE, error.clone()));
                Err(error)
            }
        }
    }

    /// The service rejected `token`, so nobody sends it again. Returns whether it was the
    /// latest one.
    pub(crate) fn rejected(&self, token: &str) -> bool {
        let mut held = self.held();
        let latest = held.key.as_ref().is_some_and(|key| key.token == token);
        if latest {
            held.key = None;
        }
        latest
    }
}

/// What Real-Debrid gives for a code.
#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    /// Seconds.
    expires_in: u64,
    refresh_token: String,
}

/// Trades `code` for tokens: that of a device whose sign-in was confirmed, or a refresh token.
async fn tokens(
    request: RequestBuilder,
    app: &str,
    secret: &str,
    code: &str,
) -> Result<Tokens, Error> {
    let form = [
        ("client_id", app),
        ("client_secret", secret),
        ("code", code),
        ("grant_type", GRANT),
    ];
    let answer = exchange("oauth/token", request.form(&form)).await?;
    if answer.status.is_success() {
        let what = "no tokens for a sign-in";
        return answer.json().ok_or(Error::Malformed(what));
    }
    // Each of its own refusals has this field, also when that is empty.
    let code = answer.json::<Map<String, Value>>();
    let code = code.and_then(|mut said| said.remove("error_code"));
    let own = |code: &Value| code.is_null() || matches!(code.as_i64(), Some(8..=13));
    Err(match answer.status.as_u16() {
        // The permission was withdrawn. Anything in between proves nothing with its answer.
        401 | 403 if code.as_ref().is_some_and(own) => Error::Unauthorized,
        _ => failing(Service::RealDebrid, &answer),
    })
}

fn failing(service: Service, answer: &Answer) -> Error {
    let (service, status) = (service.title(), answer.status);
    Error::unavailable(format!("the sign-in of {service} is failing ({status})"))
}

/// A started sign-in. It is good for one person who confirms its code at the service.
pub struct SignIn {
    service: Service,
    code: String,
    page: Url,
    lasts: Duration,
    every: Duration,
    /// Whoever has this gets the result.
    device: String,
    /// Real-Debrid makes an app for the person first, and then gives the tokens to that.
    app: Mutex<Option<App>>,
}

/// An app that belongs to one person.
#[derive(Clone, Deserialize)]
struct App {
    client_id: String,
    client_secret: String,
}

/// Shows neither the code nor what belongs to it.
impl fmt::Debug for SignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignIn")
            .field("service", &self.service)
            .finish_non_exhaustive()
    }
}

impl SignIn {
    /// What the person types at the service, unless they open [`Self::page`].
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Where the person confirms it. The code is filled in there.
    #[must_use]
    pub const fn page(&self) -> &Url {
        &self.page
    }

    /// How long the code is good.
    #[must_use]
    pub const fn lasts(&self) -> Duration {
        self.lasts
    }

    /// How long the service wants between two questions.
    #[must_use]
    pub const fn every(&self) -> Duration {
        self.every
    }
}

impl Accounts {
    /// Starts a sign-in at `service`. [`Self::signed_in`] tells what becomes of it.
    pub async fn sign_in(&self, service: Service) -> Result<SignIn, Error> {
        #[derive(Deserialize)]
        struct Started {
            device_code: String,
            #[serde(alias = "user_code")]
            code: String,
            #[serde(alias = "direct_verification_url")]
            verification_url_complete: Option<String>,
            verification_url: String,
            interval: u64,
            expires_in: u64,
        }
        #[derive(Deserialize)]
        struct Wrapped {
            data: Started,
        }
        let (http, base) = self.at(service);
        let (path, query) = match service {
            Service::TorBox => (
                "/v1/api/user/auth/device/start",
                &[("app", "infinidysk")][..],
            ),
            Service::RealDebrid => (
                "/oauth/v2/device/code",
                &[("client_id", APP), ("new_credentials", "yes")][..],
            ),
        };
        let request = http.get(below(base, path)?).query(query);
        let answer = exchange("sign-in", request).await?;
        if !answer.status.is_success() {
            return Err(failing(service, &answer));
        }
        let started = match service {
            Service::TorBox => answer.json().map(|wrapped: Wrapped| wrapped.data),
            Service::RealDebrid => answer.json(),
        };
        let started: Started = started.ok_or(Error::Malformed("no code for a sign-in"))?;
        let page = started.verification_url_complete;
        let page = page.unwrap_or(started.verification_url).parse::<Url>().ok();
        // A person opens it in a browser.
        let page = page.filter(|page| page.scheme() == "https" || self.is_simulated());
        Ok(SignIn {
            service,
            code: started.code,
            page: page.ok_or(Error::Malformed("no page for a sign-in"))?,
            lasts: Duration::from_secs(started.expires_in).min(LONGEST),
            every: Duration::from_secs(started.interval.clamp(1, 60)),
            device: started.device_code,
            app: Mutex::default(),
        })
    }

    /// Asks the service once whether the person confirmed `sign_in`. Then it is what the
    /// settings keep as the token of the account, and a later question may get none:
    /// `TorBox` tells it once. [`Error::Refused`] when the code has ended.
    pub async fn signed_in(&self, sign_in: &SignIn) -> Result<Option<String>, Error> {
        match sign_in.service {
            Service::TorBox => self.torbox_key(sign_in).await,
            Service::RealDebrid => self.real_debrid_grant(sign_in).await,
        }
    }

    async fn torbox_key(&self, sign_in: &SignIn) -> Result<Option<String>, Error> {
        let (http, base) = self.at(Service::TorBox);
        let url = below(base, "/v1/api/user/auth/device/token")?;
        let body = json!({ "device_code": sign_in.device });
        key_in(&exchange("sign-in", http.post(url).json(&body)).await?)
    }

    async fn real_debrid_grant(&self, sign_in: &SignIn) -> Result<Option<String>, Error> {
        let (http, base) = self.at(Service::RealDebrid);
        let app = || sign_in.app.lock().unwrap_or_else(PoisonError::into_inner);
        let known = app().clone();
        let person = if let Some(known) = known {
            known
        } else {
            let query = [("client_id", APP), ("code", &sign_in.device)];
            let url = below(base, "/oauth/v2/device/credentials")?;
            let answer = exchange("sign-in", http.get(url).query(&query)).await?;
            match answer.status {
                // Nobody confirmed it yet. It says the same about a code that has ended.
                StatusCode::FORBIDDEN => return Ok(None),
                status if status.is_success() => {}
                _ => return Err(failing(Service::RealDebrid, &answer)),
            }
            let what = Error::Malformed("no app for a sign-in");
            let person: App = answer.json().ok_or(what)?;
            app().insert(person).clone()
        };
        let (id, secret) = (&person.client_id, &person.client_secret);
        let request = http.post(below(base, "/oauth/v2/token")?);
        let given = tokens(request, id, secret, &sign_in.device).await;
        let given = given.map_err(|error| match error {
            Error::Unauthorized => ended(),
            error => error,
        })?;
        let grant = Grant {
            app: person.client_id,
            secret: person.client_secret,
            refresh: given.refresh_token,
        };
        let saved = grant.saved();
        // Anything else could not be told from other tokens later.
        let whole = Grant::parse(&saved).is_some_and(|parsed| parsed == grant);
        let what = Error::Malformed("a sign-in that cannot be stored");
        whole.then_some(Some(saved)).ok_or(what)
    }
}

/// The key in an answer of `TorBox`. As in its other answers, an error can be `false` and no
/// data an empty object.
fn key_in(answer: &Answer) -> Result<Option<String>, Error> {
    let said = answer.json::<Value>().unwrap_or_default();
    if answer.status.is_success() {
        let key = said["data"]["access_token"].as_str();
        let what = Error::Malformed("no token for a sign-in");
        return key.map(|key| Some(key.to_owned())).ok_or(what);
    }
    match said["error"].as_str() {
        Some("DEVICE_CODE_NOT_USED") => Ok(None),
        Some("DEVICE_CODE_USED" | "ITEM_NOT_FOUND") => Err(ended()),
        _ => Err(failing(Service::TorBox, answer)),
    }
}

fn below(base: &Url, path: &str) -> Result<Url, Error> {
    let what = "an address that is no address";
    base.join(path).map_err(|_| Error::Malformed(what))
}

fn ended() -> Error {
    Error::Refused("This code has ended. Start the sign-in again.".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_of_torbox_is_found_in_each_form_of_its_answers() {
        let said = |status, body: &str| key_in(&Answer::recorded(status, "sign-in", body));
        for error in ["null", "false"] {
            let body =
                format!(r#"{{"success":true,"error":{error},"data":{{"access_token":"k"}}}}"#);
            assert_eq!(said(200, &body), Ok(Some("k".to_owned())));
        }
        for data in ["null", "{}"] {
            let body = format!(r#"{{"error":"DEVICE_CODE_NOT_USED","data":{data}}}"#);
            assert_eq!(said(400, &body), Ok(None));
        }
        let used = said(400, r#"{"error":"DEVICE_CODE_USED","data":null}"#);
        assert!(matches!(used, Err(Error::Refused(_))));
        for (status, body) in [(400, "{}"), (502, "<html>")] {
            assert!(matches!(said(status, body), Err(Error::Unavailable(_))));
        }
        assert!(matches!(said(200, "{}"), Err(Error::Malformed(_))));
    }
}
