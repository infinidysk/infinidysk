//! Import only the files selected by the survey. Retain indices and digests,
//! not an entire library's decoded article lists.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use infinidysk_core::{BlobId, FileMeta, ItemId, ItemKind, blob};
use infinidysk_db::{Db, HealthStatus, Item, now_ms};
use infinidysk_nntp::Client;
use sha2::{Digest as _, Sha256};
use tracing::info;

use super::{
    Config, ConversionError, Error, MAX_META_BYTES, Survey, codec, convert, read_regular_limited,
    survey,
};
use crate::writer::{Imported, ItemBatch, Progress, Stage};

pub(super) struct Candidate {
    pub file_id: String,
    pub filename: String,
    pub index: usize,
    pub folder: String,
    pub category: String,
    pub added: i64,
}

struct Job {
    digest: [u8; 32],
    files: Vec<Candidate>,
}

#[derive(Default)]
pub(super) struct Manifest {
    pub root: PathBuf,
    pub config: Config,
    identity: Sha256,
    jobs: BTreeMap<String, Job>,
    skipped: Vec<(String, String)>,
}

impl Manifest {
    pub fn record(&mut self, key: &str, value: &[u8]) {
        for part in [key.as_bytes(), value] {
            self.identity.update(part.len().to_le_bytes());
            self.identity.update(part);
        }
    }

    pub fn metadata(&mut self, job: &str, bytes: &[u8]) -> [u8; 32] {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        self.record(job, &digest);
        digest
    }

    pub fn select(&mut self, job: &str, digest: [u8; 32], file: Candidate) {
        self.jobs
            .entry(job.to_owned())
            .or_insert_with(|| Job {
                digest,
                files: Vec::new(),
            })
            .files
            .push(file);
    }

    pub fn skip(&mut self, folder: &str, file: &str, reason: &str) {
        self.skipped
            .push((format!("__all__/{folder}/{file}"), reason.to_owned()));
    }

    fn streams(&self) -> Result<Vec<(String, String, String)>, Error> {
        let config = &self.config;
        if !config.strm_active() {
            return Ok(Vec::new());
        }
        if !config.can_sign_streams() {
            return Err(Error::Streams);
        }
        let mut rows = Vec::new();
        let mut seen = HashSet::new();
        for (job, metadata) in &self.jobs {
            for file in &metadata.files {
                if file.file_id.is_empty() {
                    continue;
                }
                let identity = format!("{job}/{}", file.file_id);
                if !seen.insert(identity.clone()) {
                    return Err(Error::Streams);
                }
                let sig = config.stream_signature(&identity).ok_or(Error::Streams)?;
                let mut verifier = String::with_capacity(64);
                for byte in Sha256::digest(sig.as_bytes()) {
                    use std::fmt::Write as _;
                    let _ = write!(verifier, "{byte:02x}");
                }
                rows.push((
                    format!("__all__/{}/{}", file.folder, file.filename),
                    identity,
                    verifier,
                ));
            }
        }
        Ok(rows)
    }

    // Exclude the snapshot location and credentials so the same stopped copy
    // can be remounted and provider credentials corrected on retry.
    fn fingerprint(&self) -> String {
        let cfg = &self.config;
        let mut hash = self.identity.clone();
        let mut field = |s: &str| {
            hash.update(s.len().to_le_bytes());
            hash.update(s.as_bytes());
        };
        for s in [
            cfg.mount_dir(),
            cfg.folder_naming().as_str(),
            cfg.default_download_action(),
            &cfg.url_base,
            &cfg.mount.kind,
            &cfg.strm.path,
        ] {
            field(s);
        }
        field(&format!(
            "{}:{}:{}",
            cfg.debrids.len(),
            cfg.strm.enabled,
            cfg.categories.len()
        ));
        if cfg.strm_active() {
            field(&cfg.strm.secret);
            field(&cfg.app_url);
        }
        for cat in &cfg.categories {
            field(cat);
        }
        for p in cfg.model_providers() {
            field(&p.host);
            field(&p.storage_group);
            field(&format!(
                "{}:{}:{}:{}:{:?}",
                p.port, p.use_ssl, p.max_connections, p.priority, p.kind
            ));
        }
        for a in &cfg.arrs {
            field(&a.name);
            field(&a.host);
        }
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, hash.finalize())
    }
}

pub struct Install {
    pub survey: Survey,
    pub source_id: String,
    manifest: Manifest,
    streams: Vec<(String, String, String)>,
}

pub async fn prepare(dir: &Path, progress: impl Fn(Progress)) -> Result<Install, Error> {
    let root = dir.to_owned();
    survey::checking(progress, move |tx| {
        let mut manifest = Manifest::default();
        let survey = survey::survey_blocking(&root, &[], tx, Some(&mut manifest))?;
        let source_id = manifest.fingerprint();
        let streams = manifest.streams()?;
        Ok(Install {
            survey,
            source_id,
            manifest,
            streams,
        })
    })
    .await
}

impl Install {
    #[must_use]
    pub const fn config(&self) -> &Config {
        &self.manifest.config
    }

    /// Match the signed identities to the exact same files selected by the survey.
    pub async fn install_streams(&self, db: &Db) -> Result<u64, Error> {
        if self.streams.is_empty() {
            return Ok(0);
        }
        Ok(db.import_decypharr_streams(&self.streams).await?)
    }

