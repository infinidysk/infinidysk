//! Fixed texts for failed PostgreSQL connections.
//!
//! A connection attempt holds the password, and the driver builds some messages from the
//! connection settings: one prints a character of a password that SCRAM login refuses.
//! So a failed attempt keeps only typed facts (the step, the I/O error kind, the
//! SQLSTATE) and shows a fixed text. The driver's text is never kept, logged or chained
//! as a source.

use std::fmt;
use std::io;

/// The start of sqlx's text when `SASLprep` refuses the password or user name. Only picks
/// the more specific message; any other configuration error gets [`ConnectFailure::Login`].
const SASLPREP: &str = "Failed to saslprep ";

/// Why a PostgreSQL connection failed, without the driver's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectFailure {
    /// The URL did not parse.
    InvalidUrl,
    Network(io::ErrorKind),
    Tls,
    /// SQLSTATE 28P01.
    BadLogin,
    /// SQLSTATE 28000: `pg_hba.conf` refused the address, or the role does not exist.
    NotAllowed,
    /// SQLSTATE 3D000.
    NoDatabase,
    /// SQLSTATE 53300.
    Busy,
    /// SQLSTATE 57P03.
    Starting,
    /// Another SQLSTATE. The code is server text, like the message, so it is not kept.
    Refused,
    /// `SASLprep` refused the password or user name, so SCRAM login cannot run.
    NotSaslprep,
    /// The login exchange failed some other way.
    Login,
    TimedOut,
    /// The sqlx variant's name.
    Other(&'static str),
}

impl From<&sqlx::Error> for ConnectFailure {
    /// A failed connection attempt.
    fn from(error: &sqlx::Error) -> Self {
        match error {
            // rustls reports a failed handshake (untrusted or expired certificate, wrong
            // name, a TLS alert) as `InvalidData`, and sqlx passes it on as `Io`. Nothing
            // else on the connect path uses that kind.
            sqlx::Error::Io(e) if e.kind() == io::ErrorKind::InvalidData => Self::Tls,
            sqlx::Error::Io(e) => Self::Network(e.kind()),
            sqlx::Error::Tls(_) => Self::Tls,
            sqlx::Error::Database(e) => match e.code().as_deref() {
                Some("28P01") => Self::BadLogin,
                Some("28000") => Self::NotAllowed,
                Some("3D000") => Self::NoDatabase,
                Some("53300") => Self::Busy,
                Some("57P03") => Self::Starting,
                _ => Self::Refused,
            },
            sqlx::Error::Configuration(e) => Self::configuration(&e.to_string()),
            sqlx::Error::Protocol(_) => Self::Login,
            sqlx::Error::PoolTimedOut => Self::TimedOut,
            sqlx::Error::PoolClosed => Self::Other("pool closed"),
            sqlx::Error::WorkerCrashed => Self::Other("worker crashed"),
            _ => Self::Other("unexpected driver error"),
        }
    }
}

impl ConnectFailure {
    /// Whether the server could not be reached or would not take a connection now: a
    /// network error, a timeout, too many connections, or a server that is starting or
    /// stopping. The connection settings and the client may be fine. A bad URL, TLS or
    /// login are not counted: a new build of the client can cause those.
    #[must_use]
    pub const fn is_unreachable(&self) -> bool {
        matches!(
            self,
            Self::Network(_) | Self::TimedOut | Self::Busy | Self::Starting
        )
    }

    /// A configuration error raised while connecting.
    pub(crate) fn configuration(text: &str) -> Self {
        if text.starts_with(SASLPREP) {
            Self::NotSaslprep
        } else {
            Self::Login
        }
    }
}

