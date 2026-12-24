//! Health monitoring.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Health monitoring choices; everything else is fixed by `infinidysk-lab:docs/health-policy.md`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools, reason = "independent user toggles")]
pub struct Health {
    /// Run routine checks. Rechecks, playback reports and repairs run regardless.
    pub enabled: bool,
    /// Share of segments each health check probes, 5 to 100; at least 5 segments.
    pub check_percent: u8,
    /// Share of segments an import probes, 5 to 100; at least 5 segments.
    pub import_check_percent: u8,
    /// Ask the Arr that imported a broken file for a replacement.
    pub auto_repair: bool,
    /// Keep serving files with a few small gaps instead of replacing them.
    pub degraded_tolerance: bool,
    /// What happens to a broken file not imported by an Arr.
    pub unowned_action: UnownedAction,
    /// Rebuild missing articles from the release's PAR2 data. Applies after a restart.
    pub par2_repair: bool,
    /// Analyze each good media file once with ffprobe, when it is installed.
    pub media_probe: bool,
}

impl Default for Health {
    fn default() -> Self {
        Self {
            enabled: true,
            check_percent: infinidysk_core::media::SAMPLE_PERCENT,
            import_check_percent: infinidysk_core::media::SAMPLE_PERCENT,
            auto_repair: true,
            degraded_tolerance: true,
            unowned_action: UnownedAction::Delete,
            par2_repair: false,
            media_probe: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnownedAction {
    #[default]
    Delete,
    ActionNeeded,
}
