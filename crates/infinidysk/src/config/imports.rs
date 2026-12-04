//! How finished jobs reach the Arr libraries.

use super::Secret;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// How finished jobs reach the Arrs (`infinidysk-lab:docs/strm-support-proposal.md` §4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct Imports {
    pub strategy: ImportStrategy,
    /// STRM mode: where each job's STRM files are written for the Arrs to import.
    pub strm_dir: String,
    /// Signs STRM playback URLs, one key per item.
    pub strm_key: Secret,
    /// Folders holding the Arrs' libraries, walked when pointers change form.
    pub library_dirs: Vec<LibraryDir>,
}

/// A folder of an Arr's library.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(from = "StoredLibraryDir")]
pub struct LibraryDir {
    /// As seen from here.
    pub path: String,
    /// As the Arrs see it; empty when that is `path`.
    pub arr_path: String,
}

/// Builds before `arr_path` stored a bare path string.
#[derive(Deserialize)]
#[serde(untagged)]
enum StoredLibraryDir {
    Path(String),
    Dir {
        #[serde(default)]
        path: String,
        #[serde(default)]
        arr_path: String,
    },
}

impl From<StoredLibraryDir> for LibraryDir {
    fn from(stored: StoredLibraryDir) -> Self {
        match stored {
            StoredLibraryDir::Path(path) => Self {
                path,
                arr_path: String::new(),
            },
            StoredLibraryDir::Dir { path, arr_path } => Self { path, arr_path },
        }
    }
}

impl LibraryDir {
    #[must_use]
    pub fn arr_path(&self) -> &str {
        if self.arr_path.is_empty() {
            &self.path
        } else {
            &self.arr_path
        }
    }
}

impl Default for Imports {
    fn default() -> Self {
        Self {
            strategy: ImportStrategy::default(),
            strm_dir: "/data/completed-downloads".to_owned(),
            strm_key: Secret::default(),
            library_dirs: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ImportStrategy {
    /// Symlinks into the mount, for Plex and anything else on the mount host.
    #[default]
    Symlinks,
    /// STRM files with playback URLs, for Emby, Jellyfin and Kodi without the mount.
    Strm,
}
