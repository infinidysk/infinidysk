//! Arr instances and how we work with them.

use super::{Error, Secret, invalid};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

/// How we work with the Arr instances; the rules are fixed by `infinidysk-lab:docs/import-policy.md` §10.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct ArrOptions {
    /// Clear downloads whose import is stuck for a known reason from the Arr queues.
    pub queue_management: bool,
}

impl Default for ArrOptions {
    fn default() -> Self {
        Self {
            queue_management: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ArrInstance {
    #[serde(default = "Uuid::now_v7")]
    pub id: Uuid,
    pub name: String,
    pub profile: ArrProfile,
    pub url: String,
    pub api_key: Secret,
    #[serde(default = "enabled")]
    pub enabled: bool,
}

const fn enabled() -> bool {
    true
}

/// Arr-specific behavior hangs off this, so new Arr types are additive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ArrProfile {
    Sonarr,
    Radarr,
    Lidarr,
    Chaptarr,
    Whisparr,
    Sportarr,
    HolyArrs,
}

impl ArrInstance {
    /// Names the Arr instance at `index` in messages by its list position; its name is
    /// user input that can carry credentials.
    pub(crate) fn label(index: usize) -> String {
        format!("Arr instance {}", index + 1)
    }

    /// `label` names the instance in errors; see [`ArrInstance::label`].
    pub(crate) fn validate(&self, label: &str) -> Result<(), Error> {
        const A: &str = "arr_instances";
        if self.name.trim().is_empty() {
            return Err(invalid(A, "Arr instance name must not be empty".to_owned()));
        }
        let rest = self
            .url
            .strip_prefix("https://")
            .or_else(|| self.url.strip_prefix("http://"));
        if rest.is_none_or(str::is_empty) {
            return Err(invalid(
                A,
                format!("{label}: URL must start with http:// or https://"),
            ));
        }
        if self.profile == ArrProfile::HolyArrs {
            infinidysk_arr::holy_side(&self.url).map_err(|_| {
                invalid(
                    A,
                    format!("{label}: use a HolyArrs URL ending in /sonarr or /radarr"),
                )
            })?;
        }
        if self.api_key.0.is_empty() {
            return Err(invalid(A, format!("{label}: API key is required")));
        }
        Ok(())
    }
}

impl ArrInstance {
    pub(crate) fn same_endpoint(&self, other: &Self) -> bool {
        let url = |a: &Self| reqwest::Url::parse(a.url.trim_end_matches('/')).ok();
        self.url == other.url || url(self).is_some_and(|u| Some(u) == url(other))
    }

    pub(crate) fn migration_from(&self, old: &Self) -> bool {
        self.profile == ArrProfile::HolyArrs
            && self.same_endpoint(old)
            && matches!(
                (old.profile, infinidysk_arr::holy_side(&self.url)),
                (ArrProfile::Sonarr, Ok(infinidysk_arr::Profile::Sonarr))
                    | (ArrProfile::Radarr, Ok(infinidysk_arr::Profile::Radarr))
            )
    }

    pub(crate) fn check_edit(&self, old: &Self) -> Result<(), Error> {
        if (self.profile == ArrProfile::HolyArrs
            && old.profile != self.profile
            && !self.migration_from(old))
            || old.profile == ArrProfile::HolyArrs
                && (self.profile != old.profile
                    || infinidysk_arr::holy_side(&self.url).ok()
                        != infinidysk_arr::holy_side(&old.url).ok())
        {
            return Err(invalid(
                "arr_instances",
                "Add a new entry to change a HolyArrs side or profile".into(),
            ));
        }
        if self.api_key.0 == super::MASK
            && (!self.same_endpoint(old)
                || (self.profile != old.profile && !self.migration_from(old)))
        {
            return Err(invalid(
                "arr_instances",
                "Enter an API key for the new endpoint or profile".into(),
            ));
        }
        Ok(())
    }
}
