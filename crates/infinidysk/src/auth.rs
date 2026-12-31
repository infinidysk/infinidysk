//! Admin login: one account (argon2id) or single sign-on, HMAC-signed session cookies, and
//! the admin API key.
//!
//! A password session cookie is `<expiry>.<mac>`, signed over the expiry and the current
//! password hash, so changing the password or `auth.session_key` ends every password
//! session. An SSO session is signed over the issuer and client ID instead.
//!
//! Password sign-in is throttled per client; see [`throttle`].

pub(crate) mod throttle;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use argon2::{Argon2, PasswordHasher as _, PasswordVerifier as _};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{Extensions, HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, KeyInit as _, Mac as _};
use infinidysk_db::Db;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use tokio::sync::{RwLock, Semaphore};
use utoipa::ToSchema;

use crate::admin::ApiError;
use crate::config::{self, AuthMode, ConfigStore, Settings};
use crate::sab::same;
use throttle::{Client, Refused, Throttle};

pub(crate) const COOKIE: &str = "infinidysk_session";
/// Marks a session started through SSO: `sso.<expiry>.<username>.<settings>.<mac>`. A
/// password session is `<expiry>.<mac>` and starts with a digit.
const SSO: &str = "sso.";
const SESSION_SECS: u64 = 30 * 24 * 60 * 60;
const MIN_PASSWORD: usize = 8;
const MAX_FIELD: usize = 1024;

#[derive(Clone)]
struct Admin {
    username: String,
    hash: String,
}

/// How a session was started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Method {
    Password,
    Sso,
}

pub(crate) struct Session {
    user: String,
    method: Method,
    /// An SSO session started under the saved SSO settings.
    current: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error(transparent)]
    Db(#[from] infinidysk_db::Error),
    #[error("building the SSO HTTP client failed")]
    Http(#[from] reqwest::Error),
}

pub struct Auth {
    db: Db,
    config: Arc<RwLock<ConfigStore>>,
    admin: RwLock<Option<Admin>>,
    /// One password hash at a time, so login attempts cannot starve streaming of CPU.
    hashing: Arc<Semaphore>,
    throttle: Throttle,
    pub(crate) sso: crate::oidc::Sso,
}

fn peer_ip(extensions: &Extensions) -> Option<IpAddr> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| peer.ip())
}

fn client_ip(settings: &Settings, headers: &HeaderMap, peer: Option<IpAddr>) -> Option<IpAddr> {
    let trusted: Vec<_> = settings
        .network
        .trusted_proxies
        .iter()
        .filter_map(|p| infinidysk_webdav::parse_proxy(p))
        .collect();
    infinidysk_webdav::client_ip(headers, peer?, &trusted)
}

/// Who is calling, as a sign-in throttle tells callers apart.
pub(crate) fn caller(settings: &Settings, headers: &HeaderMap, extensions: &Extensions) -> Client {
    let peer = peer_ip(extensions);
    Client::new(client_ip(settings, headers, peer).or(peer))
}

/// Who is making an authenticated admin request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Viewer {
    /// The password admin, an exempt client without a session cookie, or an API key caller.
    Default,
    /// A signed-in SSO user, carrying their username claim.
    Sso(String),
}

impl Auth {
    pub async fn load(db: Db, config: Arc<RwLock<ConfigStore>>) -> Result<Self, LoadError> {
        let admin = db
            .admin()
            .await?
            .map(|(username, hash)| Admin { username, hash });
        let mode = config.read().await.settings().auth.mode;
        if mode != AuthMode::Required {
            tracing::warn!(
                ?mode,
                "admin authentication is not required for every client"
            );
        }
        Ok(Self {
            db,
            config,
            admin: RwLock::new(admin),
            hashing: Arc::new(Semaphore::new(1)),
            throttle: Throttle::default(),
            sso: crate::oidc::Sso::new()?,
        })
    }

    /// Loads the admin account, and creates the one the environment asks for.
    pub(crate) async fn start(
        db: &Db,
        config: &Arc<RwLock<ConfigStore>>,
        initial_admin: Option<InitialAdmin>,
    ) -> anyhow::Result<Arc<Self>> {
        let mut auth = Self::load(db.clone(), Arc::clone(config))
            .await
            .context("loading the admin account")?;
        if let Some(initial) = initial_admin {
            auth.provision(initial)
                .await
                .context("creating the admin account")?;
        }
        Ok(Arc::new(auth))
    }

    pub(crate) async fn settings(&self) -> Settings {
        self.config.read().await.settings().clone()
    }

