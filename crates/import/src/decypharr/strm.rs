//! Source credentials live only for the duration of import or rollback.
use std::fmt::Write as _;
use std::path::Path;

use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha256;

use super::{Config, Error, survey};

pub fn rollback_config(dir: &Path) -> Result<Config, Error> {
    let root = dir.canonicalize().map_err(|source| Error::Io {
        path: dir.to_owned(),
        source,
    })?;
    survey::read_config(&root, &root.join("config.json"))
}

impl Config {
    #[must_use]
    pub fn can_sign_streams(&self) -> bool {
        !self.strm.secret.is_empty() && self.stream_prefix().is_some()
    }

    /// Decypharr signs the original entry ID and stable file ID, never the display name.
    #[must_use]
    pub fn stream_signature(&self, identity: &str) -> Option<String> {
        let (job, file) = identity.split_once('/')?;
        if self.strm.secret.is_empty()
            || [job, file].iter().any(|id| {
                id.is_empty()
                    || id.len() > 128
                    || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return None;
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(self.strm.secret.as_bytes()).ok()?;
        mac.update(identity.as_bytes());
        let mut sig = String::with_capacity(64);
        for byte in mac.finalize().into_bytes() {
            let _ = write!(sig, "{byte:02x}");
        }
        Some(sig)
    }

    /// Decypharr appends `url_base` to `app_url` unless it is already present.
    #[must_use]
    pub fn stream_prefix(&self) -> Option<String> {
        let route = self.stream_route()?;
        if self.app_url.is_empty() {
            return Some(route);
        }
        let url = url::Url::parse(&self.app_url).ok()?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.has_host()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        let mut path = url.path().trim_end_matches('/').to_owned();
        if !path.ends_with(&route) {
            path.push_str(&route);
        }
        Some(path)
    }

    /// Backend prefix when a proxy strips the external path.
    #[must_use]
    pub fn stream_route(&self) -> Option<String> {
        let base = self.url_base.trim_matches('/');
        if base.is_empty() {
            return Some(String::new());
        }
        // Match the raw URI path. Accept literal RFC 3986 pchar bytes only.
        if base.split('/').any(|part| {
            matches!(part, "" | "." | "..")
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&b))
        }) {
            return None;
        }
        Some(format!("/{base}"))
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn stream_prefix_accepts_literal_path_characters_only() {
        let mut config = Config {
            url_base: "/dp+usenet/!$&'()*,;=:@-._~/".into(),
            ..Config::default()
        };
        assert_eq!(
            config.stream_prefix().as_deref(),
            Some("/dp+usenet/!$&'()*,;=:@-._~")
        );
        for app in [
            "https://old.example/media/",
            "https://old.example/media/dp+usenet",
        ] {
            config.app_url = app.into();
            config.url_base = "/dp+usenet/".into();
            assert_eq!(config.stream_prefix().as_deref(), Some("/media/dp+usenet"));
        }
        for base in [
            "dp//x", "dp/.", "../dp", "dp%2Fx", "dp+x?", "dp#x", "dp x", "dp\\x",
        ] {
            config.url_base = base.into();
            assert_eq!(config.stream_prefix(), None, "{base}");
        }
    }
}
