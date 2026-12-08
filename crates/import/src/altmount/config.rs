//! The keys of altmount's `config.yaml` the importer reads. altmount writes the file, so
//! unknown keys are ignored and missing ones take altmount's defaults.

use serde::Deserialize;

/// altmount's defaults for a Docker install, where its config folder is `/config`.
const DEFAULT_DATABASE: &str = "/config/altmount.db";
const DEFAULT_METADATA: &str = "/config/metadata";

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub database: Database,
    pub metadata: Metadata,
    pub import: Import,
    pub health: Health,
    pub mount_path: String,
    pub mount_type: String,
    pub sabnzbd: Sabnzbd,
    pub par2_repair: Par2Repair,
    pub providers: Vec<Provider>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Database {
    /// `sqlite` (also when empty) or `postgres`.
    #[serde(rename = "type")]
    pub kind: String,
    pub path: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Metadata {
    pub root_path: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Import {
    /// `NONE`, `SYMLINK` or `STRM`.
    pub import_strategy: String,
    pub import_dir: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Health {
    pub library_dir: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Sabnzbd {
    pub complete_dir: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Par2Repair {
    /// Empty means `patches` under the metadata root.
    pub patch_dir: String,
}

/// A provider; the importer reads no credentials yet.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Provider {
    pub host: String,
    pub port: u16,
}

impl Config {
    pub fn parse(yaml: &str) -> Result<Self, serde_saphyr::Error> {
        serde_saphyr::from_str(yaml)
    }

    /// Whether altmount keeps its database in PostgreSQL.
    pub fn postgres(&self) -> bool {
        self.database.kind.eq_ignore_ascii_case("postgres")
    }

    pub fn database_path(&self) -> &str {
        non_empty(&self.database.path).unwrap_or(DEFAULT_DATABASE)
    }

    pub fn metadata_root(&self) -> &str {
        non_empty(&self.metadata.root_path).unwrap_or(DEFAULT_METADATA)
    }

    /// Where repaired articles live, as altmount's path.
    pub fn patch_dir(&self) -> String {
        non_empty(&self.par2_repair.patch_dir).map_or_else(
            || format!("{}/patches", self.metadata_root().trim_end_matches('/')),
            str::to_owned,
        )
    }

    /// `NONE` when unset, as in altmount.
    pub fn strategy(&self) -> &str {
        non_empty(&self.import.import_strategy).unwrap_or("NONE")
    }
}

fn non_empty(s: &str) -> Option<&str> {
    let s = s.trim();
    (!s.is_empty()).then_some(s)
}
