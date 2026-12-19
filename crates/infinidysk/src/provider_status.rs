//! Provider connection checks: a one-off login with unsaved settings, a tunnel through an
//! unsaved SOCKS5 proxy, whether each configured provider can connect right now, and a
//! retry that ends a provider's pause.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use infinidysk_nntp::{Client, Connection, Endpoint, Error, PauseKind, Paused};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::admin::{Admin, ApiError, Fail};
use crate::app;
use crate::config;

/// A check gives up after this long in total: the whole connect, through a proxy too.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a check did not run: a speed test holds the providers. Same text as a refused retry.
const BUSY: &str = "A speed test is using the providers. Try again when it ends.";

#[derive(Serialize, ToSchema)]
pub struct ProviderCheck {
    /// Why the server could not be reached or refused the login; absent when it worked.
    error: Option<String>,
}

/// Connects once for a manual check, or `None` while a speed test holds the providers.
/// Holds the admission until the connection is gone, so a speed test that starts next
/// never shares the account with it: an opened connection ends with a QUIT bounded by
/// the client, and a failed connect closes on drop.
async fn connect_once(client: &Client, endpoint: &Endpoint) -> Option<Result<(), Error>> {
    let _admitted = client.admit_check()?;
    let connection = match Connection::connect(endpoint).await {
        Ok(connection) => connection,
        Err(error) => return Some(Err(error)),
    };
    if connection.quit_verified().await.is_err() {
        tracing::debug!("a provider check connection closed without a clean QUIT");
    }
    Some(Ok(()))
}

/// Opens one connection with a provider's settings, saved or not, and logs in, through
/// the saved provider proxy when it is on. A masked password is the saved password of
/// the provider with the same id. Busy, without connecting, while a speed test holds the
/// providers.
#[utoipa::path(post, path = "/api/v1/providers/check", tag = "settings", request_body = config::Provider,
    responses((status = 200, body = ProviderCheck), (status = 400, body = ApiError)))]
pub async fn post_provider_check(
    State(admin): State<Arc<Admin>>,
    Json(mut provider): Json<config::Provider>,
) -> Result<Json<ProviderCheck>, Fail> {
    if provider.password.0 == config::MASK {
        let saved = admin
            .config
            .read()
            .await
            .settings()
            .providers
            .iter()
            .find(|p| p.id == provider.id)
            .map(|p| p.password.clone())
            .ok_or_else(|| Fail::Bad("no saved password for this provider".to_owned()))?;
        provider.password.restore(&saved);
    }
    provider
        .resolve("provider")
        .map_err(|error| Fail::Bad(error.to_string()))?;
    let (_, proxy) = admin.live.route();
    let endpoint = app::endpoint(&provider, &proxy)
        .map_err(|error| Fail::Bad(error.connect_problem()))?
        .with_timeout(CHECK_TIMEOUT);
    Ok(Json(match connect_once(&admin.client, &endpoint).await {
        None => ProviderCheck {
            error: Some(BUSY.to_owned()),
        },
        Some(Ok(())) => ProviderCheck { error: None },
        Some(Err(error)) => {
            tracing::warn!(provider = %provider.name, reason = %error, "provider connection check failed");
            ProviderCheck {
                error: Some(error.connect_problem()),
            }
        }
    }))
}

#[derive(Deserialize, ToSchema)]
pub struct ProxyCheckRequest {
    /// Proxy settings to try, saved or not; tried even while `enabled` is off. A masked
    /// password is the saved one, and only while the host and port are the saved ones.
    proxy: config::ProviderProxy,
    /// Saved provider to reach through the proxy; the first enabled one when absent.
    provider_id: Option<Uuid>,
}

/// Opens a tunnel through a SOCKS5 proxy, saved or not, to a saved provider and reads
/// its greeting with that provider's TLS setting. Stops before the provider login, so
/// the proxy tried never gets the provider's username or password. Changes nothing.
/// Busy, without connecting, while a speed test holds the providers.
#[utoipa::path(post, path = "/api/v1/providers/proxy-check", tag = "settings",
    request_body = ProxyCheckRequest,
    responses((status = 200, body = ProviderCheck), (status = 400, body = ApiError)))]