    async fn session_key(&self) -> String {
        self.config
            .read()
            .await
            .settings()
            .auth
            .session_key
            .0
            .clone()
    }

    /// The signed-in session, if `headers` carry a valid session cookie.
    async fn session(&self, headers: &HeaderMap) -> Option<Session> {
        let token = cookie(headers, COOKIE)?;
        let config = self.config.read().await;
        let settings = config.settings();
        let key = settings.auth.session_key.0.clone();
        if key.is_empty() {
            return None;
        }
        if let Some(rest) = token.strip_prefix(SSO) {
            let oidc = &settings.auth.oidc;
            if !oidc.enabled() {
                return None;
            }
            let (issuer, client_id) = (oidc.issuer.clone(), oidc.client_id.clone());
            let saved = sso_settings(&key, settings);
            drop(config);
            let mut parts = rest.split('.');
            let (Some(expiry), Some(user), Some(proven), Some(mac), None) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) else {
                return None;
            };
            if expiry.parse::<u64>().ok()? <= now() {
                return None;
            }
            let mac = URL_SAFE_NO_PAD.decode(mac).ok()?;
            sign_sso(&key, expiry, user, proven, &issuer, &client_id)
                .verify_slice(&mac)
                .ok()?;
            return Some(Session {
                user: String::from_utf8(URL_SAFE_NO_PAD.decode(user).ok()?).ok()?,
                method: Method::Sso,
                current: same(proven.as_bytes(), saved.as_bytes()),
            });
        }
        let password = settings.auth.password_login();
        drop(config);
        if !password {
            return None;
        }
        let (expiry, mac) = token.split_once('.')?;
        if expiry.parse::<u64>().ok()? <= now() {
            return None;
        }
        let mac = URL_SAFE_NO_PAD.decode(mac).ok()?;
        let admin = self.admin.read().await.clone()?;
        sign(&key, expiry, &admin).verify_slice(&mac).ok()?;
        Some(Session {
            user: admin.username,
            method: Method::Password,
            current: false,
        })
    }

    /// Extracts `X-Api-Key` or `Authorization: Bearer` if present.
    fn api_key_header(headers: &HeaderMap) -> Option<&[u8]> {
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
        headers
            .get("x-api-key")
            .map(header::HeaderValue::as_bytes)
            .or(bearer)
    }

    async fn api_key_matches(&self, given: &[u8]) -> bool {
        let key = self.config.read().await.settings().auth.api_key.0.clone();
        !key.is_empty() && same(given, key.as_bytes())
    }

    /// A valid session cookie, or `X-Api-Key` / `Authorization: Bearer` equal to
    /// `auth.api_key` (scrapers can only send the latter).
    async fn allowed(&self, headers: &HeaderMap) -> bool {
        if let Some(given) = Self::api_key_header(headers) {
            return self.api_key_matches(given).await;
        }
        self.session(headers).await.is_some()
    }

    /// Whether `auth.mode` lets this client in without signing in.
    async fn exempt(&self, headers: &HeaderMap, extensions: &Extensions) -> bool {
        let mode = self.config.read().await.settings().auth.mode;
        match mode {
            AuthMode::Required => false,
            AuthMode::Disabled => true,
            AuthMode::Local => self
                .client_ip(headers, peer_ip(extensions))
                .await
                .is_some_and(local),
        }
    }

    /// The client's address, read through `network.trusted_proxies`.
    async fn client_ip(&self, headers: &HeaderMap, peer: Option<IpAddr>) -> Option<IpAddr> {
        client_ip(self.config.read().await.settings(), headers, peer)
    }

    async fn issue(&self, headers: &HeaderMap, admin: &Admin) -> [(header::HeaderName, String); 1] {
        let expiry = (now() + SESSION_SECS).to_string();
        let mac = sign(&self.session_key().await, &expiry, admin).finalize();
        let token = format!("{expiry}.{}", URL_SAFE_NO_PAD.encode(mac.into_bytes()));
        set_cookie(headers, &token, SESSION_SECS)
    }

    /// Creates the deployment's admin account unless one exists. An existing account
    /// wins: the supplied password is an initial value, never a rotation.
    pub(crate) async fn provision(&mut self, initial: InitialAdmin) -> anyhow::Result<()> {
        if self.admin.get_mut().is_some() {
            return Ok(());
        }
        let hash = self
            .hash(initial.password.0)
            .await
            .map_err(|_| anyhow::anyhow!("hashing the admin password failed"))?;
        if self.db.create_admin(&initial.username, &hash).await? {
            *self.admin.get_mut() = Some(Admin {
                username: initial.username,
                hash,
            });
            tracing::info!("created the admin account from the environment");
            return Ok(());
        }
        let (username, hash) =
            self.db.admin().await?.ok_or_else(|| {
                anyhow::anyhow!("the admin account was neither created nor found")
            })?;
        *self.admin.get_mut() = Some(Admin { username, hash });
        Ok(())
    }

    async fn hash(&self, password: String) -> Result<String, Fail> {
        run_hash(&self.hashing, move || password_hash(&password))
            .await?
            .map_err(|error| {
                tracing::warn!(reason = %error, "password hashing failed");
                Fail::Internal
            })
    }
}

