//! The import queue.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Client identity for NZB downloads and provider speed tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum NzbUserAgent {
    /// Some indexers only accept clients that identify as SABnzbd.
    #[default]
    Sabnzbd,
    Infinidysk,
}

/// Import queue choices; everything else is fixed by `infinidysk-lab:docs/import-policy.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Queue {
    /// Jobs importing at once, 1 to 10.
    pub concurrency: u8,
    /// Filename globs (`*`, `?`) dropped from imports on top of the built-in list.
    pub extra_blocklist: Vec<String>,
    /// Days to keep completed downloads in history, 1 to 3650. Null keeps them indefinitely.
    pub history_retention_days: Option<u32>,
    /// Days an NZB is kept after nothing uses it anymore; 0 deletes it at once.
    pub nzb_retention_days: u32,
    pub nzb_user_agent: NzbUserAgent,
    /// Read whole files during import to verify each article's decoded offset.
    pub verify_article_offsets: bool,
}

impl Queue {
    pub(crate) const HISTORY_DAYS: u32 = 30;
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            concurrency: 2,
            extra_blocklist: Vec::new(),
            history_retention_days: Some(Self::HISTORY_DAYS),
            nzb_retention_days: 30,
            nzb_user_agent: NzbUserAgent::default(),
            verify_article_offsets: false,
        }
    }
}
