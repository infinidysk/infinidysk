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
        if self.api_key.0.is_empty() {
            return Err(invalid(A, format!("{label}: API key is required")));
        }
        Ok(())
    }
}