async fn run_hash<T: Send + 'static>(
    hashing: &Arc<Semaphore>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Fail> {
    let permit = hashing
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| Fail::Internal)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|_| Fail::Internal)
}

fn password_hash(password: &str) -> argon2::password_hash::Result<String> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
}

fn reset_password_hash(password: &str, confirmation: &str) -> Result<String, &'static str> {
    check_password(password).map_err(|_| "use at least 8 characters and at most 1024 bytes")?;
    if password != confirmation {
        return Err("the passwords do not match");
    }
    password_hash(password).map_err(|_| "could not hash the new password")
}

/// For the one-shot reset command only. Tokio keeps its signal handlers for the life
/// of the process. Allow cancellation during entry, then let the write report its result.
pub(crate) async fn prompt_password_hash() -> Result<String, &'static str> {
    use std::fs::File;
    use std::io::{ErrorKind, Read as _, Write as _};
    use std::mem::DropGuard;
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::time::Duration;

    use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
    use nix::unistd::{getpgrp, tcgetpgrp};
    use tokio::signal::unix::{SignalKind, signal};

    const TERMINAL: &str = "use an accessible interactive terminal with normal line editing";
    const HIDE: &str = "cannot turn off terminal echo, password entry stopped";
    const CANCEL: &str = "password entry cancelled";
    const ECHO: LocalFlags = LocalFlags::ECHO.union(LocalFlags::ECHONL);

    async fn read(mut tty: &File, prompt: &[u8]) -> Result<String, &'static str> {
        // tcsetattr can report partial success. Check before inviting input.
        let flags = tcgetattr(tty).map_err(|_| HIDE)?.local_flags;
        if flags.intersects(ECHO) {
            return Err(HIDE);
        }
        if !flags.contains(LocalFlags::ICANON | LocalFlags::ISIG) {
            return Err(TERMINAL);
        }
        tty.write_all(prompt).map_err(|_| TERMINAL)?;
        // Canonical mode returns one line. Leave room for one excess byte and LF.
        let mut bytes = vec![0; MAX_FIELD + 2];
        let count = loop {
            match tty.read(&mut bytes) {
                Ok(0) => return Err(CANCEL),
                Ok(count) => break count,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(TERMINAL),
            }
        };
        if count > MAX_FIELD + 1 || bytes[count - 1] != b'\n' {
            return Err("enter a complete line of at most 1024 bytes");
        }
        bytes.truncate(count - 1);
        // A terminal can quote a line break, but a browser password field strips it.
        if bytes.iter().any(|&byte| matches!(byte, 0 | b'\r' | b'\n')) {
            return Err("enter one line without embedded line breaks or NUL bytes");
        }
        String::from_utf8(bytes).map_err(|_| "enter a valid UTF-8 password")
    }

    // A separate descriptor keeps the shell's stdin blocking. Never leave a blocking
    // reader running after cancellation, when the terminal may belong to the shell.
    let tty = File::options()
        .read(true)
        .write(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open("/dev/tty")
        .map_err(|_| TERMINAL)?;
    // tcsetattr can suspend a background job with SIGTTOU while it holds the config lock.
    if tcgetpgrp(&tty).map_err(|_| TERMINAL)? != getpgrp() {
        return Err("run reset-password in the foreground");
    }
    let listen = |kind| signal(kind).map_err(|_| "cannot listen for terminal interrupts");
    let mut interrupt = listen(SignalKind::interrupt())?;
    let mut terminate = listen(SignalKind::terminate())?;
    let mut hangup = listen(SignalKind::hangup())?;
    let mut quit = listen(SignalKind::quit())?;
    let mut suspend = listen(SignalKind::from_raw(nix::libc::SIGTSTP))?;
    let original = tcgetattr(&tty).map_err(|_| TERMINAL)?;
    let previous_echo = original.local_flags & ECHO;
    let mut hidden = original.clone();
    hidden.local_flags.remove(ECHO);
    let restore = DropGuard::new(original, |original| {
        let _ = tcsetattr(&tty, SetArg::TCSAFLUSH, &original);
    });
    tcsetattr(&tty, SetArg::TCSAFLUSH, &hidden).map_err(|_| HIDE)?;
    let input = tokio::select! {
        biased;
        _ = interrupt.recv() => Err(CANCEL),
        _ = terminate.recv() => Err(CANCEL),
        _ = hangup.recv() => Err(CANCEL),
        _ = quit.recv() => Err(CANCEL),
        _ = suspend.recv() => Err(CANCEL),
        pair = async {
            let password = read(&tty, b"New admin password: ").await?;
            let confirmation = read(
                &tty,
                b"\nCtrl-C cancels only during entry. After confirmation, wait for the result.\n\
                  Repeat new admin password: ",
            ).await?;
            Ok((password, confirmation))
        } => pair,
    };
    drop(restore);
    let _ = (&tty).write_all(b"\n");
    if tcgetattr(&tty).map_err(|_| TERMINAL)?.local_flags & ECHO != previous_echo {
        return Err("cannot restore terminal echo, run stty sane in this terminal");
    }
    let (password, confirmation) = input?;
    tokio::task::spawn_blocking(move || reset_password_hash(&password, &confirmation))
        .await
        .map_err(|_| "could not complete password hashing")?
}

