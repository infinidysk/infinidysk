//! The S3-compatible bucket that keeps PAR2 repairs and recovery data
//! (`infinidysk-lab:plans/issue-2236.md` §§1–2).

use super::{Error, MASK, Secret, invalid};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// One private, writable S3-compatible destination. Everything is off by default, also
/// on installs that already repair with PAR2. The keys are write-only: the API returns
/// them masked, and a masked key is reused only for the destination it was saved for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Par2Bucket {
    /// Store verified repairs in the bucket. Needs the `par2-bucket` experiment.
    pub enabled: bool,
    /// Keep PAR2 recovery data that repair already read. Applies only while `enabled`.
    pub save_recovery: bool,
    /// HTTPS address of the service, without the bucket or a path, like
    /// `https://s3.eu-central-1.example.com`.
    pub endpoint: String,
    pub bucket: String,
    /// The bucket's region; services without regions accept `us-east-1` or `auto`.
    pub region: String,
    /// Folder for this installation's objects, ending in `/`. Give each writer its own.
    pub prefix: String,
    /// Put the bucket in the path (`https://host/bucket/key`) instead of the host name
    /// (`https://bucket.host/key`).
    pub path_style: bool,
    pub access_key_id: Secret,
    pub secret_access_key: Secret,
}

impl Default for Par2Bucket {
    fn default() -> Self {
        Self {
            enabled: false,
            save_recovery: false,
            endpoint: String::new(),
            bucket: String::new(),
            region: DEFAULT_REGION.to_owned(),
            prefix: DEFAULT_PREFIX.to_owned(),
            path_style: true,
            access_key_id: Secret::default(),
            secret_access_key: Secret::default(),
        }
    }
}

const DEFAULT_REGION: &str = "us-east-1";
const DEFAULT_PREFIX: &str = "infinidysk/";
const PREFIX_MAX: usize = 256;
const KEY_ID_MAX: usize = 128;
const SECRET_MAX: usize = 256;

pub(super) const ENDPOINT: [&str; 2] = ["par2_bucket", "endpoint"];
pub(super) const BUCKET: [&str; 2] = ["par2_bucket", "bucket"];
pub(super) const REGION: [&str; 2] = ["par2_bucket", "region"];
pub(super) const PATH_STYLE: [&str; 2] = ["par2_bucket", "path_style"];
pub(super) const KEY_ID: [&str; 2] = ["par2_bucket", "access_key_id"];
pub(super) const SECRET: [&str; 2] = ["par2_bucket", "secret_access_key"];
/// The settings that decide where the keys go.
pub(super) const DESTINATION: [[&str; 2]; 4] = [ENDPOINT, BUCKET, REGION, PATH_STYLE];

/// Where saved keys may be sent: the normalized endpoint, bucket, addressing and region.
/// The prefix is left out: it stays inside the same bucket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeyDestination {
    endpoint: String,
    bucket: String,
    path_style: bool,
    region: String,
}

/// Endpoint, bucket and prefix after [`Par2Bucket::check_values`]; with the region and
/// addressing, what a client needs besides the keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Destination {
    /// `https://host[:port]`, lowercase, without a default port or a trailing slash.
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    /// Empty or ending in `/`.
    pub prefix: String,
    pub path_style: bool,
}

