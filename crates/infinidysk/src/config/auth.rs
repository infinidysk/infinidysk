//! Sign-in: the admin login mode, API secrets and OIDC.

use super::{Error, Secret, invalid};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Sign-in choices and admin API secrets; the admin login itself lives in the accounts table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Auth {
    /// `X-Api-Key` for scripts calling the admin API; separate from the SAB key.
    pub api_key: Secret,
    /// Signs UI session cookies; changing it logs everyone out.
    pub session_key: Secret,
    /// Who must sign in to the web UI and admin API.
    pub mode: AuthMode,
    /// Sign in with the admin username and password. Turning it off takes effect only
    /// while SSO is set up.
    pub local_login: bool,
    /// Single sign-on through one OIDC provider.
    pub oidc: Oidc,
}

impl Default for Auth {
    fn default() -> Self {
        Self {
            api_key: Secret::default(),
            session_key: Secret::default(),
            mode: AuthMode::default(),
            local_login: true,
            oidc: Oidc::default(),
        }
    }
}

impl Auth {
    /// Username and password sign-in is accepted; always while SSO is off.
    #[must_use]
    pub fn password_login(&self) -> bool {
        self.local_login || !self.oidc.enabled()
    }
}

/// SSO through one OIDC provider; on while `issuer` is set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Oidc {
    /// Issuer URL exactly as the provider publishes it; empty turns SSO off.
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Secret,
    /// Callback registered at the provider. Empty means `network.public_url`, else the
    /// address the browser used, plus `/auth/oidc/callback`.
    pub redirect_uri: String,
    /// Space-separated; `openid` is always requested.
    pub scopes: String,
    /// ID-token claim shown as the username; then `preferred_username`, `email`, `sub`.
    pub username_claim: String,
    /// Shown on the sign-in page as "Sign in with <name>"; empty shows `SSO`.
    pub display_name: String,
}

impl Default for Oidc {
    fn default() -> Self {
        Self {
            issuer: String::new(),
            client_id: String::new(),
            client_secret: Secret::default(),
            redirect_uri: String::new(),
            scopes: "openid profile email".to_owned(),
            username_claim: "preferred_username".to_owned(),
            display_name: String::new(),
        }
    }
}

impl Oidc {
    #[must_use]
    pub fn enabled(&self) -> bool {
        !self.issuer.is_empty()
    }

    /// Whether both point at one issuer. A missing or extra trailing slash is a typo, not
    /// another issuer.
    pub(super) fn same_issuer(&self, other: &Self) -> bool {
        let [a, b] = [self, other].map(|o| o.issuer.trim().trim_end_matches('/'));
        a == b
    }

    /// The provider name the sign-in page shows.
    #[must_use]
    pub fn display_name(&self) -> &str {
        if self.display_name.is_empty() {
            "SSO"
        } else {
            &self.display_name
        }
    }

    /// Trims the fields and checks the ones that are valid or not on their own: the
    /// display name, and the issuer when one is set (it turns SSO on).
    pub(super) fn check_values(&mut self) -> Result<(), Error> {
        self.issuer = self.issuer.trim().to_owned();
        self.client_id = self.client_id.trim().to_owned();
        self.redirect_uri = self.redirect_uri.trim().to_owned();
        self.username_claim = self.username_claim.trim().to_owned();
        self.display_name = self
            .display_name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        self.scopes = self.scopes.split_whitespace().collect::<Vec<_>>().join(" ");
        if self.display_name.chars().count() > MAX_DISPLAY_NAME
            || self.display_name.chars().any(char::is_control)
        {
            return Err(invalid(
                "auth.oidc.display_name",
                format!("Display name must be plain text of at most {MAX_DISPLAY_NAME} characters"),
            ));
        }
        if self.enabled() && !issuer_ok(&self.issuer) {
            return Err(invalid(
                "auth.oidc.issuer",
                "Issuer must be an https:// address without a query (http:// only on this machine)"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    /// Trims and checks every field.
    pub(crate) fn validate(&mut self) -> Result<(), Error> {
        self.check_values()?;
        self.check_required()
    }

    /// The fields SSO needs, checked only while it is on, so clearing the issuer alone
    /// always turns SSO off. Runs after [`Self::check_values`].
    pub(super) fn check_required(&self) -> Result<(), Error> {
        if !self.enabled() {
            return Ok(());
        }
        if self.client_id.is_empty() {
            return Err(invalid(
                "auth.oidc.client_id",
                "SSO needs the client ID from your identity provider".to_owned(),
            ));
        }
        if self.client_secret.0.is_empty() {
            return Err(invalid(
                "auth.oidc.client_secret",
                "SSO needs the client secret from your identity provider".to_owned(),
            ));
        }
        if !self.redirect_uri.is_empty() && !redirect_ok(&self.redirect_uri) {
            return Err(invalid(
                "auth.oidc.redirect_uri",
                "Redirect URI must be an http:// or https:// address without a fragment".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Fits the sign-in button on a phone screen.
const MAX_DISPLAY_NAME: usize = 40;

/// `https://`, or `http://` to this machine ([`crate::oidc::secure`]), with no query or
/// fragment. The trailing slash stays: discovery compares the issuer exactly.
fn issuer_ok(issuer: &str) -> bool {
    reqwest::Url::parse(issuer).is_ok_and(|u| {
        crate::oidc::secure(u.scheme(), u.host_str().unwrap_or_default())
            && u.query().is_none()
            && u.fragment().is_none()
    })
}

fn redirect_ok(uri: &str) -> bool {
    reqwest::Url::parse(uri).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https") && u.host_str().is_some() && u.fragment().is_none()
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    #[default]
    Required,
    /// Clients on loopback, private or link-local addresses skip sign-in.
    Local,
    Disabled,
}