fn verify_password(password: &str, hash: &str) -> bool {
    infinidysk_import::verify_legacy(hash, password).unwrap_or_else(|| {
        Argon2::default()
            .verify_password(password.as_bytes(), hash)
            .is_ok()
    })
}

/// Gates admin routes on a session cookie or the admin API key, and inserts [`Viewer`]
/// into the request extensions.
pub async fn require(State(auth): State<Arc<Auth>>, mut request: Request, next: Next) -> Response {
    let key = Auth::api_key_header(request.headers());
    let viewer = if let Some(given) = key
        && auth.api_key_matches(given).await
    {
        Viewer::Default
    } else {
        // A wrong key passes only for an exempt client, which keeps its session's viewer.
        let exempt = auth.exempt(request.headers(), request.extensions()).await;
        if key.is_some() && !exempt {
            return Fail::Unauthorized.into_response();
        }
        match auth.session(request.headers()).await {
            Some(session) => match session.method {
                Method::Password => Viewer::Default,
                Method::Sso => Viewer::Sso(session.user),
            },
            None if exempt => Viewer::Default,
            None => return Fail::Unauthorized.into_response(),
        }
    };
    request.extensions_mut().insert(viewer);
    next.run(request).await
}

/// Like [`require`], for a page a browser opens: without a session it goes to the sign-in
/// form instead of getting a JSON error.
pub async fn require_page(State(auth): State<Arc<Auth>>, request: Request, next: Next) -> Response {
    if auth.exempt(request.headers(), request.extensions()).await
        || auth.allowed(request.headers()).await
    {
        next.run(request).await
    } else {
        Redirect::to("/").into_response()
    }
}

pub fn router(auth: Arc<Auth>) -> Router {
    Router::new()
        .route("/api/v1/auth/password", put(change_password))
        .route_layer(axum::middleware::from_fn_with_state(
            Arc::clone(&auth),
            require,
        ))
        .route("/api/v1/auth", get(status))
        .route("/api/v1/auth/setup", post(setup))
        .route("/api/v1/auth/login", post(login))
        .route("/api/v1/auth/logout", post(logout))
        .route(crate::oidc::LOGIN, get(crate::oidc::login))
        .route(crate::oidc::CALLBACK, get(crate::oidc::callback))
        .with_state(auth)
}