impl Par2Bucket {
    /// Whether recovery data is saved: only while the bucket is on.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "recovery collection of #2236 lands later")
    )]
    pub(crate) const fn saves_recovery(&self) -> bool {
        self.enabled && self.save_recovery
    }

    /// The parts of the settings that say where the access key ID may go.
    pub(crate) fn key_destination(&self) -> KeyDestination {
        KeyDestination {
            endpoint: normalized_endpoint(&self.endpoint)
                .unwrap_or_else(|| self.endpoint.trim().to_ascii_lowercase()),
            bucket: self.bucket.trim().to_owned(),
            path_style: self.path_style,
            region: self.region.trim().to_owned(),
        }
    }

    /// The settings of a check or a client, once [`Self::check_values`] passed.
    pub(crate) fn destination(&self) -> Destination {
        let KeyDestination {
            endpoint,
            bucket,
            path_style,
            region,
        } = self.key_destination();
        Destination {
            endpoint,
            bucket,
            region,
            prefix: self.prefix.clone(),
            path_style,
        }
    }

    /// Trims and checks each field on its own, on or off. A field may stay empty here.
    pub(crate) fn check_values(&mut self) -> Result<(), Error> {
        for field in [
            &mut self.endpoint,
            &mut self.bucket,
            &mut self.region,
            &mut self.access_key_id.0,
        ] {
            *field = field.trim().to_owned();
        }
        if !self.endpoint.is_empty() {
            self.endpoint = normalized_endpoint(&self.endpoint).ok_or_else(|| {
                invalid(
                    "par2_bucket.endpoint",
                    "Enter the service's https:// address without the bucket, a path, a login, \
                     a query or a fragment"
                        .to_owned(),
                )
            })?;
        }
        if !self.bucket.is_empty() && !bucket_ok(&self.bucket, self.path_style) {
            return Err(invalid(
                "par2_bucket.bucket",
                if self.path_style {
                    "A bucket name has 3 to 63 letters, digits, dots, hyphens or underscores, \
                     and starts and ends with a letter or digit"
                } else {
                    "With virtual-hosted addressing a bucket name has 3 to 63 lowercase \
                     letters, digits, dots or hyphens, and starts and ends with a letter or \
                     digit. Turn on path-style addressing for other names"
                }
                .to_owned(),
            ));
        }
        if !self.region.is_empty()
            && (self.region.len() > 64
                || !self
                    .region
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        {
            return Err(invalid(
                "par2_bucket.region",
                "A region has up to 64 letters, digits, hyphens or underscores".to_owned(),
            ));
        }
        self.prefix = normalized_prefix(&self.prefix).ok_or_else(|| {
            invalid(
                "par2_bucket.prefix",
                format!(
                    "A prefix is up to {PREFIX_MAX} bytes of folder names made of letters, \
                     digits, dots, hyphens and underscores, separated by /; not . or .."
                ),
            )
        })?;
        let key_id = &self.access_key_id.0;
        if key_id != MASK
            && (key_id.len() > KEY_ID_MAX || !key_id.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err(invalid(
                "par2_bucket.access_key_id",
                format!("An access key ID has up to {KEY_ID_MAX} visible ASCII characters"),
            ));
        }
        let secret = &self.secret_access_key.0;
        if secret != MASK && (secret.len() > SECRET_MAX || secret.chars().any(char::is_control)) {
            return Err(invalid(
                "par2_bucket.secret_access_key",
                format!(
                    "A secret access key has up to {SECRET_MAX} bytes and no control characters"
                ),
            ));
        }
        Ok(())
    }

    /// What a connection needs: every field set and the addressing usable with the
    /// endpoint. Runs after [`Self::check_values`]; for saved settings only while on.
    pub(crate) fn check_connection(&self) -> Result<(), Error> {
        let missing = [
            (
                "par2_bucket.endpoint",
                self.endpoint.is_empty(),
                "Enter the service's https:// address",
            ),
            (
                "par2_bucket.bucket",
                self.bucket.is_empty(),
                "Enter the bucket name",
            ),
            (
                "par2_bucket.region",
                self.region.is_empty(),
                "Enter the bucket's region; us-east-1 when the service has none",
            ),
            (
                "par2_bucket.prefix",
                self.prefix.is_empty(),
                "Enter a prefix: each installation needs its own folder in the bucket",
            ),
            (
                "par2_bucket.access_key_id",
                self.access_key_id.0.is_empty(),
                "Enter the access key ID",
            ),
            (
                "par2_bucket.secret_access_key",
                self.secret_access_key.0.is_empty(),
                "Enter the secret access key",
            ),
        ];
        if let Some((path, _, message)) = missing.into_iter().find(|(_, empty, _)| *empty) {
            return Err(invalid(path, message.to_owned()));
        }
        let named = reqwest::Url::parse(&self.endpoint).is_ok_and(|url| url.domain().is_some());
        if !self.path_style && !named {
            return Err(invalid(
                "par2_bucket.path_style",
                "An endpoint given as an IP address needs path-style addressing".to_owned(),
            ));
        }
        Ok(())
    }

    /// What the saved settings need while the bucket is on. Runs after
    /// [`Self::check_values`], on the settings in effect.
    pub(super) fn validate(&self) -> Result<(), Error> {
        if self.enabled {
            self.check_connection()?;
        }
        Ok(())
    }

    /// Before masked keys are restored: a kept key goes only where it was saved for.
    /// `env_key_id` and `env_secret` say whether a variable supplies that key; it is
    /// then kept whatever the request sends.
    pub(super) fn check_kept_keys(
        &self,
        current: &Self,
        env_key_id: bool,
        env_secret: bool,
    ) -> Result<(), Error> {
        let moved = self.key_destination() != current.key_destination();
        let key_id_kept = self.access_key_id.0 == MASK || env_key_id;
        if key_id_kept && !current.access_key_id.0.is_empty() && moved {
            return Err(kept_key_error("par2_bucket.access_key_id", env_key_id));
        }
        let key_id_changed = !key_id_kept && self.access_key_id != current.access_key_id;
        if (self.secret_access_key.0 == MASK || env_secret)
            && !current.secret_access_key.0.is_empty()
            && (moved || key_id_changed)
        {
            return Err(kept_key_error("par2_bucket.secret_access_key", env_secret));
        }
        Ok(())
    }

    /// A draft for a connection check with its masked keys taken from `saved`, under the
    /// same rule as a save.
    pub(crate) fn restore_keys(&mut self, saved: &Self) -> Result<(), Error> {
        self.check_kept_keys(saved, false, false)?;
        self.access_key_id.restore(&saved.access_key_id);
        self.secret_access_key.restore(&saved.secret_access_key);
        Ok(())
    }

    pub(super) fn mask(&mut self) {
        self.access_key_id = self.access_key_id.masked();
        self.secret_access_key = self.secret_access_key.masked();
    }

    pub(super) fn restore(&mut self, current: &Self) {
        self.access_key_id.restore(&current.access_key_id);
        self.secret_access_key.restore(&current.secret_access_key);
    }

    /// The section as a JSON tree holds it; absent fields are defaults.
    pub(super) fn from_tree(tree: &serde_json::Value) -> Self {
        tree.get("par2_bucket")
            .cloned()
            .and_then(|section| serde_json::from_value(section).ok())
            .unwrap_or_default()
    }
}

