//! Streaming and cache tuning.

use super::{
    DEFAULT_CACHE_DIR, DISK_CACHE_GB, DISK_CACHE_MAX_AGE_HOURS, Error, FUSE_MAX_BACKGROUND,
    FUSE_MAX_READAHEAD_KB, MEMORY_CACHE_MB, READ_AHEAD_MB, READ_AHEAD_MEMORY_MB, check, invalid,
    reset_override,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Streaming and cache tuning: a preset, plus overrides (`None` takes the preset's value).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Performance {
    pub preset: Preset,
    /// Bytes each open file fetches ahead of the reader.
    pub read_ahead_mb: Option<u32>,
    pub memory_cache_enabled: Option<bool>,
    pub memory_cache_mb: Option<u32>,
    pub disk_cache_enabled: Option<bool>,
    pub disk_cache_dir: Option<String>,
    pub disk_cache_gb: Option<u32>,
    pub disk_cache_max_age_hours: Option<u32>,
    /// Decoded bytes all open files together may hold in flight.
    pub read_ahead_memory_mb: Option<u32>,
    pub fuse_max_readahead_kb: Option<u32>,
    pub fuse_max_background: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    #[default]
    Balanced,
    MaxPlayback,
    LowResources,
}

/// Concrete performance values: a preset with its overrides applied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct Tuning {
    pub read_ahead_mb: u32,
    pub memory_cache_enabled: bool,
    pub memory_cache_mb: u32,
    pub disk_cache_enabled: bool,
    pub disk_cache_dir: String,
    pub disk_cache_gb: u32,
    pub disk_cache_max_age_hours: u32,
    pub read_ahead_memory_mb: u32,
    pub fuse_max_readahead_kb: u32,
    pub fuse_max_background: u16,
}

impl Preset {
    pub const ALL: [Self; 3] = [Self::Balanced, Self::MaxPlayback, Self::LowResources];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::MaxPlayback => "max_playback",
            Self::LowResources => "low_resources",
        }
    }

    /// Maximum estimated decoded metadata bytes held in the VFS metadata cache.
    #[must_use]
    pub const fn meta_cache_bytes(self) -> u64 {
        match self {
            Self::LowResources => 16_000_000,
            Self::Balanced => 64_000_000,
            Self::MaxPlayback => 128_000_000,
        }
    }

    #[must_use]
    pub fn tuning(self) -> Tuning {
        // Read-ahead memory = read-ahead x streams at full depth (10, ~13, 5).
        // Balanced: 256 FUSE requests keep kernel read-ahead on for 16 streams at full speed (#2403).
        let (read_ahead_mb, memory_cache_mb, read_ahead_memory_mb, fuse_kb, fuse_background) =
            match self {
                Self::Balanced => (60, 600, 600, 5000, 256),
                Self::MaxPlayback => (150, 1250, 2000, 10_000, 128),
                Self::LowResources => (20, 150, 100, 1250, 32),
            };
        Tuning {
            read_ahead_mb,
            memory_cache_enabled: true,
            memory_cache_mb,
            disk_cache_enabled: false,
            disk_cache_dir: DEFAULT_CACHE_DIR.to_owned(),
            disk_cache_gb: 25,
            disk_cache_max_age_hours: 168,
            read_ahead_memory_mb,
            fuse_max_readahead_kb: fuse_kb,
            fuse_max_background: fuse_background,
        }
    }
}

impl Performance {
    #[must_use]
    pub fn effective(&self) -> Tuning {
        let base = self.preset.tuning();
        Tuning {
            read_ahead_mb: self.read_ahead_mb.unwrap_or(base.read_ahead_mb),
            memory_cache_enabled: self
                .memory_cache_enabled
                .unwrap_or(base.memory_cache_enabled),
            memory_cache_mb: self.memory_cache_mb.unwrap_or(base.memory_cache_mb),
            disk_cache_enabled: self.disk_cache_enabled.unwrap_or(base.disk_cache_enabled),
            disk_cache_dir: self.disk_cache_dir.clone().unwrap_or(base.disk_cache_dir),
            disk_cache_gb: self.disk_cache_gb.unwrap_or(base.disk_cache_gb),
            disk_cache_max_age_hours: self
                .disk_cache_max_age_hours
                .unwrap_or(base.disk_cache_max_age_hours),
            read_ahead_memory_mb: self
                .read_ahead_memory_mb
                .unwrap_or(base.read_ahead_memory_mb),
            fuse_max_readahead_kb: self
                .fuse_max_readahead_kb
                .unwrap_or(base.fuse_max_readahead_kb),
            fuse_max_background: self.fuse_max_background.unwrap_or(base.fuse_max_background),
        }
    }