pub(crate) enum Fail {
    Bad(&'static str),
    Unauthorized,
    Forbidden(&'static str),
    WrongLogin,
    /// A sign-in refused before its password was checked.
    Throttled(Refused),
    Conflict,
    Internal,
}

impl From<infinidysk_db::Error> for Fail {
    fn from(error: infinidysk_db::Error) -> Self {
        tracing::warn!(reason = %error, "auth request failed");
        Self::Internal
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        let (code, error) = match self {
            Self::Bad(msg) => (StatusCode::BAD_REQUEST, msg),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "not signed in"),
            Self::Forbidden(msg) => (StatusCode::FORBIDDEN, msg),
            Self::WrongLogin => (StatusCode::UNAUTHORIZED, "wrong username or password"),
            Self::Throttled(refused) => return throttled(refused),
            Self::Conflict => (StatusCode::CONFLICT, "an admin account already exists"),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
        };
        (code, Json(json!({ "error": error }))).into_response()
    }
}

/// 429 with `Retry-After` and a message the sign-in page shows as is.
fn throttled(refused: Refused) -> Response {
    let (wait, error) = match refused {
        Refused::Blocked(wait) => {
            let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
            let after = if secs < 60 {
                format!("{secs} s")
            } else {
                format!("{} min", secs.div_ceil(60))
            };
            (
                secs,
                format!("too many failed sign-ins; try again in {after}"),
            )
        }
        Refused::Busy => (1, "a sign-in from this client is still running".to_owned()),
        Refused::Full => (
            1,
            "too many sign-ins are running; try again in 1 s".to_owned(),
        ),
    };
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, wait.to_string())],
        Json(json!({ "error": error })),
    )
        .into_response()
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct Login {
    username: String,
    password: String,
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct NewPassword {
    current_password: String,
    /// Keeps the current username when absent.
    username: Option<String>,
    /// At least 8 characters.
    password: String,
}

#[derive(Serialize, ToSchema)]
#[allow(clippy::struct_excessive_bools)] // Independent flags the sign-in page reads.
pub(crate) struct AuthStatus {
    /// This client must sign in; `false` when `auth.mode` exempts it.
    required: bool,
    /// No admin account exists and SSO is off; `POST /api/v1/auth/setup` creates it.
    setup_required: bool,
    /// An admin account with a password exists.
    account: bool,
    /// The sign-in page offers username and password.
    password_login: bool,
    /// The sign-in page offers Sign in with SSO.
    sso: bool,
    /// Identity provider name for the SSO button; `SSO` unless `auth.oidc.display_name` is set.
    sso_name: String,
    /// The signed-in username.
    user: Option<String>,
    /// How `user` signed in.
    method: Option<Method>,
    /// The SSO session was started under the saved SSO settings, so it proves they work.
    sso_current: bool,
}

fn check(username: &str, password: &str) -> Result<(), Fail> {
    check_username(username).map_err(Fail::Bad)?;
    check_password(password).map_err(Fail::Bad)
}

fn check_username(username: &str) -> Result<(), &'static str> {
    if username.trim().is_empty() || username.len() > MAX_FIELD {
        return Err("username must be 1-1024 bytes");
    }
    Ok(())
}

fn check_password(password: &str) -> Result<(), &'static str> {
    if password.chars().count() < MIN_PASSWORD || password.len() > MAX_FIELD {
        return Err("password must be at least 8 characters");
    }
    Ok(())
}

const ADMIN_USERNAME: &str = "INFINIDYSK_ADMIN_USERNAME";
const ADMIN_PASSWORD: &str = "INFINIDYSK_ADMIN_PASSWORD";

/// The admin account a deployment supplies, created at startup when none exists.
/// Deliberately not `Debug`: it holds a password.
pub(crate) struct InitialAdmin {
    username: String,
    password: config::Secret,
}

impl InitialAdmin {
    /// Reads `INFINIDYSK_ADMIN_USERNAME` and `INFINIDYSK_ADMIN_PASSWORD`, each also as
    /// `_FILE`. `None` when neither is set; one without the other, a value outside the
    /// setup bounds or another `INFINIDYSK_ADMIN_` name is an error.
    pub(crate) fn from_vars(vars: &[(String, String)]) -> Result<Option<Self>, config::Error> {
        let known = [ADMIN_USERNAME, ADMIN_PASSWORD];
        let value = |name: &str| vars.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
        for (name, _) in vars {
            let stem = name.trim_suffix("_FILE");
            if name.starts_with("INFINIDYSK_ADMIN_") && !known.contains(&stem) {
                return Err(input(name, "not an admin account variable"));
            }
        }
        let supplied =
            |name: &str| config::supplied_text(name, value(name), value(&format!("{name}_FILE")));
        match (supplied(ADMIN_USERNAME)?, supplied(ADMIN_PASSWORD)?) {
            (None, None) => Ok(None),
            (Some(_), None) => Err(input(
                ADMIN_PASSWORD,
                "must be set with INFINIDYSK_ADMIN_USERNAME",
            )),
            (None, Some(_)) => Err(input(
                ADMIN_USERNAME,
                "must be set with INFINIDYSK_ADMIN_PASSWORD",
            )),
            (Some(username), Some(password)) => {
                check_username(&username).map_err(|reason| input(ADMIN_USERNAME, reason))?;
                check_password(&password).map_err(|reason| input(ADMIN_PASSWORD, reason))?;
                Ok(Some(Self {
                    username,
                    password: config::Secret(password),
                }))
            }
        }
    }
}