pub async fn post_proxy_check(
    State(admin): State<Arc<Admin>>,
    Json(request): Json<ProxyCheckRequest>,
) -> Result<Json<ProviderCheck>, Fail> {
    let store = admin.config.read().await;
    let settings = store.settings();
    let provider = match request.provider_id {
        Some(id) => settings
            .providers
            .iter()
            .find(|p| p.id == id)
            .ok_or("The provider to test through no longer exists"),
        None if settings.providers.is_empty() => {
            Err("Add a provider first: the test opens a tunnel to one")
        }
        None => settings
            .providers
            .iter()
            .find(|p| p.enabled)
            .ok_or("Enable a provider first: the test opens a tunnel to one"),
    }
    .cloned()
    .map_err(|message| Fail::Bad(message.to_owned()));
    let saved = settings.network.provider_proxy.clone();
    drop(store);
    let provider = provider?;
    let mut proxy = request.proxy;
    if proxy.password.0 == config::MASK {
        if proxy.destination() != saved.destination() {
            return Err(Fail::Setting(
                "network.provider_proxy.password".to_owned(),
                "The proxy address changed: enter its password, or clear it".to_owned(),
            ));
        }
        proxy.password.restore(&saved.password);
    }
    proxy.enabled = true;
    proxy.check_values()?;
    proxy.validate()?;
    let route = app::provider_proxy(&proxy).map_err(|error| Fail::Bad(error.connect_problem()))?;
    let greeting_only = config::Provider {
        username: String::new(),
        password: config::Secret::default(),
        ..provider
    };
    let endpoint = app::endpoint(&greeting_only, &route)
        .map_err(|error| Fail::Bad(error.connect_problem()))?
        .with_timeout(CHECK_TIMEOUT);
    Ok(Json(match connect_once(&admin.client, &endpoint).await {
        None => ProviderCheck {
            error: Some(BUSY.to_owned()),
        },
        Some(Ok(())) => ProviderCheck { error: None },
        Some(Err(error)) => {
            tracing::warn!(provider = %greeting_only.name, reason = %error, "provider proxy check failed");
            ProviderCheck {
                error: Some(error.connect_problem()),
            }
        }
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    /// A connection opened and the last connect did not fail.
    Connected,
    /// Nothing has needed a connection since the provider was saved.
    Waiting,
    /// Requests failed and the circuit breaker paused the provider.
    Paused,
    /// No connection could be opened.
    Failing,
    /// The provider refused the login: the username, password or account. New
    /// connections wait, then one tries again.
    LoginRejected,
}

#[derive(Serialize, ToSchema)]
pub struct ProviderStatus {
    /// The provider's settings id.
    id: String,
    state: ConnectionState,
    /// Why connecting fails, when `failing` or `login_rejected`.
    error: Option<String>,
    /// Pause left, when `paused`.
    open_for_ms: Option<u64>,
    /// Time until the next login try, while new connections wait after a refusal.
    retry_in_ms: Option<u64>,
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// A refused login outranks any other failure, then a failed connect, then the circuit.
fn connection_state(
    paused: Option<&Paused>,
    connect_error: Option<&str>,
    open: bool,
    connected: bool,
) -> (ConnectionState, Option<String>) {
    match paused {
        Some(paused) if paused.kind == PauseKind::Login => (
            ConnectionState::LoginRejected,
            Some(paused.reason.to_string()),
        ),
        Some(paused) => (ConnectionState::Failing, Some(paused.reason.to_string())),
        None => match connect_error {
            Some(error) => (ConnectionState::Failing, Some(error.to_owned())),
            None if open => (ConnectionState::Paused, None),
            None if connected => (ConnectionState::Connected, None),
            None => (ConnectionState::Waiting, None),
        },
    }
}

/// Connection state of each enabled provider.
#[utoipa::path(get, path = "/api/v1/providers/status", tag = "settings",
    responses((status = 200, body = Vec<ProviderStatus>)))]
pub async fn get_provider_status(State(admin): State<Arc<Admin>>) -> Json<Vec<ProviderStatus>> {
    Json(
        admin
            .client
            .stats()
            .into_iter()
            .map(|p| {
                let (state, error) = connection_state(
                    p.paused.as_ref(),
                    p.connect_error.as_deref(),
                    p.open_for.is_some(),
                    p.connected,
                );
                ProviderStatus {
                    id: p.key,
                    state,
                    error,
                    open_for_ms: p
                        .open_for
                        .filter(|_| state == ConnectionState::Paused)
                        .map(millis),
                    retry_in_ms: p.paused.map(|paused| millis(paused.retry_in)),
                }
            })
            .collect(),
    )
}

/// Tries a login to a provider in use now, as its next automatic try would, and ends its
/// pause when that works. Shares a login already being tried. Changes no settings.
#[utoipa::path(post, path = "/api/v1/providers/{id}/retry", tag = "settings",
    params(("id" = Uuid, Path)),
    responses((status = 200, body = ProviderCheck), (status = 404, body = ApiError)))]