fn kept_key_error(path: &'static str, env: bool) -> Error {
    let message = if env {
        "This key comes from an environment variable, so it only goes to the current bucket \
         destination. Set the endpoint, bucket, region and addressing variables to point it \
         somewhere new"
    } else {
        "The bucket destination or access key ID changed: enter the access key ID and secret \
         again, or clear them"
    };
    invalid(path, message.to_owned())
}

/// `https://host[:port]` for an HTTPS address with nothing after the host but one `/`.
fn normalized_endpoint(raw: &str) -> Option<String> {
    let raw = raw.trim();
    // `url` would drop dot segments and percent-decode; neither belongs in an endpoint.
    let rest = raw
        .get(..8)
        .filter(|s| s.eq_ignore_ascii_case("https://"))
        .map(|_| &raw[8..])?;
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority.contains(|c: char| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '@' | '%')
        })
    {
        return None;
    }
    let url = reqwest::Url::parse(raw).ok()?;
    (url.scheme() == "https" && url.host().is_some() && url.path() == "/")
        .then(|| url.origin().ascii_serialization())
}

/// S3 naming rules; path-style also allows the uppercase letters and underscores that
/// older buckets and S3-compatible services use.
fn bucket_ok(name: &str, path_style: bool) -> bool {
    let bytes = name.as_bytes();
    let allowed = |b: u8| {
        b.is_ascii_lowercase()
            || b.is_ascii_digit()
            || b == b'.'
            || b == b'-'
            || (path_style && (b.is_ascii_uppercase() || b == b'_'))
    };
    (3..=63).contains(&bytes.len())
        && bytes.iter().all(|&b| allowed(b))
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && !name.contains("..")
        && name.parse::<std::net::Ipv4Addr>().is_err()
}