fn input(name: &str, reason: &'static str) -> config::Error {
    config::Error::Input {
        path: name.to_owned(),
        reason,
    }
}

/// Whether this client must sign in, and which sign-in methods the page offers.
#[utoipa::path(get, path = "/api/v1/auth", tag = "auth", security(()),
    responses((status = 200, body = AuthStatus)))]
pub(crate) async fn status(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Json<AuthStatus> {
    let account = auth.admin.read().await.is_some();
    let config = auth.config.read().await;
    let a = &config.settings().auth;
    let (sso, password) = (a.oidc.enabled(), a.password_login());
    let sso_name = a.oidc.display_name().to_owned();
    drop(config);
    let session = auth.session(&headers).await;
    Json(AuthStatus {
        required: !auth.exempt(&headers, &extensions).await,
        setup_required: !account && !sso,
        account,
        password_login: account && password,
        sso,
        sso_name,
        method: session.as_ref().map(|s| s.method),
        sso_current: session
            .as_ref()
            .is_some_and(|s| s.method == Method::Sso && s.current),
        user: session.map(|s| s.user),
    })
}

async fn sso_on(auth: &Auth) -> bool {
    auth.config.read().await.settings().auth.oidc.enabled()
}

/// Creates the admin account and signs in; only while none exists.
// ponytail: without INFINIDYSK_ADMIN_USERNAME and INFINIDYSK_ADMIN_PASSWORD, whoever
// reaches a fresh install first claims it; deployments that expose a first run set them.
#[utoipa::path(post, path = "/api/v1/auth/setup", tag = "auth", security(()), request_body = Login,
    responses(
        (status = 204, description = "Signed in; sets the session cookie"),
        (status = 400, body = ApiError),
        (status = 403, body = ApiError, description = "Sign-in uses SSO"),
        (status = 409, body = ApiError, description = "An admin account already exists"),
    ))]
pub(crate) async fn setup(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
    Json(body): Json<Login>,
) -> Result<Response, Fail> {
    if sso_on(&auth).await {
        return Err(Fail::Forbidden(
            "sign-in uses SSO, so no admin account can be created",
        ));
    }
    check(&body.username, &body.password)?;
    if auth.admin.read().await.is_some() {
        return Err(Fail::Conflict);
    }
    let hash = auth.hash(body.password).await?;
    let admin = Admin {
        username: body.username,
        hash,
    };
    let mut current = auth.admin.write().await;
    if current.is_some() || !auth.db.create_admin(&admin.username, &admin.hash).await? {
        return Err(Fail::Conflict);
    }
    *current = Some(admin.clone());
    drop(current);
    tracing::info!("admin account created");
    Ok((StatusCode::NO_CONTENT, auth.issue(&headers, &admin).await).into_response())
}

/// Signs in with the admin username and password and sets the session cookie.
#[utoipa::path(post, path = "/api/v1/auth/login", tag = "auth", security(()), request_body = Login,
    responses(
        (status = 204, description = "Signed in; sets the session cookie"),
        (status = 401, body = ApiError),
        (status = 403, body = ApiError, description = "Password sign-in is turned off"),
        (status = 429, body = ApiError,
            description = "Too many failed sign-ins, a sign-in is already running for this client, or the sign-in table is full; \
                `Retry-After` says when to try again"),
    ))]
pub(crate) async fn login(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(body): Json<Login>,
) -> Result<Response, Fail> {
    if !auth.config.read().await.settings().auth.password_login() {
        return Err(Fail::Forbidden(
            "password sign-in is turned off; sign in with SSO",
        ));
    }
    let Some(admin) = auth.admin.read().await.clone() else {
        return Err(Fail::Unauthorized);
    };
    let peer = peer_ip(&extensions);
    let client = Client::new(auth.client_ip(&headers, peer).await.or(peer));
    let attempt = auth
        .throttle
        .begin(client, Instant::now())
        .map_err(|refused| {
            tracing::debug!(%client, ?refused, "admin login refused before the password check");
            Fail::Throttled(refused)
        })?;
    // Hash first so a wrong username costs the same as a wrong password.
    let password = body.password.clone();
    let hash = admin.hash.clone();
    let (verified, attempt) = run_hash(&auth.hashing, move || {
        (verify_password(&password, &hash), attempt)
    })
    .await?;
    let ok = verified
        // Case-insensitive, as in C#, which stored usernames lowercased.
        && same(
            body.username.to_lowercase().as_bytes(),
            admin.username.to_lowercase().as_bytes(),
        );
    if !ok {
        tracing::warn!(
            %client,
            reason = "wrong username or password",
            "admin login rejected"
        );
        if let Some(block) = attempt.failed(Instant::now()) {
            tracing::warn!(
                %client,
                blocked_s = block.as_secs(),
                reason = "too many failed sign-ins",
                "admin login throttled"
            );
        }
        return Err(Fail::WrongLogin);
    }
    attempt.succeeded();
    let admin = if infinidysk_import::is_legacy(&admin.hash) {
        let admin = Admin {
            hash: auth.hash(body.password).await?,
            ..admin
        };
        auth.db.set_admin(&admin.username, &admin.hash).await?;
        *auth.admin.write().await = Some(admin.clone());
        tracing::info!("admin password carried over from the C# install");
        admin
    } else {
        admin
    };
    Ok((StatusCode::NO_CONTENT, auth.issue(&headers, &admin).await).into_response())
}