pub async fn post_provider_retry(
    State(admin): State<Arc<Admin>>,
    Path(id): Path<Uuid>,
) -> Result<Json<ProviderCheck>, Fail> {
    let result = admin
        .client
        .retry(&id.to_string())
        .await
        .ok_or(Fail::NotFound)?;
    if result.is_ok() {
        tracing::info!(provider = %id, "provider connects again after a retry");
    }
    Ok(Json(ProviderCheck {
        error: result.err().map(|reason| reason.to_string()),
    }))
}

#[cfg(test)]
mod tests {
    use infinidysk_nntp::{
        Busy, DiagnosticRequest, DiagnosticTarget, Downloads, Pool, PoolConfig, Provider, Reserve,
        TlsMode, Usage,
    };
    use infinidysk_testkit::{LoopbackServer, QuitReply};
    use tokio_util::sync::CancellationToken;

    use super::*;

    #[tokio::test]
    async fn a_check_and_a_speed_test_lease_never_share_the_provider() {
        let server = LoopbackServer::start([]).await.unwrap();
        let endpoint = || {
            let port = server.addr().port();
            Endpoint::new("127.0.0.1", port, TlsMode::Plain, None, CHECK_TIMEOUT).unwrap()
        };
        let config = PoolConfig {
            max_connections: 2,
            pipeline_depth: 1,
            idle_timeout: Duration::from_secs(30),
            min_connections: 0,
        };
        let client = Arc::new(Client::new([Provider {
            pool: Pool::new(endpoint(), config, Downloads::new(8)).unwrap(),
            key: "p".to_owned(),
            name: "p".to_owned(),
            priority: 0,
            backbone: None,
        }]));
        let lease = || {
            client.diagnose(DiagnosticRequest {
                target: DiagnosticTarget::Enabled {
                    key: "p".to_owned(),
                    reserve: Reserve::Primary,
                },
                siblings: Vec::new(),
                depth: 1,
                meter: Arc::new(Usage::default()),
                uncapped: false,
                wait: Duration::from_millis(100),
                cancel: CancellationToken::new(),
            })
        };

        // A check while a lease is held is busy and never dials.
        let lease_held = lease().await.unwrap();
        assert!(connect_once(&client, &endpoint()).await.is_none());
        assert_eq!(server.peak_connections(), 0);
        drop(lease_held);

        // A check that worked ends with QUIT.
        assert!(matches!(
            connect_once(&client, &endpoint()).await,
            Some(Ok(()))
        ));
        assert_eq!(server.quit_commands(), 1);

        // The check keeps its admission until its bounded QUIT gives up: no lease meanwhile.
        server.answer_quit(QuitReply::Hang);
        let check = tokio::spawn({
            let client = Arc::clone(&client);
            let endpoint = endpoint();
            async move { connect_once(&client, &endpoint).await.map(|r| r.is_ok()) }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while server.quit_commands() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the check sent QUIT");
        assert_eq!(lease().await.err(), Some(Busy::Deadline("background work")));
        assert_eq!(check.await.unwrap(), Some(true));
        assert!(lease().await.is_ok());
    }

    #[test]
    fn a_refused_login_outranks_every_other_state() {
        let paused = |kind| Paused {
            kind,
            retry_in: Duration::from_secs(60),
            reason: "refused".into(),
        };
        let login = paused(PauseKind::Login);
        let limit = paused(PauseKind::Limit);
        let cases = [
            (
                Some(&login),
                Some("x"),
                true,
                true,
                ConnectionState::LoginRejected,
                Some("refused"),
            ),
            (
                Some(&limit),
                None,
                true,
                false,
                ConnectionState::Failing,
                Some("refused"),
            ),
            (
                None,
                Some("x"),
                true,
                true,
                ConnectionState::Failing,
                Some("x"),
            ),
            (None, None, true, true, ConnectionState::Paused, None),
            (None, None, false, true, ConnectionState::Connected, None),
            (None, None, false, false, ConnectionState::Waiting, None),
        ];
        for (paused, error, open, connected, state, shown) in cases {
            let (got, text) = connection_state(paused, error, open, connected);
            assert_eq!((got, text.as_deref()), (state, shown));
        }
    }
}