impl fmt::Display for ConnectFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl => f.write_str(
                "the PostgreSQL URL is invalid; check its host, port, sslmode and percent-encoding",
            ),
            Self::Network(kind) => {
                let hint = match kind {
                    io::ErrorKind::ConnectionRefused => {
                        "check the host and port, and that PostgreSQL is running"
                    }
                    io::ErrorKind::TimedOut => "check the host, port and firewall",
                    io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => {
                        "check the host and the network"
                    }
                    // A host name that does not resolve lands here, as an uncategorized
                    // error whose kind would only say "uncategorized error".
                    _ => {
                        return f.write_str(
                            "could not find or reach the PostgreSQL server; check the host \
                             name, port and network",
                        );
                    }
                };
                write!(f, "could not reach the PostgreSQL server ({kind}); {hint}")
            }
            Self::Tls => f.write_str(
                "the TLS connection to PostgreSQL failed; check sslmode and sslrootcert",
            ),
            Self::BadLogin => f.write_str("PostgreSQL rejected the user name or password"),
            Self::NotAllowed => f.write_str(
                "PostgreSQL refused this user; check that the user exists and that \
                 pg_hba.conf allows this address",
            ),
            Self::NoDatabase => f.write_str("the PostgreSQL database does not exist"),
            Self::Busy => f.write_str("PostgreSQL has too many connections"),
            Self::Starting => f.write_str("PostgreSQL is starting up or shutting down"),
            Self::Refused => f.write_str("PostgreSQL refused the connection"),
            Self::NotSaslprep => f.write_str(
                "the PostgreSQL password or user name has a character SCRAM login does not \
                 accept, such as a control character or an emoji",
            ),
            Self::Login => f.write_str("PostgreSQL login failed in an unexpected way"),
            Self::TimedOut => f.write_str(
                "PostgreSQL did not accept a connection in time; check that the server is \
                 running and reachable",
            ),
            Self::Other(what) => write!(f, "could not connect to PostgreSQL ({what})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::Duration;

    use infinidysk_testkit::{FakePostgres, Login};
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

    use super::*;
    use crate::{Db, Error, transfer};

    /// Short, and in none of the fixed texts.
    const PASSWORD: &str = "qz7";

    /// A loopback URL, pinned against `PGSSLMODE` and `PGHOSTADDR`.
    fn url(addr: SocketAddr, password: &str, sslmode: &str) -> String {
        let password = utf8_percent_encode(password, NON_ALPHANUMERIC);
        format!("postgres://user:{password}@{addr}/db?sslmode={sslmode}&hostaddr=127.0.0.1")
    }

    /// The failure and every text it shows.
    fn failure(error: Error) -> (ConnectFailure, String) {
        let text = format!("{error} {error:?} {:?}", std::error::Error::source(&error));
        match error {
            Error::PostgresConnect(failure) => (failure, text),
            other => panic!("not a connect failure: {other}"),
        }
    }

    async fn transfer_failure(url: &str) -> (ConnectFailure, String) {
        failure(
            transfer::connect(url, Duration::from_secs(5))
                .await
                .expect_err("the fake server never lets a login finish"),
        )
    }

    async fn pool_failure(url: &str) -> (ConnectFailure, String) {
        failure(
            Db::connect(url)
                .await
                .expect_err("the fake server never lets a login finish"),
        )
    }

    async fn rejecting(code: &str) -> FakePostgres {
        FakePostgres::start(Login::Reject {
            code: code.to_owned(),
            message: format!("password {PASSWORD} for user is wrong"),
        })
        .await
        .expect("bind loopback")
    }

    #[tokio::test]
    async fn scram_refused_password_names_no_character() {
        let server = FakePostgres::start(Login::Scram)
            .await
            .expect("bind loopback");
        // A private-use character and an emoji, which Unicode 3.2 does not assign.
        for odd in ['\u{e000}', '\u{1f600}'] {
            let password = format!("pw{odd}");
            for (failure, text) in [
                transfer_failure(&url(server.addr(), &password, "prefer")).await,
                pool_failure(&url(server.addr(), &password, "disable")).await,
            ] {
                assert_eq!(failure, ConnectFailure::NotSaslprep, "{text}");
                assert!(!text.contains(odd), "{text}");
            }
        }
    }

    #[tokio::test]
    async fn scram_with_an_accepted_password_ends_in_a_rejection() {
        let server = FakePostgres::start(Login::Scram)
            .await
            .expect("bind loopback");
        let (failure, text) = tokio::time::timeout(
            Duration::from_secs(5),
            transfer_failure(&url(server.addr(), PASSWORD, "disable")),
        )
        .await
        .expect("the fake server answers client-final");
        assert_eq!(failure, ConnectFailure::BadLogin, "{text}");
    }

    #[tokio::test]
    async fn rejected_login_hides_the_server_text() {
        let server = rejecting("28P01").await;
        let url = url(server.addr(), PASSWORD, "disable");
        for (failure, text) in [transfer_failure(&url).await, pool_failure(&url).await] {
            assert_eq!(failure, ConnectFailure::BadLogin, "{text}");
            assert!(!text.contains(PASSWORD), "{text}");
        }
    }

    #[tokio::test]
    async fn unknown_sqlstate_shows_neither_code_nor_message() {
        // A five-character password could come back as the code.
        let server = rejecting("QZ7AB").await;
        let (failure, text) = transfer_failure(&url(server.addr(), PASSWORD, "disable")).await;
        assert_eq!(failure, ConnectFailure::Refused);
        assert!(!text.contains("QZ7AB"), "{text}");
        assert!(!text.contains(PASSWORD), "{text}");
    }

    #[tokio::test]
    async fn refused_port_is_a_network_failure() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let addr = listener.local_addr().expect("local addr");
        drop(listener);
        let (failure, text) = transfer_failure(&url(addr, PASSWORD, "disable")).await;
        assert_eq!(
            failure,
            ConnectFailure::Network(std::io::ErrorKind::ConnectionRefused)
        );
        assert!(text.contains("connection refused"), "{text}");
        assert!(!text.contains(PASSWORD), "{text}");
    }

    #[test]
    fn an_unnamed_network_error_shows_no_kind() {
        // A failed host name lookup has a kind std cannot name outside itself; `Other`
        // takes the same branch.
        let text = ConnectFailure::Network(io::ErrorKind::Other).to_string();
        assert_eq!(
            text,
            "could not find or reach the PostgreSQL server; check the host name, port and network"
        );
    }

    #[tokio::test]
    async fn tls_required_but_refused() {
        let server = rejecting("28P01").await;
        let (failure, text) = transfer_failure(&url(server.addr(), PASSWORD, "require")).await;
        assert_eq!(failure, ConnectFailure::Tls, "{text}");
    }

    #[tokio::test]
    async fn untrusted_certificate_is_a_tls_failure() {
        let server = FakePostgres::start(Login::UntrustedTls)
            .await
            .expect("bind loopback");
        let url = url(server.addr(), PASSWORD, "verify-ca");
        for (failure, text) in [transfer_failure(&url).await, pool_failure(&url).await] {
            assert_eq!(failure, ConnectFailure::Tls, "{text}");
            assert!(text.contains("sslrootcert"), "{text}");
        }
    }

    #[test]
    fn migration_configuration_errors_lose_their_text() {
        use sqlx::migrate::MigrateError;

        let config = || sqlx::Error::Configuration(format!("bad setting {PASSWORD}").into());
        for error in [
            Error::from(MigrateError::Execute(config())),
            Error::from(MigrateError::ExecuteMigration(config(), 7)),
            crate::migrated(Err(MigrateError::Execute(config()))).expect_err("failed"),
        ] {
            assert!(matches!(error, Error::Settings), "{error}");
            assert!(!format!("{error} {error:?}").contains(PASSWORD));
        }
    }

    #[tokio::test]
    async fn invalid_url_hides_the_password() {
        let url = format!("postgres://user:{PASSWORD}@host:99999/db");
        let (failure, text) = transfer_failure(&url).await;
        assert_eq!(failure, ConnectFailure::InvalidUrl);
        assert!(!text.contains(PASSWORD), "{text}");
        let (failure, text) = pool_failure(&url).await;
        assert_eq!(failure, ConnectFailure::InvalidUrl);
        assert!(!text.contains(PASSWORD), "{text}");
        let (failure, _) = failure_of(transfer::describe(&url));
        assert_eq!(failure, ConnectFailure::InvalidUrl);
    }

    fn failure_of(result: Result<String, Error>) -> (ConnectFailure, String) {
        failure(result.expect_err("invalid"))
    }

    #[test]
    fn key_value_dsn_is_refused_without_echo() {
        let error =
            transfer::describe(&format!("host=h password={PASSWORD}")).expect_err("not a URL");
        assert!(matches!(error, Error::NotPostgres));
        assert!(!format!("{error} {error:?}").contains(PASSWORD));
    }

    #[test]
    fn driver_settings_errors_lose_their_text() {
        let error = Error::from(sqlx::Error::Configuration(
            format!("bad setting {PASSWORD}").into(),
        ));
        assert!(matches!(error, Error::Settings));
        assert!(!format!("{error} {error:?}").contains(PASSWORD));
        let error = Error::from(sqlx::Error::Configuration(
            "Failed to saslprep password: Error(ProhibitedCharacter('\u{e000}'))".into(),
        ));
        assert!(matches!(
            error,
            Error::PostgresConnect(ConnectFailure::NotSaslprep)
        ));
    }

    #[test]
    fn configuration_text_is_never_kept() {
        let saslprep = sqlx::Error::Configuration(
            "Failed to saslprep password: Error(ProhibitedCharacter('\u{e000}'))".into(),
        );
        assert_eq!(ConnectFailure::from(&saslprep), ConnectFailure::NotSaslprep);
        let other = sqlx::Error::Configuration("something with hunter2".into());
        let failure = ConnectFailure::from(&other);
        assert_eq!(failure, ConnectFailure::Login);
        assert!(!format!("{failure} {failure:?}").contains("hunter2"));
    }

    #[test]
    fn only_a_server_that_is_down_or_busy_is_unreachable() {
        let unreachable = [
            ConnectFailure::Network(io::ErrorKind::ConnectionRefused),
            ConnectFailure::TimedOut,
            ConnectFailure::Busy,
            ConnectFailure::Starting,
        ];
        assert!(unreachable.iter().all(ConnectFailure::is_unreachable));
        let the_client = [
            ConnectFailure::InvalidUrl,
            ConnectFailure::Tls,
            ConnectFailure::BadLogin,
            ConnectFailure::NotAllowed,
            ConnectFailure::NoDatabase,
            ConnectFailure::Refused,
            ConnectFailure::NotSaslprep,
            ConnectFailure::Login,
            ConnectFailure::Other("worker crashed"),
        ];
        assert!(!the_client.iter().any(ConnectFailure::is_unreachable));
    }
}