/// Signs out by clearing the session cookie.
#[utoipa::path(post, path = "/api/v1/auth/logout", tag = "auth", security(()),
    responses((status = 204, description = "Clears the session cookie")))]
pub(crate) async fn logout(headers: HeaderMap) -> impl IntoResponse {
    (StatusCode::NO_CONTENT, set_cookie(&headers, "", 0))
}

/// Changes the admin password (and optionally username); other password sessions end.
#[utoipa::path(put, path = "/api/v1/auth/password", tag = "auth", request_body = NewPassword,
    responses(
        (status = 204, description = "Changed; a password session gets a fresh cookie"),
        (status = 400, body = ApiError),
    ))]
pub(crate) async fn change_password(
    State(auth): State<Arc<Auth>>,
    headers: HeaderMap,
    Json(body): Json<NewPassword>,
) -> Result<Response, Fail> {
    let Some(current) = auth.admin.read().await.clone() else {
        return Err(Fail::Unauthorized);
    };
    // Read before the new hash ends password sessions.
    let caller = auth.session(&headers).await.map(|s| s.method);
    let username = body.username.unwrap_or(current.username);
    check(&username, &body.password)?;
    if !run_hash(&auth.hashing, move || {
        verify_password(&body.current_password, &current.hash)
    })
    .await?
    {
        return Err(Fail::Bad("current password is wrong"));
    }
    let admin = Admin {
        hash: auth.hash(body.password).await?,
        username,
    };
    auth.db.set_admin(&admin.username, &admin.hash).await?;
    *auth.admin.write().await = Some(admin.clone());
    tracing::info!("admin password changed; other password sessions signed out");
    if caller == Some(Method::Password) {
        return Ok((StatusCode::NO_CONTENT, auth.issue(&headers, &admin).await).into_response());
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn sign(key: &str, expiry: &str, admin: &Admin) -> Hmac<Sha256> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts keys of any length");
    for part in [expiry, "\0", &admin.hash, "\0", &admin.username] {
        mac.update(part.as_bytes());
    }
    mac
}

fn sign_sso(
    key: &str,
    expiry: &str,
    user: &str,
    settings: &str,
    issuer: &str,
    client_id: &str,
) -> Hmac<Sha256> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts keys of any length");
    for part in [
        "sso", "\0", expiry, "\0", user, "\0", settings, "\0", issuer, "\0", client_id,
    ] {
        mac.update(part.as_bytes());
    }
    mac
}

/// Names the settings that decide an SSO sign-in, so a session can say whether it proves
/// the saved ones work. Keyed, so the cookie reveals nothing about the client secret.
pub(crate) fn sso_settings(key: &str, settings: &Settings) -> String {
    let oidc = &settings.auth.oidc;
    // An empty redirect URI is derived from the public URL, so that decides the callback.
    let (source, redirect) = if oidc.redirect_uri.is_empty() {
        ("public-url", settings.network.public_url.as_str())
    } else {
        ("redirect-uri", oidc.redirect_uri.as_str())
    };
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts keys of any length");
    for part in [
        "sso-settings",
        "\0",
        &oidc.issuer,
        "\0",
        &oidc.client_id,
        "\0",
        &oidc.client_secret.0,
        "\0",
        source,
        "\0",
        redirect,
        "\0",
        &oidc.scopes,
        "\0",
        &oidc.username_claim,
    ] {
        mac.update(part.as_bytes());
    }
    URL_SAFE_NO_PAD.encode(&mac.finalize().into_bytes()[..16])
}

