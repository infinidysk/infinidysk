//! Usenet providers and their quotas.

use super::{
    Error, MAX_CONNECTIONS, PIPELINE_DEPTH, PORT, QUOTA_GB, RESET_DAY, Secret, check, invalid,
};
use infinidysk_nntp::catalog;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Provider {
    /// Stable across edits, so masked secrets can be matched back.
    pub id: Uuid,
    pub name: String,
    /// Catalog profile id. When set, `port` and `backbone` come from the profile server
    /// named by `hostname` (its first server when empty).
    pub profile: Option<String>,
    pub hostname: String,
    pub port: u16,
    pub tls: bool,
    pub username: String,
    pub password: Secret,
    pub max_connections: u16,
    /// BODY requests in flight per connection, `1..=16`; only a settings save changes it.
    pub pipeline_depth: u8,
    /// Same number = one pool; higher numbers are asked only after lower ones miss.
    pub priority: u32,
    /// Catalog backbone id; a custom provider without one is its own group.
    pub backbone: Option<String>,
    /// Download cap; once used up, requests go to other providers until it resets.
    pub quota: Option<Quota>,
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Quota {
    /// Decimal gigabytes (10^9 bytes), as providers sell them.
    pub gb: u32,
    pub period: QuotaPeriod,
    /// Monthly: the day of the month usage resets, `1..=31`, at 00:00 UTC; shorter
    /// months reset on their last day.
    #[serde(default = "first_day")]
    pub reset_day: u8,
}

pub(super) const fn first_day() -> u8 {
    1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum QuotaPeriod {
    Monthly,
    /// A prepaid block: resets only by hand.
    Block,
}

impl Default for Provider {
    fn default() -> Self {
        Self {
            id: Uuid::now_v7(),
            name: String::new(),
            profile: None,
            hostname: String::new(),
            port: 563,
            tls: true,
            username: String::new(),
            password: Secret::default(),
            max_connections: 10,
            pipeline_depth: 4,
            priority: 0,
            backbone: None,
            quota: None,
            enabled: true,
        }
    }
}

impl Provider {
    /// Names the provider at `index` in messages by its list position. The name and
    /// hostname are user input that can carry credentials, so messages leave them out.
    pub(crate) fn label(index: usize) -> String {
        format!("provider {}", index + 1)
    }

    /// Checks the provider and fills `port`, `backbone` and `name` from its profile.
    /// `label` names it in errors; see [`Provider::label`].
    pub(crate) fn resolve(&mut self, label: &str) -> Result<(), Error> {
        const P: &str = "providers";
        check(
            P,
            &format!("{label}: max connections"),
            self.max_connections,
            &MAX_CONNECTIONS,
        )?;
        check(
            P,
            &format!("{label}: pipeline depth"),
            self.pipeline_depth,
            &PIPELINE_DEPTH,
        )?;
        if let Some(quota) = &self.quota {
            check(P, &format!("{label}: quota GB"), quota.gb, &QUOTA_GB)?;
            check(
                P,
                &format!("{label}: quota reset day"),
                quota.reset_day,
                &RESET_DAY,
            )?;
        }
        if let Some(id) = &self.profile {
            let profile = catalog::profile(id)
                .ok_or_else(|| invalid(P, format!("{label}: unknown catalog profile")))?;
            // Saved Supernews profiles can still name regional hosts outside its TLS certificate.
            let legacy_supernews = id == "supernews"
                && (self.hostname.eq_ignore_ascii_case("news.us.supernews.com")
                    || self.hostname.eq_ignore_ascii_case("news.eu.supernews.com"));
            let server = if self.hostname.is_empty() || legacy_supernews {
                profile.servers.first()
            } else {
                profile
                    .servers
                    .iter()
                    .find(|s| s.hostname.eq_ignore_ascii_case(&self.hostname))
            }
            .ok_or_else(|| {
                invalid(
                    P,
                    format!("{label}: hostname is not a {} server", profile.name),
                )
            })?;
            server.hostname.clone_into(&mut self.hostname);
            self.port = server.port;
            self.backbone = Some(server.backbone.to_owned());
            if self.name.is_empty() {
                profile.name.clone_into(&mut self.name);
            }
        } else {
            if self.hostname.is_empty()
                || self
                    .hostname
                    .contains(|c: char| c.is_whitespace() || c == '/' || c == '@')
            {
                return Err(invalid(P, format!("{label}: invalid hostname")));
            }
            check(P, &format!("{label}: port"), self.port, &PORT)?;
            if let Some(b) = &self.backbone
                && catalog::backbone(b).is_none()
            {
                return Err(invalid(
                    P,
                    format!("{label}: unknown backbone; pick one from the catalog or none"),
                ));
            }
            if self.name.is_empty() {
                self.name.clone_from(&self.hostname);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supernews_resolves_default_and_saved_regional_hosts_to_the_tls_name() {
        for hostname in ["", "news.us.supernews.com", "news.eu.supernews.com"] {
            let mut provider = Provider {
                profile: Some("supernews".into()),
                hostname: hostname.into(),
                ..Provider::default()
            };
            provider.resolve("provider 1").unwrap();
            assert_eq!(provider.hostname, "news.supernews.com");
        }
    }
}
