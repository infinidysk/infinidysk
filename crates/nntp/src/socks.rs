//! SOCKS5 client (RFC 1928, with RFC 1929 username/password login): opens a tunnel to a
//! provider through the proxy that every provider connection uses.

use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::connection::Stage;
use crate::{Credentials, Error};

const VERSION: u8 = 5;
const NO_LOGIN: u8 = 0;
const PASSWORD: u8 = 2;
const NO_METHOD: u8 = 0xFF;
const CONNECT: u8 = 1;
const IPV4: u8 = 1;
const DOMAIN: u8 = 3;
const IPV6: u8 = 4;
const HOST_UNREACHABLE: u8 = 4;
const REFUSED: u8 = 5;
const TTL_EXPIRED: u8 = 6;

/// The SOCKS5 proxy every provider connection goes through. Build one per route and
/// share it: it remembers whether the proxy is down, so an outage is reported once for
/// all providers. The proxy looks up provider names itself.
pub struct Proxy {
    host: String,
    port: u16,
    credentials: Option<Credentials>,
    down: AtomicBool,
}

impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proxy")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("credentials", &self.credentials)
            .finish_non_exhaustive()
    }
}

impl Proxy {
    /// A username and password must each be 1 to 255 bytes, as RFC 1929 allows.
    pub fn new(
        host: impl Into<String>,
        port: u16,
        credentials: Option<Credentials>,
    ) -> Result<Self, Error> {
        let host = host.into();
        if host.is_empty() || port == 0 {
            return Err(Error::InvalidArgument("proxy address"));
        }
        if let Some(c) = &credentials
            && !(login_field_ok(&c.username) && login_field_ok(&c.password))
        {
            return Err(Error::InvalidArgument("proxy login"));
        }
        Ok(Self {
            host,
            port,
            credentials,
            down: AtomicBool::new(false),
        })
    }

    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    pub(crate) const fn port(&self) -> u16 {
        self.port
    }

    /// Reports a connect that failed at the proxy: a warning for the first one of an
    /// outage, debug for the rest. Logs name the proxy by port only: a support pack masks
    /// only the proxy saved now, so the name of one used before would stay readable.
    pub(crate) fn failed(&self, provider: &str, reason: &str) {
        let port = self.port;
        if self.down.swap(true, Ordering::Relaxed) {
            tracing::debug!(port, provider, reason, "SOCKS5 proxy still fails");
        } else {
            tracing::warn!(
                port,
                reason,
                "cannot use the SOCKS5 proxy; new provider connections wait until it works"
            );
        }
    }

    /// The proxy opened a tunnel, or reached the provider and found it down; ends an
    /// outage [`failed`](Self::failed) reported.
    fn reached(&self) {
        if self.down.swap(false, Ordering::Relaxed) {
            tracing::info!(port = self.port, "the SOCKS5 proxy works again");
        }
    }
}

/// RFC 1929 sends each field with a one-byte length.
fn login_field_ok(field: &str) -> bool {
    (1..=255).contains(&field.len())
}

/// Opens a tunnel to `host:port` over `stream`, a TCP connection to `proxy`. Sets
/// `stage` to [`Stage::Tunnel`] once the proxy took the login. A CONNECT reply that the
/// provider is unreachable, refused or timed out is [`Error::Tunnel`], the provider's
/// fault; any other failure is [`Error::Proxy`]. Reads exactly the proxy's reply: bytes
/// the provider sends next, such as a greeting, stay in `stream`.
pub(crate) async fn connect<S>(
    stream: &mut S,
    proxy: &Proxy,
    host: &str,
    port: u16,
    stage: &mut Stage,
) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request = connect_request(host, port)?;
    // With a login set, only the login is offered: a proxy that also takes clients
    // without one could otherwise pick that, and a wrong password would go unnoticed.
    let offer: &[u8] = if proxy.credentials.is_some() {
        &[VERSION, 1, PASSWORD]
    } else {
        &[VERSION, 1, NO_LOGIN]
    };
    stream.write_all(offer).await?;
    let mut choice = [0; 2];
    stream.read_exact(&mut choice).await?;
    if choice[0] != VERSION {
        return Err(fault("did not answer as a SOCKS5 proxy"));
    }
    match (choice[1], &proxy.credentials) {
        (NO_LOGIN, None) => {}
        (PASSWORD, Some(credentials)) => login(stream, credentials).await?,
        (PASSWORD | NO_METHOD, None) => return Err(fault("needs a username and password")),
        (NO_METHOD, Some(_)) => {
            return Err(fault("does not accept a username and password"));
        }
        _ => return Err(fault("chose a login method infinidysk did not offer")),
    }

    stream.write_all(&request).await?;
    *stage = Stage::Tunnel;
    let mut reply = [0; 2];
    stream.read_exact(&mut reply).await?;
    if reply[0] != VERSION {
        return Err(fault("sent a malformed reply"));
    }
    match reply[1] {
        0 => {}
        // The provider did not answer the proxy: that provider's fault.
        code @ (HOST_UNREACHABLE | REFUSED | TTL_EXPIRED) => {
            proxy.reached();
            return Err(Error::Tunnel(code));
        }
        // The proxy itself cannot do it: its rules, network or features.
        code => {
            return Err(Error::Proxy(
                format!("refused the tunnel: {}", reply_text(code)).into(),
            ));
        }
    }
    // The proxy said the provider accepted: a stall in the rest of its reply is the
    // proxy's, not the provider's.
    *stage = Stage::Proxy;
    // The reserved byte, then the address the proxy bound for the tunnel: read past
    // them, never used.
    let mut rest = [0; 2];
    stream.read_exact(&mut rest).await?;
    let len = match rest[1] {
        IPV4 => 4,
        IPV6 => 16,
        DOMAIN => usize::from(stream.read_u8().await?),
        _ => return Err(fault("sent a malformed reply")),
    };
    let mut bound = [0; 255 + 2];
    stream.read_exact(&mut bound[..len + 2]).await?;
    proxy.reached();
    Ok(())
}

