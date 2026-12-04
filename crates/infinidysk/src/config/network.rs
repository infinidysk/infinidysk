//! Trusted proxies and the provider SOCKS5 proxy.

use super::{Error, MASK, Secret, invalid};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Network {
    /// Reverse proxies (addresses or CIDR ranges) whose `X-Forwarded-For` names the
    /// client; every local range by default.
    pub trusted_proxies: Vec<String>,
    /// URL Arrs and browsers use to reach this app, such as the reverse-proxy address;
    /// empty when not set.
    pub public_url: String,
    /// Cap on the total download speed from all providers together; `None` for no
    /// limit. Serving files to players is not limited.
    pub download_limit_mb_per_s: Option<u32>,
    /// SOCKS5 proxy for every Usenet provider connection.
    pub provider_proxy: ProviderProxy,
}

/// The SOCKS5 proxy every Usenet provider connection goes through while `enabled`, at
/// every priority level. It looks up provider names itself. Other traffic, such as Arr
/// and webhook calls, never uses it. A configured proxy that fails is never bypassed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ProviderProxy {
    pub enabled: bool,
    /// Host name or IP address of the proxy.
    pub host: String,
    pub port: u16,
    /// Proxy login; empty for none. SOCKS5 sends it to the proxy unencrypted.
    pub username: String,
    pub password: Secret,
}

/// The usual SOCKS port.
pub(super) const PROXY_DEFAULT_PORT: u16 = 1080;

impl Default for ProviderProxy {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: PROXY_DEFAULT_PORT,
            username: String::new(),
            password: Secret::default(),
        }
    }
}

impl ProviderProxy {
    /// The proxy provider connections take; `None` while it is off.
    pub(crate) const fn route(&self) -> Option<&Self> {
        if self.enabled { Some(self) } else { None }
    }

    /// Where a saved password goes: the host, compared without case, and the port.
    pub(crate) fn destination(&self) -> (String, u16) {
        (self.host.trim().to_ascii_lowercase(), self.port)
    }

    /// Trims and checks each field on its own, on or off.
    pub(crate) fn check_values(&mut self) -> Result<(), Error> {
        self.host = self.host.trim().to_owned();
        self.username = self.username.trim().to_owned();
        if !self.host.is_empty() && !proxy_host_ok(&self.host) {
            return Err(invalid(
                "network.provider_proxy.host",
                "Enter the proxy's host name or IP address, without a scheme or port".to_owned(),
            ));
        }
        if self.port == 0 {
            return Err(invalid(
                "network.provider_proxy.port",
                "Port must be 1 to 65535".to_owned(),
            ));
        }
        // RFC 1929 sends each with a one-byte length.
        if self.username.len() > 255 {
            return Err(invalid(
                "network.provider_proxy.username",
                "The proxy username can be at most 255 bytes".to_owned(),
            ));
        }
        if self.password.0 != MASK && self.password.0.len() > 255 {
            return Err(invalid(
                "network.provider_proxy.password",
                "The proxy password can be at most 255 bytes".to_owned(),
            ));
        }
        Ok(())
    }

    /// What the proxy needs while it is on. Runs after [`Self::check_values`], on the
    /// settings in effect, so a variable that turns it on may rely on a saved host.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if !self.enabled {
            return Ok(());
        }
        if self.host.is_empty() {
            return Err(invalid(
                "network.provider_proxy.host",
                "Enter the proxy's host name or IP address".to_owned(),
            ));
        }
        if self.username.is_empty() != self.password.0.is_empty() {
            let path = if self.username.is_empty() {
                "network.provider_proxy.username"
            } else {
                "network.provider_proxy.password"
            };
            return Err(invalid(
                path,
                "Enter both a proxy username and password, or neither".to_owned(),
            ));
        }
        Ok(())
    }
}

/// A host name or an IP address, nothing around it. A name may end in one dot.
fn proxy_host_ok(host: &str) -> bool {
    let name = host.trim_suffix('.');
    host.parse::<std::net::IpAddr>().is_ok()
        || (host.len() <= 253
            && !name.split('.').any(str::is_empty)
            && !host.contains(|c: char| {
                c.is_whitespace() || c.is_control() || matches!(c, '/' | '@' | ':' | '[' | ']')
            }))
}

impl Default for Network {
    fn default() -> Self {
        Self {
            trusted_proxies: [
                "127.0.0.0/8",
                "10.0.0.0/8",
                "172.16.0.0/12",
                "192.168.0.0/16",
                "169.254.0.0/16",
                "::1/128",
                "fc00::/7",
                "fe80::/10",
            ]
            .map(str::to_owned)
            .into(),
            public_url: String::new(),
            download_limit_mb_per_s: None,
            provider_proxy: ProviderProxy::default(),
        }
    }
}
