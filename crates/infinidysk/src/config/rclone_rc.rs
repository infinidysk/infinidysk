//! The RC server of an external rclone mount.

use super::{Error, Secret, invalid};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// The RC server of an external rclone mount of the `WebDAV` root, told to forget cached
/// directory listings when they change. Applies after a restart.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct RcloneRc {
    pub enabled: bool,
    /// Base URL of the RC server: `https://`, or `http://` on loopback.
    pub url: String,
    /// The mounted VFS as rclone names it (e.g. `library:`); empty when it serves one.
    pub fs: String,
    pub user: String,
    pub password: Secret,
}

impl RcloneRc {
    /// The `vfs/forget` endpoint below [`Self::url`].
    pub(crate) fn forget_url(&self) -> Result<reqwest::Url, Error> {
        let bad = || {
            invalid(
                "rclone_rc.url",
                "Enter the RC base URL: HTTPS, or HTTP on loopback, without credentials, \
                 query, or fragment"
                    .to_owned(),
            )
        };
        let mut url = reqwest::Url::parse(&self.url).map_err(|_| bad())?;
        let host = url.host_str().ok_or_else(bad)?;
        if !crate::oidc::secure(url.scheme(), host)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(bad());
        }
        url.path_segments_mut()
            .map_err(|()| bad())?
            .pop_if_empty()
            .push("vfs")
            .push("forget");
        Ok(url)
    }

    /// Trims the fields and checks a URL that is set, whether or not RC is on.
    pub(super) fn check_values(&mut self) -> Result<(), Error> {
        for field in [&mut self.url, &mut self.fs, &mut self.user] {
            *field = field.trim().to_owned();
        }
        if !self.url.is_empty() {
            self.forget_url()?;
        }
        Ok(())
    }

    /// The fields RC needs while it is on. Runs after [`Self::check_values`].
    pub(super) fn validate(&self) -> Result<(), Error> {
        if !self.enabled {
            return Ok(());
        }
        if self.url.is_empty() {
            self.forget_url()?;
        }
        if self.user.contains(':') {
            return Err(invalid(
                "rclone_rc.user",
                "RC username must not contain a colon".to_owned(),
            ));
        }
        if self.user.is_empty() != self.password.0.is_empty() {
            let path = if self.user.is_empty() {
                "rclone_rc.user"
            } else {
                "rclone_rc.password"
            };
            return Err(invalid(
                path,
                "Enter both an RC username and password, or neither".to_owned(),
            ));
        }
        Ok(())
    }

    /// Scheme, host and port of a parseable RC URL.
    pub(super) fn origin(url: &str) -> Option<reqwest::Url> {
        let mut url = reqwest::Url::parse(url.trim()).ok()?;
        url.set_path("");
        url.set_query(None);
        url.set_fragment(None);
        Some(url)
    }
}