/// Folder names joined by `/`, ending in `/`; empty stays empty. `None` when a name is
/// empty, `.` or `..`, or holds a character S3 or a URL could read two ways.
fn normalized_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        return Some(String::new());
    }
    let body = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let ok = body.split('/').all(|name| {
        !name.is_empty()
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    });
    let prefix = format!("{body}/");
    (ok && prefix.len() <= PREFIX_MAX).then_some(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on() -> Par2Bucket {
        Par2Bucket {
            enabled: true,
            endpoint: "https://s3.example.invalid".into(),
            bucket: "repairs".into(),
            access_key_id: Secret("key-id".into()),
            secret_access_key: Secret("key-secret".into()),
            ..Par2Bucket::default()
        }
    }

    #[test]
    fn endpoints_normalize_and_reject_paths_logins_and_plain_http() {
        for (raw, want) in [
            ("https://S3.Example.invalid/", "https://s3.example.invalid"),
            (
                " https://s3.example.invalid:443 ",
                "https://s3.example.invalid",
            ),
            ("https://10.0.0.5:9000", "https://10.0.0.5:9000"),
            ("https://[::1]:9000/", "https://[::1]:9000"),
        ] {
            assert_eq!(normalized_endpoint(raw).as_deref(), Some(want), "{raw}");
        }
        for raw in [
            "http://s3.example.invalid",
            "https://s3.example.invalid/bucket",
            "https://s3.example.invalid/./",
            "https://user:pass@s3.example.invalid",
            "https://s3.example.invalid?x=1",
            "https://s3.example.invalid#f",
            "https://s3.example.invalid//",
            "https://s3%2eexample.invalid",
            "s3.example.invalid",
            "https://",
        ] {
            assert_eq!(normalized_endpoint(raw), None, "{raw}");
        }
    }

    #[test]
    fn buckets_and_prefixes_are_checked_separately() {
        assert!(bucket_ok("my.repairs-1", false));
        assert!(bucket_ok("Legacy_Bucket", true));
        for name in [
            "ab",
            "Legacy_Bucket",
            "-start",
            "end-",
            "a..b",
            "192.168.1.1",
            "a/b",
        ] {
            assert!(!bucket_ok(name, false), "{name}");
        }
        assert_eq!(
            normalized_prefix(" /infinidysk ").as_deref(),
            Some("infinidysk/")
        );
        assert_eq!(normalized_prefix("a/b_c/").as_deref(), Some("a/b_c/"));
        assert_eq!(normalized_prefix("").as_deref(), Some(""));
        for raw in ["a//b", "a/../b", "./a", "a b", "a/%2e", "a\\b", "ä"] {
            assert_eq!(normalized_prefix(raw), None, "{raw}");
        }
    }

    type Change = fn(&mut Par2Bucket);

    #[test]
    fn an_enabled_bucket_needs_every_field_and_an_ip_endpoint_needs_path_style() {
        let mut ok = on();
        ok.check_values().unwrap();
        ok.validate().unwrap();
        let cases: [(Change, &str); 4] = [
            (
                |b| b.secret_access_key = Secret::default(),
                "par2_bucket.secret_access_key",
            ),
            (|b| b.prefix = "/".into(), "par2_bucket.prefix"),
            (|b| b.region = String::new(), "par2_bucket.region"),
            (
                |b| {
                    b.endpoint = "https://10.0.0.5:9000".into();
                    b.path_style = false;
                },
                "par2_bucket.path_style",
            ),
        ];
        for (change, path) in cases {
            let mut bucket = on();
            change(&mut bucket);
            bucket.check_values().unwrap();
            assert_eq!(bucket.validate().unwrap_err().path(), Some(path));
            // Off, the same settings save.
            bucket.enabled = false;
            bucket.validate().unwrap();
        }
        assert!(
            !Par2Bucket {
                save_recovery: true,
                ..Par2Bucket::default()
            }
            .saves_recovery()
        );
    }

    #[test]
    fn a_masked_key_is_reused_only_for_the_same_destination_and_key_id() {
        let saved = on();
        let masked = || {
            let mut draft = saved.clone();
            draft.mask();
            draft
        };
        let mut same = masked();
        same.endpoint = "HTTPS://S3.EXAMPLE.INVALID/".into();
        same.prefix = "other/".into();
        same.restore_keys(&saved).unwrap();
        assert_eq!(same.secret_access_key, saved.secret_access_key);

        let moves: [fn(&mut Par2Bucket); 4] = [
            |b| b.endpoint = "https://s3.other.invalid".into(),
            |b| b.bucket = "elsewhere".into(),
            |b| b.region = "eu-central-1".into(),
            |b| b.path_style = false,
        ];
        for change in moves {
            let mut draft = masked();
            change(&mut draft);
            let error = draft.restore_keys(&saved).unwrap_err();
            assert_eq!(error.path(), Some("par2_bucket.access_key_id"));
            assert_ne!(draft.secret_access_key, saved.secret_access_key);
        }
        // A new key ID with the old secret would pair the secret with another account.
        let mut rotated = masked();
        rotated.access_key_id = Secret("other-id".into());
        let error = rotated.restore_keys(&saved).unwrap_err();
        assert_eq!(error.path(), Some("par2_bucket.secret_access_key"));
        // Both entered: fine anywhere.
        let mut fresh = masked();
        fresh.endpoint = "https://s3.other.invalid".into();
        fresh.access_key_id = Secret("other-id".into());
        fresh.secret_access_key = Secret("other-secret".into());
        fresh.restore_keys(&saved).unwrap();
        assert_eq!(fresh.secret_access_key.0, "other-secret");
    }
}