    /// Reopen one bounded job at a time and verify the exact bytes we surveyed.
    pub async fn apply(
        &self,
        db: &Db,
        client: &Client,
        progress: impl Fn(Progress),
    ) -> Result<Imported, Error> {
        let mut result = Imported::default();
        for (reason, count) in &self.survey.failures {
            result.skip_reasons.insert((*reason).to_owned(), *count);
        }
        for (skip, count) in &self.survey.skipped {
            result.skip_reasons.insert(skip.reason().to_owned(), *count);
        }
        result.skipped_count = result.skip_reasons.values().sum();
        result.skipped.clone_from(&self.manifest.skipped);
        let pre_skipped = result.skipped_count;
        let existing: HashSet<_> = db.legacy_paths().await?.into_iter().collect();
        let total = self
            .survey
            .importable_files()
            .saturating_sub(existing.len() as u64);
        let mut written = 0;
        let mut batch = ItemBatch::default();
        let root = db.item(ItemId::CONTENT).await?.ok_or(Error::NoContent)?;
        let mut dirs = HashMap::new();
        let mut mapped = HashSet::new();
        progress(Progress::at(Stage::Files, 0, total));
        for (id, job) in &self.manifest.jobs {
            let source = self.manifest.root.clone();
            let path = source.join("usenet/meta").join(format!("{id}.meta"));
            let digest = job.digest;
            let meta = tokio::task::spawn_blocking(move || {
                let bytes = read_regular_limited(&source, &path, MAX_META_BYTES)
                    .map_err(|source| Error::Io { path, source })?;
                if Sha256::digest(&bytes)[..] != digest {
                    return Err(Error::Changed);
                }
                codec::decode_v2(&bytes).map_err(|_| Error::Changed)
            })
            .await??;
            for file in &job.files {
                let src = meta.files.get(file.index).ok_or(Error::Changed)?;
                let legacy = format!("__all__/{}/{}", file.folder, src.name);
                if existing.contains(&legacy) {
                    result.files += 1;
                    continue;
                }
                let category = destination_category(&file.category);
                if category != file.category
                    && !file.category.is_empty()
                    && mapped.insert(file.category.clone())
                {
                    info!(
                        from = %file.category,
                        to = %category,
                        "Decypharr category mapped to a single content folder"
                    );
                }
                let converted =
                    match convert::convert_counted(src, client, &mut result.fetched).await {
                        Ok(m) => m,
                        Err(ConversionError::Provider) => {
                            result.provider_errors += 1;
                            result.retryable_failures += 1;
                            // An outage must not block independent offline files.
                            continue;
                        }
                        Err(err) => {
                            result.skip(legacy, err.reason().to_owned());
                            continue;
                        }
                    };
                let mut parent = root.clone();
                for name in [category.as_str(), file.folder.as_str()] {
                    let path = format!("{}/{name}", parent.path);
                    if let Some(dir) = dirs.get(&path) {
                        parent = Item::clone(dir);
                        continue;
                    }
                    parent = if let Some(dir) = db.item_by_path(&path).await? {
                        if dir.kind != ItemKind::Directory {
                            return Err(Error::Changed);
                        }
                        dir
                    } else {
                        let dir = Item::child(&parent, name, ItemKind::Directory)?;
                        batch.push(dir.clone(), HealthStatus::default(), None, None);
                        result.directories += 1;
                        dir
                    };
                    dirs.insert(path, parent.clone());
                }
                let kind = if matches!(converted, FileMeta::Nzb(_)) {
                    ItemKind::NzbFile
                } else {
                    ItemKind::Multipart
                };
                let mut item = Item::child(&parent, &src.name, kind)?;
                let blob_id = BlobId::new();
                item.meta_blob = Some(blob_id);
                item.size = Some(converted.size());
                item.encrypted = converted.encrypted();
                if file.added > 0 {
                    item.created_at = file.added.saturating_mul(1000);
                }
                item.release_date =
                    (meta.date_posted_unix > 0).then(|| meta.date_posted_unix.saturating_mul(1000));
                batch.push(
                    item,
                    HealthStatus {
                        next_check: Some(now_ms()),
                        ..HealthStatus::default()
                    },
                    Some((blob_id, blob::encode_meta(&converted)?)),
                    Some(legacy),
                );
                result.files += 1;
                written += 1;
                if batch.is_full() {
                    batch.flush(db).await?;
                }
            }
            progress(Progress {
                skipped: result.skipped_count - pre_skipped + result.retryable_failures,
                ..Progress::at(Stage::Files, written, total)
            });
        }
        batch.flush(db).await?;
        if result.retryable_failures == 0 {
            progress(Progress::counting(Stage::Finishing));
        }
        Ok(result)
    }
}

/// The `/content` folder for a Decypharr category. A nested label such as `tv/hd` becomes
/// `tv_hd`, the folder the queue gives the same SAB category, so its files still import.
fn destination_category(category: &str) -> String {
    infinidysk_queue::names::sanitize(category).unwrap_or_else(|| "uncategorized".to_owned())
}

#[cfg(test)]
mod tests {
    use super::destination_category;

    #[test]
    fn nested_and_empty_categories_map_to_one_safe_folder() {
        assert_eq!(destination_category("tv"), "tv");
        assert_eq!(destination_category("tv/hd"), "tv_hd");
        assert_eq!(destination_category(""), "uncategorized");
        assert_eq!(destination_category(".."), "uncategorized");
    }
}
