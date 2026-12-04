//! The SABnzbd-compatible API.

use super::Secret;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Sab {
    pub api_key: Secret,
    /// Optional, distinct key for clients that opt their URL submissions into unread cleanup.
    pub unread_api_key: Secret,
    pub categories: Vec<String>,
    /// Category for NZBs submitted without one, or with `*`.
    pub manual_category: String,
}

impl Default for Sab {
    fn default() -> Self {
        Self {
            api_key: Secret::default(),
            unread_api_key: Secret::default(),
            categories: ["audio", "software", "tv", "movies"]
                .map(str::to_owned)
                .into(),
            manual_category: "uncategorized".to_owned(),
        }
    }
}

impl Sab {
    /// Categories offered to download clients: the manual category first.
    pub fn categories(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.manual_category.as_str())
            .chain(self.categories.iter().map(String::as_str))
            .map(str::trim)
            .filter(|c| !c.is_empty())
    }
}