async fn login<S>(stream: &mut S, credentials: &Credentials) -> Result<(), Error>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (user, password) = (
        credentials.username.as_bytes(),
        credentials.password.as_bytes(),
    );
    let (Ok(user_len), Ok(password_len)) = (u8::try_from(user.len()), u8::try_from(password.len()))
    else {
        return Err(Error::InvalidArgument("proxy login"));
    };
    let mut request = Vec::with_capacity(3 + user.len() + password.len());
    request.extend([1, user_len]);
    request.extend_from_slice(user);
    request.push(password_len);
    request.extend_from_slice(password);
    stream.write_all(&request).await?;
    let mut reply = [0; 2];
    stream.read_exact(&mut reply).await?;
    // The version byte is not checked: proxies differ in what they send there.
    if reply[1] != 0 {
        return Err(fault("rejected the username or password"));
    }
    Ok(())
}

/// The CONNECT request for `host:port`. An IP literal goes as its address type; a name
/// goes as a name, for the proxy to look up.
fn connect_request(host: &str, port: u16) -> Result<Vec<u8>, Error> {
    let mut request = vec![VERSION, CONNECT, 0];
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            request.push(IPV4);
            request.extend(ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            request.push(IPV6);
            request.extend(ip.octets());
        }
        Err(_) => {
            let len = u8::try_from(host.len())
                .ok()
                .filter(|&len| len > 0)
                .ok_or(Error::InvalidArgument("host"))?;
            request.extend([DOMAIN, len]);
            request.extend_from_slice(host.as_bytes());
        }
    }
    request.extend(port.to_be_bytes());
    Ok(request)
}

fn fault(reason: &str) -> Error {
    Error::Proxy(reason.into())
}

/// What a SOCKS5 CONNECT reply code means (RFC 1928 §6).
pub(crate) fn reply_text(code: u8) -> String {
    match code {
        1 => "general failure".to_owned(),
        2 => "not allowed by its rules".to_owned(),
        3 => "network unreachable".to_owned(),
        4 => "host unreachable".to_owned(),
        5 => "connection refused".to_owned(),
        6 => "timed out".to_owned(),
        7 => "command not supported".to_owned(),
        8 => "address type not supported".to_owned(),
        code => format!("reply code {code}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn incomplete_success_reply_is_still_the_proxys_responsibility() {
        let proxy = Proxy::new("proxy.invalid", 1080, None).unwrap();
        // Select anonymous login, then stop after the success code, after the address
        // type, or partway through the bound address.
        for sent in [
            &[5, 0, 5, 0][..],
            &[5, 0, 5, 0, 0][..],
            &[5, 0, 5, 0, 0, IPV4][..],
            &[5, 0, 5, 0, 0, IPV4, 127, 0][..],
        ] {
            let (mut client, mut server) = tokio::io::duplex(128);
            server.write_all(sent).await.unwrap();
            let mut stage = Stage::Resolve;
            {
                let handshake = connect(&mut client, &proxy, "news.invalid", 119, &mut stage);
                tokio::pin!(handshake);
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                assert!(handshake.poll(&mut cx).is_pending(), "{sent:?}");
            }
            assert_eq!(stage, Stage::Proxy, "{sent:?}");
        }
    }

    #[test]
    fn connect_request_sends_names_and_addresses_by_type() {
        assert_eq!(
            connect_request("news.invalid", 563).ok(),
            Some([&[5, 1, 0, 3, 12][..], b"news.invalid", &[2, 51]].concat())
        );
        assert_eq!(
            connect_request("192.0.2.7", 119).ok(),
            Some(vec![5, 1, 0, 1, 192, 0, 2, 7, 0, 119])
        );
        let v6 = connect_request("2001:db8::1", 119).ok().unwrap_or_default();
        assert_eq!((v6[3], v6.len()), (IPV6, 4 + 16 + 2));
        assert!(connect_request(&"a".repeat(256), 119).is_err());
    }

    #[test]
    fn proxy_login_fields_must_fit_rfc_1929() {
        let login = |username: &str, password: &str| {
            Some(Credentials {
                username: username.to_owned(),
                password: password.to_owned(),
            })
        };
        assert!(Proxy::new("proxy.invalid", 1080, login("u", "p")).is_ok());
        assert!(Proxy::new("proxy.invalid", 1080, login("", "p")).is_err());
        assert!(Proxy::new("proxy.invalid", 1080, login("u", &"p".repeat(256))).is_err());
        assert!(Proxy::new("proxy.invalid", 0, None).is_err());
        assert!(Proxy::new("", 1080, None).is_err());
    }

    #[test]
    fn debug_never_prints_the_password() {
        let proxy = Proxy::new(
            "proxy.invalid",
            1080,
            Some(Credentials {
                username: "user".to_owned(),
                password: "hunter2-secret".to_owned(),
            }),
        );
        assert!(!format!("{proxy:?}").contains("hunter2"));
    }
}
