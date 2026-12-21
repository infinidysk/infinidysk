//! Disk tier of the segment cache: one checksummed file per article under the cache
//! directory, written behind the reader and evicted least recently used first.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod pins;

use bytes::Bytes;
use infinidysk_core::trace::{Probe, Step};
use pins::Protected;
pub use pins::{PinArticle, PinError, PinLease, PinMode};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

const MAGIC: &[u8; 4] = b"IDSC";
/// Version 2 added where the article is posted, under the CRC. Files of version 1 are
/// dropped when read, which
/// also drops wrong articles cached before bodies were checked against their layout.
const VERSION: u16 = 2;
// v3 uses the final word for the volume size. Slice checks are repeated on reload.
const INFERRED: u16 = 3;
/// Magic, version, id length, data length, CRC32, posted offset, announced length. The
/// CRC covers every byte of the file but itself.
const HEADER: usize = 4 + 2 + 2 + 4 + 4 + 8 + 8;

/// Where a cached article is posted, as its yEnc headers say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Posted {
    pub(crate) offset: u64,
    /// Bytes the headers announce, which can differ from the body's length.
    pub(crate) announced: u64,
    pub(crate) inferred: Option<infinidysk_nntp::Inferred>,
}

impl Posted {
    fn possible(self, expect: Option<infinidysk_nntp::Expect>, len: u64) -> bool {
        if let Some(e) = self.inferred {
            return expect.is_some_and(|r| {
                r.min_len == r.max_len
                    && r.admits(self.offset, len)
                    && r.accepts_inferred(e.file_size)
            });
        }
        expect.is_none_or(|e| e.admits(self.offset, len))
            && !(self.offset == 0 && self.announced > len)
    }

    pub(crate) fn fits(self, expect: Option<infinidysk_nntp::Expect>, len: u64) -> bool {
        self.possible(expect, len) && expect.is_none_or(|r| r.accepts_evidence(self.inferred))
    }

    // Only a complete, CRC-checked disk entry reaches here. A v2 record at zero
    // with an oversized claim may predate the distinction between absent and zero.
    pub(crate) fn verify(&mut self, expect: Option<infinidysk_nntp::Expect>, data: &[u8]) -> bool {
        let len = data.len() as u64;
        if self.inferred.is_none() && self.offset == 0 && self.announced > len {
            if expect.and_then(infinidysk_nntp::Expect::check).is_none() {
                return false;
            }
            self.inferred = Some(infinidysk_nntp::Inferred {
                file_size: self.announced,
                check: None,
            });
        }
        if !self.possible(expect, len) {
            return false;
        }
        if let Some(e) = &mut self.inferred
            && let Some(check) = expect.and_then(infinidysk_nntp::Expect::check)
        {
            if !check.matches(data) {
                return false;
            }
            e.check = Some(check);
        }
        true
    }
}
/// Writes waiting for the writer; more are dropped, the cache is best effort.
const QUEUED_WRITES: usize = 64;
/// Maximum article bytes queued for ordinary [`Disk::offer`] writes; additional offers are
/// skipped even when fewer than [`QUEUED_WRITES`] large articles are queued.
///
/// Rare [`Disk::replace`] writes still wait rather than dropping (so a wrong on-disk copy is
/// not left behind) and charge the same counter so ordinary offers back off while they drain.
const QUEUED_WRITE_BYTES: usize = 64_000_000;
/// Eviction frees down to this share of the size limit, so it runs in batches.
const EVICT_TO_PERCENT: u64 = 90;
/// Left free on the volume no matter the size limit.
const RESERVE: u64 = 1_000_000_000;
const SWEEP_EVERY: Duration = Duration::from_secs(600);
/// Unreadable files warn this often at most; the ones between are counted.
const WARN_EVERY: Duration = Duration::from_secs(60);

/// The open instance per canonical directory. A second instance would scan away the
/// first one's unfinished writes and evict files it indexed.
static OWNERS: Mutex<Vec<(PathBuf, Weak<Disk>)>> = Mutex::new(Vec::new());
static OPENED: AtomicU64 = AtomicU64::new(0);

fn owner(owners: &[(PathBuf, Weak<Disk>)], dir: &Path) -> Option<Arc<Disk>> {
    owners
        .iter()
        .find(|(owned, _)| owned == dir)
        .and_then(|(_, disk)| disk.upgrade())
}

fn owners() -> MutexGuard<'static, Vec<(PathBuf, Weak<Disk>)>> {
    OWNERS.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct Disk {
    dir: PathBuf,
    max_bytes: AtomicU64,
    max_age_secs: AtomicU64,
    index: Mutex<Index>,
    // Serialize renames and unlinks. Ordinary cache hits never take this lock.
    changes: Arc<tokio::sync::Mutex<()>>,
    pub(crate) restoring: AtomicBool,
    pub(crate) damage: AtomicU64,
    writes: mpsc::Sender<Write>,
    queued_bytes: Arc<AtomicUsize>,
    max_queued_bytes: usize,
    /// Ends this run's unfinished writes, which the scan running alongside must keep.
    tmp_suffix: String,
    indexing: AtomicBool,
    written: AtomicU64,
    evicted: AtomicU64,
    skipped: AtomicU64,
    failed: AtomicU64,
    warned: Mutex<Warned>,
    /// One reference per queued or running timestamp update, plus the disk's own.
    #[cfg(feature = "bench")]
    pub(crate) touches: Arc<()>,
}

/// Limits the warning about unreadable files to one per [`WARN_EVERY`].
#[derive(Default)]
struct Warned {
    at: Option<Instant>,
    held_back: u64,
}

impl Warned {
    /// How many warnings were held back since the last one, if one is due at `now`.
    fn due(&mut self, now: Instant) -> Option<u64> {
        if self
            .at
            .is_some_and(|at| now.duration_since(at) < WARN_EVERY)
        {
            self.held_back += 1;
            return None;
        }
        self.at = Some(now);
        Some(std::mem::take(&mut self.held_back))
    }
}