    pub(super) fn reset_invalid(&mut self) {
        let p = self.preset.tuning();
        reset_override(
            "performance.read_ahead_mb",
            &mut self.read_ahead_mb,
            &READ_AHEAD_MB,
            p.read_ahead_mb,
        );
        reset_override(
            "performance.memory_cache_mb",
            &mut self.memory_cache_mb,
            &MEMORY_CACHE_MB,
            p.memory_cache_mb,
        );
        reset_override(
            "performance.disk_cache_gb",
            &mut self.disk_cache_gb,
            &DISK_CACHE_GB,
            p.disk_cache_gb,
        );
        reset_override(
            "performance.disk_cache_max_age_hours",
            &mut self.disk_cache_max_age_hours,
            &DISK_CACHE_MAX_AGE_HOURS,
            p.disk_cache_max_age_hours,
        );
        reset_override(
            "performance.read_ahead_memory_mb",
            &mut self.read_ahead_memory_mb,
            &READ_AHEAD_MEMORY_MB,
            p.read_ahead_memory_mb,
        );
        reset_override(
            "performance.fuse_max_readahead_kb",
            &mut self.fuse_max_readahead_kb,
            &FUSE_MAX_READAHEAD_KB,
            p.fuse_max_readahead_kb,
        );
        reset_override(
            "performance.fuse_max_background",
            &mut self.fuse_max_background,
            &FUSE_MAX_BACKGROUND,
            p.fuse_max_background,
        );
    }

    /// The ranges of the effective tuning. A preset's own values are always in range, so
    /// this fails only on a value that is set, whichever preset is saved.
    pub(super) fn check_ranges(&self) -> Result<(), Error> {
        let t = self.effective();
        check(
            "performance.read_ahead_mb",
            "Read-ahead",
            t.read_ahead_mb,
            &READ_AHEAD_MB,
        )?;
        check(
            "performance.memory_cache_mb",
            "Memory cache size",
            t.memory_cache_mb,
            &MEMORY_CACHE_MB,
        )?;
        check(
            "performance.disk_cache_gb",
            "Disk cache size",
            t.disk_cache_gb,
            &DISK_CACHE_GB,
        )?;
        check(
            "performance.disk_cache_max_age_hours",
            "Disk cache max age",
            t.disk_cache_max_age_hours,
            &DISK_CACHE_MAX_AGE_HOURS,
        )?;
        check(
            "performance.read_ahead_memory_mb",
            "Read-ahead memory",
            t.read_ahead_memory_mb,
            &READ_AHEAD_MEMORY_MB,
        )?;
        check(
            "performance.fuse_max_readahead_kb",
            "FUSE max readahead",
            t.fuse_max_readahead_kb,
            &FUSE_MAX_READAHEAD_KB,
        )?;
        check(
            "performance.fuse_max_background",
            "FUSE max background",
            t.fuse_max_background,
            &FUSE_MAX_BACKGROUND,
        )
    }

    /// The disk cache folder, checked against the mount. [`Self::check_ranges`] runs in
    /// [`Settings::check_values`].
    pub(super) fn validate(&self, mount_dir: &str, default_cache_dir: &str) -> Result<(), Error> {
        let cache_dir = self.disk_cache_dir.as_deref().unwrap_or(default_cache_dir);
        let dir = std::path::Path::new(cache_dir);
        if !dir.is_absolute() {
            return Err(invalid(
                "performance.disk_cache_dir",
                "Disk cache dir must be an absolute path".to_owned(),
            ));
        }
        if dir.starts_with(mount_dir) {
            return Err(invalid(
                "performance.disk_cache_dir",
                "Disk cache dir must be outside the mount dir".to_owned(),
            ));
        }
        Ok(())
    }
}
