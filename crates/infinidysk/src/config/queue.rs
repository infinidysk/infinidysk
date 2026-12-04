//! The import queue.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Import queue choices; everything else is fixed by `infinidysk-lab:docs/import-policy.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Queue {
    /// Jobs importing at once, 1 to 10.
    pub concurrency: u8,
    /// Filename globs (`*`, `?`) dropped from imports on top of the built-in list.
    pub extra_blocklist: Vec<String>,
    /// Days an NZB is kept after nothing uses it anymore; 0 deletes it at once.
    pub nzb_retention_days: u32,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            concurrency: 2,
            extra_blocklist: Vec::new(),
            nzb_retention_days: 30,
        }
    }
}