/// Why a cache file is dropped instead of served.
#[derive(Debug)]
enum Unreadable {
    /// An eviction, or a clean-up by hand, removed the file after the index check.
    Missing,
    Read(io::Error),
    /// Another release wrote the file.
    Version(u16),
    Damaged(&'static str),
}

impl Unreadable {
    /// Whether normal operation leads here, so it is not worth a warning.
    const fn expected(&self) -> bool {
        matches!(self, Self::Missing | Self::Version(_))
    }
}

impl From<io::Error> for Unreadable {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::NotFound {
            Self::Missing
        } else {
            Self::Read(error)
        }
    }
}

impl fmt::Display for Unreadable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("file is missing"),
            Self::Read(error) => write!(f, "read failed: {error}"),
            Self::Version(version) => write!(f, "format version {version}, not {VERSION}"),
            Self::Damaged(what) => f.write_str(what),
        }
    }
}

#[derive(Default)]
struct Index {
    entries: HashMap<u128, Entry>,
    pins: HashMap<u128, Protected>,
    committed: u64,
    protected: u64,
    count: u64,
    total: u64,
}

#[derive(Clone, Copy)]
struct Entry {
    bytes: u64,
    /// Unix seconds of the last write or hit.
    used: u64,
}

impl Index {
    fn entry(&self, key: u128) -> Option<&Entry> {
        self.entries
            .get(&key)
            .or_else(|| self.pins.get(&key)?.entry.as_ref())
    }

    fn insert(&mut self, key: u128, entry: Entry) {
        self.remove(key);
        self.total += entry.bytes;
        self.count += 1;
        if let Some(p) = self.pins.get_mut(&key) {
            // The startup scan can discover the actual size after reservation.
            self.committed += entry.bytes.saturating_sub(p.bytes);
            p.bytes = p.bytes.max(entry.bytes);
            p.entry = Some(entry);
            self.protected += entry.bytes;
        } else {
            self.entries.insert(key, entry);
        }
    }

    fn remove(&mut self, key: u128) {
        let old = if let Some(p) = self.pins.get_mut(&key) {
            p.verified = false;
            let old = p.entry.take();
            self.protected -= old.map_or(0, |e| e.bytes);
            old
        } else {
            self.entries.remove(&key)
        };
        if let Some(old) = old {
            self.total -= old.bytes;
            self.count -= 1;
        }
    }
}

/// What the disk tier holds now, and counters since it started; sizes are bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskStats {
    pub dir: PathBuf,
    /// Still indexing files an earlier run left; `bytes` and `items` grow meanwhile.
    pub indexing: bool,
    pub bytes: u64,
    pub items: u64,
    pub protected_bytes: u64,
    pub committed_bytes: u64,
    /// `limit`, lowered so the volume keeps 1 GB free.
    pub capacity: u64,
    pub limit: u64,
    /// Free space on the volume.
    pub free: Option<u64>,
    pub max_age: Duration,
    pub written: u64,
    pub evicted: u64,
    /// Writes dropped because the writer was behind.
    pub skipped: u64,
    pub failed: u64,
}