/// The `Set-Cookie` value for a session `user` started through SSO under the settings
/// fingerprint `proven`.
pub(crate) fn sso_session(
    headers: &HeaderMap,
    auth: &config::Auth,
    user: &str,
    proven: &str,
) -> String {
    let key = &auth.session_key.0;
    let expiry = (now() + SESSION_SECS).to_string();
    let user = URL_SAFE_NO_PAD.encode(user);
    let mac = sign_sso(
        key,
        &expiry,
        &user,
        proven,
        &auth.oidc.issuer,
        &auth.oidc.client_id,
    )
    .finalize()
    .into_bytes();
    let token = format!(
        "{SSO}{expiry}.{user}.{proven}.{}",
        URL_SAFE_NO_PAD.encode(mac)
    );
    cookie_header(headers, COOKIE, &token, SESSION_SECS, "Strict")
}

pub(crate) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(name)?.strip_prefix('='))
}

fn set_cookie(headers: &HeaderMap, value: &str, max_age: u64) -> [(header::HeaderName, String); 1] {
    [(
        header::SET_COOKIE,
        cookie_header(headers, COOKIE, value, max_age, "Strict"),
    )]
}

/// A `Set-Cookie` value; `Secure` behind an HTTPS proxy.
pub(crate) fn cookie_header(
    headers: &HeaderMap,
    name: &str,
    value: &str,
    max_age: u64,
    same_site: &str,
) -> String {
    let https = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("https"));
    let secure = if https { "; Secure" } else { "" };
    format!("{name}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite={same_site}{secure}")
}

const fn local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_password() -> String {
        format!("placeholder-{}", uuid::Uuid::new_v4().simple())
    }

    #[test]
    fn reset_password_requires_matching_valid_input() {
        let short = "é".repeat(MIN_PASSWORD - 1);
        assert!(reset_password_hash(&short, &short).is_err());
        let password = test_password();
        assert!(reset_password_hash(&password, &format!("{password} ")).is_err());
    }

    #[tokio::test]
    async fn reset_password_preserves_the_account_and_ends_password_sessions() {
        let old = test_password();
        let new = format!(" {old} ");
        let dir = tempfile::tempdir().expect("temporary config folder");
        let url = crate::app::sqlite_url(&dir.path().join("infinidysk.sqlite"));
        let load = async |db: &Db| {
            // Keep the cookie signing key fixed across the restart.
            let env = [(
                "INFINIDYSK__AUTH__SESSION_KEY".to_owned(),
                "placeholder-session-key".to_owned(),
            )];
            let store = ConfigStore::load(db.clone(), env)
                .await
                .expect("load settings");
            Arc::new(
                Auth::load(db.clone(), Arc::new(RwLock::new(store)))
                    .await
                    .expect("load admin"),
            )
        };
        let credentials = |password: &str| {
            Json(Login {
                username: "Admin".to_owned(),
                password: password.to_owned(),
            })
        };

        let db = Db::connect(&url).await.expect("create database");
        let before = load(&db).await;
        let Ok(reply) = setup(
            State(Arc::clone(&before)),
            HeaderMap::new(),
            credentials(&old),
        )
        .await
        else {
            panic!("setup must succeed");
        };
        let cookie = reply.headers()[header::SET_COOKIE]
            .to_str()
            .expect("text cookie")
            .split_once(';')
            .expect("cookie attributes")
            .0;
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, cookie.parse().expect("request cookie"));
        assert!(before.session(&headers).await.is_some());
        drop(before);
        db.close().await;

        let hash = reset_password_hash(&new, &new).expect("matching entries");
        assert!(
            infinidysk_db::reset_admin_password(&url, &hash)
                .await
                .expect("reset")
        );

        let db = Db::connect(&url).await.expect("reopen");
        let after = load(&db).await;
        let Json(state) = status(State(Arc::clone(&after)), headers, Extensions::new()).await;
        assert!(state.account && !state.setup_required && state.user.is_none());
        let (username, stored) = db.admin().await.expect("read").expect("existing admin");
        assert_eq!(username, "Admin");
        assert_eq!(stored, hash);
        let try_login = async |password: &str| {
            login(
                State(Arc::clone(&after)),
                HeaderMap::new(),
                Extensions::new(),
                credentials(password),
            )
            .await
        };
        assert!(matches!(try_login(&old).await, Err(Fail::WrongLogin)));
        let Ok(reply) = try_login(&new).await else {
            panic!("new password must sign in");
        };
        assert_eq!(reply.status(), StatusCode::NO_CONTENT);
        assert!(reply.headers().contains_key(header::SET_COOKIE));
        drop(after);
        db.close().await;
    }
}
