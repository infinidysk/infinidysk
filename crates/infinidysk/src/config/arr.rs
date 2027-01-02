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
    Scryer,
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
        if self.profile == ArrProfile::Scryer && infinidysk_arr::is_scryer_side(&self.url) {
            return Err(invalid(
                A,
                format!("{label}: use the address you open Scryer at, without /compat"),
            ));
        }
        if self.api_key.0.is_empty() {
            return Err(invalid(A, format!("{label}: API key is required")));
        }
        Ok(())
    }

    pub(crate) fn same_endpoint(&self, other: &Self) -> bool {
        let url = |a: &Self| reqwest::Url::parse(a.url.trim_end_matches('/')).ok();
        self.url == other.url || url(self).is_some_and(|u| Some(u) == url(other))
    }

    pub(crate) fn check_edit(&self, old: &Self) -> Result<(), Error> {
        let switched_side = old.profile == ArrProfile::HolyArrs
            && matches!(
                (
                    infinidysk_arr::holy_side(&self.url),
                    infinidysk_arr::holy_side(&old.url),
                ),
                (Ok(next), Ok(prev)) if next != prev
            );
        // Their file ids mean nothing to another Arr, so an owner recorded under one must not
        // carry over to the other.
        let switched_app = self.profile != old.profile
            && [self.profile, old.profile]
                .iter()
                .any(|p| matches!(p, ArrProfile::HolyArrs | ArrProfile::Scryer));
        if switched_app || switched_side {
            return Err(invalid(
                "arr_instances",
                "Add a new entry to switch to or from HolyArrs or Scryer, or to change a HolyArrs \
                 library"
                    .into(),
            ));
        }
        if self.api_key.0 == super::MASK
            && (!self.same_endpoint(old) || self.profile != old.profile)
        {
            return Err(invalid(
                "arr_instances",
                "Enter an API key for the new endpoint or profile".into(),
            ));
        }
        Ok(())
    }
}