impl Disk {
    /// Creates `dir` and checks it is writable, then indexes what it already holds in the
    /// background. Returns the instance still open on `dir`, with the new limits, if a
    /// task or reader still holds one.
    #[cfg(test)]
    async fn open(dir: PathBuf, max_bytes: u64, max_age_secs: u64) -> io::Result<Arc<Self>> {
        Self::open_for_cache(dir, max_bytes, max_age_secs, false).await
    }
    pub(crate) async fn open_for_cache(
        dir: PathBuf,
        max_bytes: u64,
        max_age_secs: u64,
        restoring: bool,
    ) -> io::Result<Arc<Self>> {
        tokio::fs::create_dir_all(&dir).await?;
        // Resolved, so reads survive the configured symlink being removed.
        let dir = tokio::fs::canonicalize(&dir).await?;
        let open = owner(&owners(), &dir);
        if let Some(disk) = open {
            disk.set_limits(max_bytes, max_age_secs);
            return Ok(disk);
        }
        let run = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let tmp_suffix = format!(".{run:x}-{:x}.tmp", OPENED.fetch_add(1, Ordering::Relaxed));
        let probe = dir.join(format!(".probe{tmp_suffix}"));
        tokio::fs::write(&probe, b"probe").await?;
        tokio::fs::remove_file(&probe).await?;
        let (writes, queue) = mpsc::channel(QUEUED_WRITES);
        let disk = {
            let mut owners = owners();
            if let Some(disk) = owner(&owners, &dir) {
                drop(owners);
                disk.set_limits(max_bytes, max_age_secs);
                return Ok(disk);
            }
            let disk = Arc::new(Self {
                dir: dir.clone(),
                max_bytes: AtomicU64::new(max_bytes),
                max_age_secs: AtomicU64::new(max_age_secs),
                index: Mutex::default(),
                changes: Arc::default(),
                restoring: AtomicBool::new(restoring),
                damage: AtomicU64::new(0),
                writes,
                queued_bytes: Arc::new(AtomicUsize::new(0)),
                max_queued_bytes: QUEUED_WRITE_BYTES,
                tmp_suffix,
                indexing: AtomicBool::new(true),
                written: AtomicU64::new(0),
                evicted: AtomicU64::new(0),
                skipped: AtomicU64::new(0),
                failed: AtomicU64::new(0),
                warned: Mutex::default(),
                #[cfg(feature = "bench")]
                touches: Arc::default(),
            });
            owners.retain(|(_, disk)| disk.strong_count() > 0);
            owners.push((dir, Arc::downgrade(&disk)));
            disk
        };
        let weak = Arc::downgrade(&disk);
        let (dir, ours) = (disk.dir.clone(), disk.tmp_suffix.clone());
        infinidysk_nntp::spawn_named("disk-cache-scan", async move {
            scan(weak.clone(), dir, ours).await;
            if let Some(disk) = weak.upgrade() {
                disk.indexing.store(false, Ordering::Release);
            }
        });
        infinidysk_nntp::spawn_named(
            "disk-cache-writer",
            write_behind(Arc::downgrade(&disk), queue),
        );
        infinidysk_nntp::spawn_named("disk-cache-sweep", sweep(Arc::downgrade(&disk)));
        Ok(disk)
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn set_limits(&self, max_bytes: u64, max_age_secs: u64) {
        self.max_bytes.store(max_bytes, Ordering::Relaxed);
        self.max_age_secs.store(max_age_secs, Ordering::Relaxed);
    }

    pub(crate) fn stats(&self) -> DiskStats {
        let (bytes, items, protected_bytes, committed_bytes) = {
            let index = self.lock();
            (index.total, index.count, index.protected, index.committed)
        };
        let limit = self.max_bytes.load(Ordering::Relaxed);
        let free = free_space(&self.dir);
        DiskStats {
            dir: self.dir.clone(),
            indexing: self.indexing.load(Ordering::Relaxed),
            bytes,
            items,
            protected_bytes,
            committed_bytes,
            capacity: capped(limit, bytes, free),
            limit,
            free,
            max_age: Duration::from_secs(self.max_age_secs.load(Ordering::Relaxed)),
            written: self.written.load(Ordering::Relaxed),
            evicted: self.evicted.load(Ordering::Relaxed),
            skipped: self.skipped.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
        }
    }

    fn capacity(&self, held: u64) -> u64 {
        capped(
            self.max_bytes.load(Ordering::Relaxed),
            held,
            free_space(&self.dir),
        )
    }

    /// Queues `data`, posted as `posted` says, for writing unless a file for the article
    /// exists; dropped when the writer is behind by count or queued bytes.
    pub(crate) fn offer(&self, message_id: &str, posted: Posted, data: Bytes) {
        if self.lock().entry(key(message_id)).is_some() {
            return;
        }
        let Some(queued) = try_reserve_bytes(&self.queued_bytes, data.len(), self.max_queued_bytes)
        else {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        if self.queue(message_id, posted, data, false, queued).is_err() {
            self.skipped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// [`offer`](Self::offer) in place of the article's file, which held another copy.
    ///
    /// The single writer orders it with offers for the same article: an offer queued
    /// before it is overwritten, and one queued after it finds the file and is dropped.
    /// When the writer is behind, the replacement waits for room instead of being
    /// dropped (bypassing [`QUEUED_WRITE_BYTES`], which gates ordinary offers only, while
    /// charging the same counter so offers back off). Removing the file here instead would
    /// race the writer.
    pub(crate) fn replace(&self, message_id: &str, posted: Posted, data: Bytes) {
        let queued = force_reserve_bytes(&self.queued_bytes, data.len());
        if let Err(TrySendError::Full(write)) = self.queue(message_id, posted, data, true, queued) {
            let writes = self.writes.clone();
            // ponytail: one task per replacement while the writer is behind; replacements
            // follow a passed-over copy, so they are rare.
            tokio::spawn(async move { writes.send(write).await.ok() });
        }
    }

    #[allow(clippy::result_large_err)] // A full channel returns the pending write for retry without allocating per article.
    fn queue(
        &self,
        message_id: &str,
        posted: Posted,
        data: Bytes,
        replace: bool,
        queued: QueuedBytes,
    ) -> Result<(), TrySendError<Write>> {
        let write = Write {
            message_id: message_id.into(),
            posted,
            data,
            replace,
            done: None,
            _queued: queued,
        };
        self.writes.try_send(write)
    }

    /// The article's body and where it is posted.
    pub(crate) async fn get(
        self: &Arc<Self>,
        message_id: &str,
        probe: Option<&Probe>,
    ) -> Option<(Bytes, Posted)> {
        let key = key(message_id);
        self.lock().entry(key)?;
        if let Some(probe) = probe {
            probe.step(Step::DiskRead);
        }
        let path = self.path(key);
        let read = || async { decode(tokio::fs::read(&path).await?, message_id) };
        let data = match read().await {
            Ok(data) => data,
            Err(reason) => {
                let suppressed = if reason.expected() {
                    None
                } else {
                    let mut warned = self.warned.lock().unwrap_or_else(PoisonError::into_inner);
                    warned.due(Instant::now())
                };
                if let Some(suppressed) = suppressed {
                    tracing::warn!(
                        path = %path.display(),
                        %reason,
                        suppressed,
                        "could not read a disk cache file"
                    );
                } else {
                    tracing::debug!(
                        path = %path.display(),
                        %reason,
                        "could not read a disk cache file"
                    );
                }
                // A writer or a pin verification can hold the lock. Playback
                // falls back to the provider instead of waiting for them.
                if let Ok(changes) = Arc::clone(&self.changes).try_lock_owned() {
                    self.recheck(key, message_id, changes).await?
                } else {
                    let disk = Arc::clone(self);
                    let message_id = message_id.to_owned();
                    tokio::spawn(async move {
                        let changes = Arc::clone(&disk.changes).lock_owned();
                        disk.recheck(key, &message_id, changes.await).await;
                    });
                    return None;
                }
            }
        };
        {
            let mut index = self.lock();
            if let Some(entry) = index.entries.get_mut(&key) {
                entry.used = now();
            } else if let Some(entry) = index.pins.get_mut(&key).and_then(|p| p.entry.as_mut()) {
                entry.used = now();
            }
            drop(index);
        }
        // The next run's scan reads recency back from the file time.
        #[cfg(feature = "bench")]
        let touch = Arc::clone(&self.touches);
        tokio::task::spawn_blocking(move || {
            let result =
                std::fs::File::open(path).and_then(|file| file.set_modified(SystemTime::now()));
            #[cfg(feature = "bench")]
            drop(touch);
            result
        });
        Some(data)
    }

    // A cancelled playback or pin must not leave an unlink running after
    // the writer was allowed to replace the entry, even across a reopen.
    /// Reads `key` again under the change lock after a failed read. A
    /// replacement written since then reads back intact and stays. A transient
    /// I/O error is not evidence of a corrupt file.
    async fn recheck(
        self: &Arc<Self>,
        key: u128,
        message_id: &str,
        changes: tokio::sync::OwnedMutexGuard<()>,
    ) -> Option<(Bytes, Posted)> {
        self.lock().entry(key)?;
        let path = self.path(key);
        let read = async { decode(tokio::fs::read(&path).await?, message_id) };
        match read.await {
            Ok(data) => Some(data),
            Err(Unreadable::Read(_)) => {
                let mut index = self.lock();
                if let Some(pin) = index.pins.get_mut(&key) {
                    pin.verified = false;
                    self.damage.fetch_add(1, Ordering::Release);
                } else {
                    // An ordinary copy failed twice. Forget it but keep the
                    // file, so a provider copy can be written over it. The
                    // next startup scan indexes the file again if none is.
                    index.remove(key);
                }
                drop(index);
                drop(changes);
                None
            }
            Err(_) => {
                self.discard(key, changes).await;
                None
            }
        }
    }

    async fn discard(self: &Arc<Self>, key: u128, changes: tokio::sync::OwnedMutexGuard<()>) {
        self.lock().remove(key);
        self.damage.fetch_add(1, Ordering::Release);
        let disk = Arc::clone(self);
        let _ = tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_file(disk.path(key));
            drop(changes);
        })
        .await;
    }

    fn path(&self, key: u128) -> PathBuf {
        let name = format!("{key:032x}");
        self.dir.join(&name[..2]).join(name)
    }

    /// Where this instance writes `key` before renaming it into place.
    pub(crate) fn tmp_path(&self, key: u128) -> PathBuf {
        let mut tmp = self.path(key).into_os_string();
        tmp.push(&self.tmp_suffix);
        PathBuf::from(tmp)
    }

    fn lock(&self) -> MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Deletes least recently used files until under the size limit, and any older than
    /// the age limit.
    async fn evict(&self) {
        if self.restoring.load(Ordering::Acquire) {
            return;
        }
        let _guard = self.changes.lock().await;
        self.trim(0).await;
    }

    /// Evicts ordinary entries by age and, over capacity with `incoming`
    /// bytes still to write, down to the eviction target.
    async fn trim(&self, incoming: u64) {
        let oldest = now().saturating_sub(self.max_age_secs.load(Ordering::Relaxed));
        let victims: Vec<u128> = {
            let mut index = self.lock();
            let capacity = self.capacity(index.total).saturating_sub(index.committed);
            let ordinary = index.total.saturating_sub(index.protected);
            let mut entries: Vec<(u128, Entry)> =
                index.entries.iter().map(|(k, e)| (*k, *e)).collect();
            entries.sort_unstable_by_key(|(_, e)| e.used);
            let target = if ordinary.saturating_add(incoming) > capacity {
                (capacity / 100 * EVICT_TO_PERCENT).min(capacity.saturating_sub(incoming))
            } else {
                u64::MAX
            };
            let mut total = ordinary;
            let victims: Vec<u128> = entries
                .into_iter()
                .take_while(|(_, e)| {
                    let evict = total > target || e.used < oldest;
                    if evict {
                        total -= e.bytes;
                    }
                    evict
                })
                .map(|(k, _)| k)
                .collect();
            let before = index.total;
            for key in &victims {
                index.remove(*key);
            }
            self.evicted
                .fetch_add(before - index.total, Ordering::Relaxed);
            victims
        };
        for key in victims {
            let _ = tokio::fs::remove_file(self.path(key)).await;
        }
    }
}

/// `limit`, lowered so the volume keeps [`RESERVE`] free.
fn capped(limit: u64, held: u64, free: Option<u64>) -> u64 {
    free.map_or(limit, |free| {
        limit.min(held.saturating_add(free).saturating_sub(RESERVE))
    })
}

/// Bytes free for unprivileged writes on the volume holding `dir`, or its nearest
/// existing parent.
pub fn free_space(dir: &Path) -> Option<u64> {
    dir.ancestors().find_map(|dir| {
        let stat = nix::sys::statvfs::statvfs(dir).ok()?;
        #[allow(clippy::useless_conversion)] // The block counts are u32 on macOS.
        let free = u64::from(stat.blocks_available()).saturating_mul(stat.fragment_size());
        Some(free)
    })
}

fn key(message_id: &str) -> u128 {
    let digest = Sha256::digest(message_id.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    u128::from_be_bytes(bytes)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn encode(message_id: &str, posted: Posted, data: &[u8]) -> Option<Vec<u8>> {
    let id_len = u16::try_from(message_id.len()).ok()?;
    let data_len = u32::try_from(data.len()).ok()?;
    let mut file = Vec::with_capacity(HEADER + message_id.len() + data.len());
    file.extend_from_slice(MAGIC);
    let version = if posted.inferred.is_some() {
        INFERRED
    } else {
        VERSION
    };
    file.extend_from_slice(&version.to_le_bytes());
    file.extend_from_slice(&id_len.to_le_bytes());
    file.extend_from_slice(&data_len.to_le_bytes());
    file.extend_from_slice(&[0; 4]);
    file.extend_from_slice(&posted.offset.to_le_bytes());
    file.extend_from_slice(
        &posted
            .inferred
            .map_or(posted.announced, |e| e.file_size)
            .to_le_bytes(),
    );
    file.extend_from_slice(message_id.as_bytes());
    file.extend_from_slice(data);
    let crc = checksum(&file);
    file[12..16].copy_from_slice(&crc.to_le_bytes());
    Some(file)
}

/// CRC32 of every byte of `file` but the CRC field.
fn checksum(file: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&file[..12]);
    hasher.update(&file[16..]);
    hasher.finalize()
}

fn posted_from_header(header: &[u8]) -> Posted {
    let u64_at = |at: usize| {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(&header[at..at + 8]);
        u64::from_le_bytes(bytes)
    };
    Posted {
        offset: u64_at(16),
        announced: u64_at(24),
        inferred: (header[4..6] == INFERRED.to_le_bytes()).then(|| infinidysk_nntp::Inferred {
            file_size: u64_at(24),
            check: None,
        }),
    }
}

/// The body in `file` and where it is posted, if it is intact and belongs to
/// `message_id`. The body shares `file`'s buffer instead of being copied out of it.
fn decode(file: Vec<u8>, message_id: &str) -> Result<(Bytes, Posted), Unreadable> {
    use Unreadable::Damaged;
    // Magic and version come first: older versions have a shorter header, so a small
    // file of one is not truncated.
    let (Some(magic), Some(&[low, high])) = (file.get(..4), file.get(4..6)) else {
        return Err(Damaged("truncated"));
    };
    if magic != MAGIC {
        return Err(Damaged("not a cache file"));
    }
    let version = u16::from_le_bytes([low, high]);
    if !matches!(version, VERSION | INFERRED) {
        return Err(Unreadable::Version(version));
    }
    let (header, rest) = file.split_at_checked(HEADER).ok_or(Damaged("truncated"))?;
    let u16_at = |at: usize| u16::from_le_bytes([header[at], header[at + 1]]);
    let u32_at = |at: usize| {
        u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    let id_len = usize::from(u16_at(6));
    let (id, data) = rest.split_at_checked(id_len).ok_or(Damaged("truncated"))?;
    if u32::try_from(data.len()).ok() != Some(u32_at(8)) {
        return Err(Damaged("length does not match its header"));
    }
    if checksum(&file) != u32_at(12) {
        return Err(Damaged("checksum mismatch"));
    }
    // Checked last: with a good checksum, a different id is another article's file.
    if id != message_id.as_bytes() {
        return Err(Damaged("holds another article"));
    }
    let posted = posted_from_header(header);
    Ok((Bytes::from(file).slice(HEADER + id_len..), posted))
}

/// Indexes files left by earlier runs and removes their unfinished writes; `ours` is
/// the temp suffix of `disk`, whose directory is `dir`.
async fn scan(disk: Weak<Disk>, dir: PathBuf, ours: String) {
    let Ok(mut shards) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    while let Ok(Some(shard)) = shards.next_entry().await {
        let Ok(mut files) = tokio::fs::read_dir(shard.path()).await else {
            continue;
        };
        while let Ok(Some(file)) = files.next_entry().await {
            let name = file.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".tmp") {
                if !name.ends_with(&ours) {
                    // Held while deleting, so no newer instance can own the directory.
                    let Some(_owner) = disk.upgrade() else {
                        return;
                    };
                    let _ = tokio::fs::remove_file(file.path()).await;
                }
                continue;
            }
            let (Ok(key), Ok(meta)) = (u128::from_str_radix(&name, 16), file.metadata().await)
            else {
                continue;
            };
            let used = meta
                .modified()
                .ok()
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs());
            let Some(disk) = disk.upgrade() else {
                return;
            };
            let mut index = disk.lock();
            if index.entry(key).is_none() {
                index.insert(
                    key,
                    Entry {
                        bytes: meta.len(),
                        used,
                    },
                );
            }
        }
    }
    if let Some(disk) = disk.upgrade() {
        disk.evict().await;
    }
}

/// Tracks article bytes queued in `Disk::writes` until the `Write` is processed or dropped.
struct QueuedBytes {
    bytes: usize,
    counter: Arc<AtomicUsize>,
}

impl Drop for QueuedBytes {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

fn try_reserve_bytes(
    counter: &Arc<AtomicUsize>,
    bytes: usize,
    limit: usize,
) -> Option<QueuedBytes> {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current.checked_add(bytes)?;
        if next > limit {
            return None;
        }
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => {
                return Some(QueuedBytes {
                    bytes,
                    counter: Arc::clone(counter),
                });
            }
            Err(actual) => current = actual,
        }
    }
}

fn force_reserve_bytes(counter: &Arc<AtomicUsize>, bytes: usize) -> QueuedBytes {
    counter.fetch_add(bytes, Ordering::Relaxed);
    QueuedBytes {
        bytes,
        counter: Arc::clone(counter),
    }
}

/// A body queued for the writer.
struct Write {
    message_id: Arc<str>,
    posted: Posted,
    data: Bytes,
    /// Overwrites a file the article has; an offer never does.
    replace: bool,
    done: Option<tokio::sync::oneshot::Sender<Result<(), PinError>>>,
    _queued: QueuedBytes,
}

async fn write_behind(disk: Weak<Disk>, mut queue: mpsc::Receiver<Write>) {
    while let Some(mut write) = queue.recv().await {
        let Some(disk) = disk.upgrade() else { return };
        let done = write.done.take();
        if done
            .as_ref()
            .is_some_and(tokio::sync::oneshot::Sender::is_closed)
        {
            continue;
        }
        let result = disk.store(&write, done.is_some()).await;
        if let Some(done) = done {
            let _ = done.send(result);
        }
    }
}

impl Disk {
    /// The writer owns the operation through rename, even if the pin is cancelled.
    async fn store(&self, write: &Write, pin: bool) -> Result<(), PinError> {
        let key = key(&write.message_id);
        let _change = self.changes.lock().await;
        if self.restoring.load(Ordering::Acquire) {
            return Err(PinError::Indexing);
        }
        let bytes = (HEADER + write.message_id.len() + write.data.len()) as u64;
        let (held, committed, ordinary) = {
            let mut index = self.lock();
            if let Some(p) = index.pins.get(&key) {
                if !pin {
                    return Err(PinError::Conflict);
                }
                let required = p.required();
                if !write.posted.fits(Some(required), write.data.len() as u64) {
                    return Err(PinError::Placement(required));
                }
                if p.verified {
                    return Ok(());
                }
                // Charge an inexact tail before the writer allocates its file.
                if bytes > p.bytes {
                    let extra = bytes - p.bytes;
                    index.check_room(
                        self.max_bytes.load(Ordering::Relaxed),
                        free_space(&self.dir).ok_or(PinError::Unavailable)?,
                        extra,
                        extra,
                    )?;
                    index.committed += extra;
                    index.pins.get_mut(&key).ok_or(PinError::Conflict)?.bytes = bytes;
                }
            } else if pin {
                return Err(PinError::Conflict);
            } else if !write.replace && index.entries.contains_key(&key) {
                return Ok(());
            }
            (
                index.total,
                index.committed,
                index.total.saturating_sub(index.protected),
            )
        };
        if committed != 0 {
            let remaining = self.capacity(held).saturating_sub(committed);
            if !pin && bytes > remaining {
                self.skipped.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            // Count the incoming file, so a cache exactly at its limit
            // makes room instead of failing the free-space check below. A
            // pin article is already in `committed`. `capacity` lowers
            // `remaining` when the volume is short, so a pin still trims.
            let incoming = if pin { 0 } else { bytes };
            if ordinary.saturating_add(incoming) > remaining {
                self.trim(incoming).await;
            }
            if free_space(&self.dir).is_none_or(|free| free < RESERVE + bytes) {
                return Err(PinError::Unavailable);
            }
        }
        let file =
            encode(&write.message_id, write.posted, &write.data).ok_or(PinError::Conflict)?;
        let path = self.path(key);
        let tmp = self.tmp_path(key);
        let written = async {
            if let Some(shard) = path.parent() {
                tokio::fs::create_dir_all(shard).await?;
            }
            tokio::fs::write(&tmp, file).await?;
            tokio::fs::rename(&tmp, &path).await
        }
        .await;
        if let Err(error) = written {
            tracing::debug!(reason = %error, "segment cache write failed");
            self.failed.fetch_add(1, Ordering::Relaxed);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(PinError::Unavailable);
        }
        self.written.fetch_add(bytes, Ordering::Relaxed);
        let (total, charged) = {
            let mut index = self.lock();
            index.insert(key, Entry { bytes, used: now() });
            if let Some(p) = index.pins.get_mut(&key) {
                p.verified = pin
                    && write
                        .posted
                        .fits(Some(p.required()), write.data.len() as u64);
                p.evidence = write.posted.inferred;
                // A shorter replacement frees space only after the rename.
                let excess = p.bytes - bytes;
                p.bytes = bytes;
                index.committed -= excess;
            }
            (
                index.total,
                index
                    .total
                    .saturating_sub(index.protected)
                    .saturating_add(index.committed),
            )
        };
        if charged > self.capacity(total) {
            self.trim(0).await;
        }
        Ok(())
    }
}

async fn sweep(disk: Weak<Disk>) {
    loop {
        tokio::time::sleep(SWEEP_EVERY).await;
        let Some(disk) = disk.upgrade() else {
            return;
        };
        disk.evict().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn posted(offset: u64, announced: u64) -> Posted {
        Posted {
            offset,
            announced,
            inferred: None,
        }
    }

    #[test]
    fn inferred_records_recheck_the_required_slice_after_restart() {
        let proof = infinidysk_core::Par2Proof {
            set_id: Some([1; 16]),
            file_length: 8,
            slice_size: 4,
            slice_md5: vec![[0; 16]; 2],
            slice_crc32: vec![0; 2],
            file_id: [0; 16],
            file_md5: [0; 16],
            md5_16k: [0; 16],
        };
        let expected = infinidysk_nntp::Expect::exact(0, 4);
        let geometry = expected.numbered(0, 2, 0, 8, None);
        let checked = expected.slice(&proof).unwrap();
        let mut saved = posted(0, 8);
        let data = b"body";
        assert!(!saved.verify(Some(geometry), data), "ambiguous version 2");
        saved.inferred = Some(infinidysk_nntp::Inferred {
            file_size: 8,
            check: checked.check(),
        });
        let wire = encode("a", saved, data).unwrap();
        assert_eq!(wire.len(), HEADER + 1 + data.len());
        assert_eq!(wire[4], 3);
        let (bytes, mut restored) = decode(wire, "a").unwrap();
        assert!(restored.fits(Some(geometry), 4));
        assert!(!restored.fits(Some(expected), 4));
        assert!(!restored.verify(Some(checked), &bytes));
        assert!(!restored.fits(Some(checked), 4));
    }

    #[test]
    fn files_round_trip_and_reject_damage() {
        let file = encode("a@b", posted(7, 4), b"body").unwrap();
        assert_eq!(
            decode(file.clone(), "a@b").ok(),
            Some((Bytes::from_static(b"body"), posted(7, 4)))
        );
        let reason = |file: Vec<u8>, id| decode(file, id).unwrap_err().to_string();
        for (at, what) in [(16, "posted offset"), (24, "announced length")] {
            let mut damaged = file.clone();
            damaged[at] ^= 1;
            assert_eq!(
                reason(damaged, "a@b"),
                "checksum mismatch",
                "flipped {what}"
            );
        }
        assert_eq!(reason(file.clone(), "other@b"), "holds another article");
        let mut damaged = file.clone();
        *damaged.last_mut().unwrap() ^= 1;
        assert_eq!(reason(damaged, "a@b"), "checksum mismatch", "flipped bit");
        assert_eq!(
            reason(file[..file.len() - 1].to_vec(), "a@b"),
            "length does not match its header"
        );
        assert_eq!(reason(file[..HEADER - 1].to_vec(), "a@b"), "truncated");
        assert_eq!(reason(Vec::new(), "a@b"), "truncated", "an empty file");
        let mut foreign = file;
        foreign[0] ^= 1;
        assert_eq!(reason(foreign, "a@b"), "not a cache file");
    }

    #[test]
    fn only_damage_and_read_errors_are_worth_a_warning() {
        let mut old = encode("a@b", posted(7, 4), b"body").unwrap();
        old[4..6].copy_from_slice(&1_u16.to_le_bytes());
        let old = decode(old, "a@b").unwrap_err();
        assert_eq!(old.to_string(), "format version 1, not 2");
        assert!(old.expected(), "an upgrade leaves files of the old version");
        // Version 1 had a 16-byte header, so its smallest files are shorter than ours.
        let mut small = b"IDSC".to_vec();
        small.extend_from_slice(&1_u16.to_le_bytes());
        small.extend_from_slice(&[0; 10]);
        small.extend_from_slice(b"a@b");
        assert!(small.len() < HEADER);
        let small = decode(small, "a@b").unwrap_err();
        assert_eq!(small.to_string(), "format version 1, not 2");

        let missing = Unreadable::from(io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(missing.to_string(), "file is missing");
        assert!(
            missing.expected(),
            "an eviction can remove a file being read"
        );

        let denied = Unreadable::from(io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(denied.to_string(), "read failed: permission denied");
        assert!(!denied.expected());
        assert!(!decode(Vec::new(), "a@b").unwrap_err().expected());
    }

    #[test]
    fn unreadable_files_warn_once_a_minute_and_count_the_rest() {
        let (mut warned, start) = (Warned::default(), Instant::now());
        assert_eq!(warned.due(start), Some(0));
        assert_eq!(warned.due(start + WARN_EVERY / 2), None);
        assert_eq!(warned.due(start + WARN_EVERY * 9 / 10), None);
        assert_eq!(warned.due(start + WARN_EVERY), Some(2));
        assert_eq!(warned.due(start + WARN_EVERY * 2), Some(0));
    }

    #[tokio::test]
    async fn a_replaced_file_holds_the_new_copy_and_an_old_version_is_dropped() {
        let dir =
            std::env::temp_dir().join(format!("infinidysk-disk-replace-{}", std::process::id()));
        let disk = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        until(|| !disk.stats().indexing).await;
        disk.offer("a@b", posted(5, 5), Bytes::from_static(b"wrong"));
        until(|| disk.stats().items == 1).await;
        disk.offer("a@b", posted(0, 5), Bytes::from_static(b"right"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            disk.get("a@b", None).await.unwrap().1.offset,
            5,
            "an offer keeps a file"
        );

        let right = Some((Bytes::from_static(b"right"), posted(0, 5)));
        let written = |id| {
            let (disk, right) = (&disk, &right);
            async move {
                for _ in 0..500 {
                    if disk.get(id, None).await == *right {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                false
            }
        };
        disk.replace("a@b", posted(0, 5), Bytes::from_static(b"right"));
        assert!(written("a@b").await);

        // An offer queued before a replacement is overwritten; one after it is dropped.
        disk.offer("c@d", posted(5, 5), Bytes::from_static(b"wrong"));
        disk.replace("c@d", posted(0, 5), Bytes::from_static(b"right"));
        disk.offer("c@d", posted(5, 5), Bytes::from_static(b"wrong"));
        assert!(written("c@d").await);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            disk.get("c@d", None).await,
            right,
            "the later offer is dropped"
        );

        // A version 1 file, as an earlier release wrote it.
        let path = disk.path(key("a@b"));
        let mut old = std::fs::read(&path).unwrap();
        old[4..6].copy_from_slice(&1_u16.to_le_bytes());
        std::fs::write(&path, old).unwrap();
        assert_eq!(disk.get("a@b", None).await, None);
        assert!(!path.exists(), "the old file is removed");

        let path = disk.path(key("c@d"));
        std::fs::write(&path, b"damaged").unwrap();
        assert_eq!(disk.get("c@d", None).await, None);
        assert!(!path.exists(), "the damaged file is removed");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_provider_copy_replaces_an_ordinary_file_that_stays_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("infinidysk-disk-denied-{}", std::process::id()));
        let disk = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        until(|| !disk.stats().indexing).await;
        disk.offer("a@b", posted(0, 5), Bytes::from_static(b"first"));
        until(|| disk.stats().items == 1).await;
        let path = disk.path(key("a@b"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            // Root reads the file anyway.
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }
        assert_eq!(disk.get("a@b", None).await, None);
        assert!(
            path.exists(),
            "a read error is no reason to delete the file"
        );
        disk.offer("a@b", posted(0, 5), Bytes::from_static(b"fresh"));
        let fresh = Some((Bytes::from_static(b"fresh"), posted(0, 5)));
        tokio::time::timeout(Duration::from_secs(5), async {
            while disk.get("a@b", None).await != fresh {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the provider copy replaces the unreadable file");
        assert_eq!(disk.stats().items, 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_hit_refreshes_the_file_time() {
        let dir =
            std::env::temp_dir().join(format!("infinidysk-disk-touch-{}", std::process::id()));
        let disk = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        disk.offer("a@b", posted(0, 4), Bytes::from_static(b"body"));
        for _ in 0..500 {
            if disk.stats().items == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let path = disk.path(key("a@b"));
        let old = UNIX_EPOCH + Duration::from_secs(1_000_000);
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();

        assert!(disk.get("a@b", None).await.is_some());
        let modified = || std::fs::metadata(&path).unwrap().modified().unwrap();
        for _ in 0..500 {
            if modified() > old {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(modified() > old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_scan_keeps_writes_in_progress() {
        let dir = std::env::temp_dir().join(format!("infinidysk-disk-scan-{}", std::process::id()));
        let disk = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        let shard = dir.join("00");
        std::fs::create_dir_all(&shard).unwrap();
        let ours = disk.tmp_path(1);
        let earlier = shard.join(format!("{:032x}.tmp", 2));
        std::fs::write(&ours, b"").unwrap();
        std::fs::write(&earlier, b"").unwrap();

        scan(
            Arc::downgrade(&disk),
            disk.dir.clone(),
            disk.tmp_suffix.clone(),
        )
        .await;
        assert!(ours.exists(), "this run's write was removed");
        assert!(!earlier.exists(), "an earlier run's write was kept");
        std::fs::remove_dir_all(dir).unwrap();
    }

    async fn until(done: impl Fn() -> bool) {
        for _ in 0..500 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not reached");
    }

    #[tokio::test]
    async fn reopening_a_directory_keeps_the_live_writer_s_files() {
        let dir =
            std::env::temp_dir().join(format!("infinidysk-disk-reopen-{}", std::process::id()));
        let first = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        until(|| !first.stats().indexing).await;
        let shard = dir.join("00");
        std::fs::create_dir_all(&shard).unwrap();
        // The cache let go of `first`, but its writer still holds it mid-write.
        let first_writing = first.tmp_path(1);
        std::fs::write(&first_writing, b"").unwrap();

        let second = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        until(|| !second.stats().indexing).await;
        assert!(first_writing.exists(), "the new scan removed a live write");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_closed_instance_s_scan_leaves_the_next_one_s_writes() {
        let dir =
            std::env::temp_dir().join(format!("infinidysk-disk-old-scan-{}", std::process::id()));
        let first = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        until(|| !first.stats().indexing).await;
        // What a scan of `first` captured before `first` closed.
        let (first_dir, first_suffix) = (first.dir.clone(), first.tmp_suffix.clone());
        let closed = Arc::downgrade(&first);
        drop(first);
        until(|| closed.strong_count() == 0).await;

        let second = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        until(|| !second.stats().indexing).await;
        let writing = second.tmp_path(1);
        std::fs::create_dir_all(writing.parent().unwrap()).unwrap();
        std::fs::write(&writing, b"").unwrap();

        scan(closed, first_dir, first_suffix).await;
        assert!(
            writing.exists(),
            "a closed instance's scan removed a live write"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn reopening_through_another_path_keeps_reading_the_same_files() {
        let base =
            std::env::temp_dir().join(format!("infinidysk-disk-alias-{}", std::process::id()));
        let real = base.join("real");
        let alias = base.join("alias");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let first = Disk::open(alias.clone(), 1 << 30, 3600).await.unwrap();
        first.offer("a@b", posted(0, 4), Bytes::from_static(b"body"));
        until(|| first.stats().items == 1).await;

        let second = Disk::open(real, 1 << 30, 3600).await.unwrap();
        std::fs::remove_file(alias).unwrap();
        assert_eq!(
            second.get("a@b", None).await,
            Some((Bytes::from_static(b"body"), posted(0, 4))),
            "the cache still read through the removed link"
        );
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn reopening_a_directory_removes_abandoned_writes() {
        let dir =
            std::env::temp_dir().join(format!("infinidysk-disk-abandon-{}", std::process::id()));
        let first = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        until(|| !first.stats().indexing).await;
        let shard = dir.join("00");
        std::fs::create_dir_all(&shard).unwrap();
        let abandoned = first.tmp_path(1);
        let legacy = shard.join(format!("{:032x}.tmp", 2));
        std::fs::write(&abandoned, b"").unwrap();
        std::fs::write(&legacy, b"").unwrap();
        let gone = Arc::downgrade(&first);
        drop(first);
        until(|| gone.strong_count() == 0).await;

        let second = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        until(|| !second.stats().indexing).await;
        assert!(!abandoned.exists(), "a closed run's write was kept");
        assert!(!legacy.exists(), "an earlier version's write was kept");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn stats_count_writes_and_evictions() {
        let dir =
            std::env::temp_dir().join(format!("infinidysk-disk-stats-{}", std::process::id()));
        let disk = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        disk.offer("a@b", posted(0, 4), Bytes::from_static(b"body"));
        for _ in 0..500 {
            let stats = disk.stats();
            if stats.items == 1 && !stats.indexing {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let stats = disk.stats();
        assert!(!stats.indexing);
        assert_eq!((stats.items, stats.written), (1, stats.bytes));

        disk.set_limits(0, 3600);
        disk.evict().await;
        let after = disk.stats();
        assert_eq!((after.items, after.evicted), (0, stats.written));
        assert_eq!(disk.queued_bytes.load(Ordering::Relaxed), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn queued_write_bytes_enforces_cap_and_releases_on_drop() {
        let counter = Arc::new(AtomicUsize::new(0));
        let first = try_reserve_bytes(&counter, 40, 100).expect("fits");
        let second = try_reserve_bytes(&counter, 60, 100).expect("fills cap");
        assert_eq!(counter.load(Ordering::Relaxed), 100);
        assert!(try_reserve_bytes(&counter, 1, 100).is_none());

        // Replacements account for their bytes even above the offer cap so offers back off.
        let forced = force_reserve_bytes(&counter, 25);
        assert_eq!(counter.load(Ordering::Relaxed), 125);
        drop(first);
        assert_eq!(counter.load(Ordering::Relaxed), 85);
        assert!(try_reserve_bytes(&counter, 20, 100).is_none());
        drop(forced);
        assert_eq!(counter.load(Ordering::Relaxed), 60);
        let third = try_reserve_bytes(&counter, 40, 100).expect("room freed");
        drop(second);
        drop(third);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn offer_skips_when_queued_bytes_cap_is_reached() {
        let dir =
            std::env::temp_dir().join(format!("infinidysk-disk-bytecap-{}", std::process::id()));
        let disk = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        // Hold the full byte budget so offers must be skipped even while channel slots are free.
        let hold = force_reserve_bytes(&disk.queued_bytes, QUEUED_WRITE_BYTES);
        disk.offer(
            "over@cap",
            posted(0, 16),
            Bytes::from_static(b"0123456789abcdef"),
        );
        assert_eq!(disk.stats().skipped, 1);
        assert_eq!(
            disk.queued_bytes.load(Ordering::Relaxed),
            QUEUED_WRITE_BYTES
        );

        drop(hold);
        assert_eq!(disk.queued_bytes.load(Ordering::Relaxed), 0);
        disk.offer("under@cap", posted(0, 4), Bytes::from_static(b"body"));
        until(|| disk.stats().items == 1).await;
        assert_eq!(disk.queued_bytes.load(Ordering::Relaxed), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
