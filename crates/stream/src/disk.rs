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
use infinidysk_nntp::Expect;
use pins::Protected;
pub use pins::{PinArticle, PinError, PinLease, PinMode};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

const MAGIC: &[u8; 4] = b"IDSC";
/// v3 adds the observed part under the checksum. A v2 entry has no record
/// of whether the article carried a usable number.
const VERSION: u16 = 3;
const V2_HEADER: usize = 4 + 2 + 2 + 4 + 4 + 8 + 8;
const HEADER: usize = V2_HEADER + 4;

/// Where a cached article is posted, as its yEnc headers say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Posted {
    pub(crate) offset: u64,
    /// Bytes the headers announce, which can differ from the body's length.
    pub(crate) announced: u64,
    /// None for a v2 disk entry. Zero for an observed header without a usable part.
    pub(crate) part: Option<u32>,
}

impl Posted {
    pub(crate) fn preferred(self, expect: Option<Expect>) -> bool {
        expect
            .is_none_or(|e| e.number.is_none() || (self.part.is_some() && !e.conflicts(self.part)))
    }

    /// An as-posted retry can improve the number only for the same decoded
    /// range. Compare with the copy present when each tier commits the write.
    pub(super) fn improves(self, len: usize, old: Self, old_len: usize, expect: Expect) -> bool {
        if expect.offset.is_none() && (self.offset, len) != (old.offset, old_len) {
            return false;
        }
        !expect.admits(old.offset, old_len as u64)
            || (self.preferred(Some(expect)) && !old.preferred(Some(expect)))
    }

    fn header_len(self) -> usize {
        if self.part.is_some() {
            HEADER
        } else {
            V2_HEADER
        }
    }
}
/// Writes waiting for the writer; more are dropped, the cache is best effort.
const QUEUED_WRITES: usize = 64;
/// Offers and optional upgrades share one limit. Corrections to misplaced
/// bytes still wait for the writer and charge the same counter.
const QUEUED_WRITE_BYTES: usize = 64_000_000;

#[derive(Clone, Copy)]
pub(super) enum Replacement {
    Misplaced,
    Upgrade,
    Backup,
}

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
    writes: mpsc::Sender<Command>,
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
            p.verified = None;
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
        self.queue(message_id, posted, data, None);
    }

    /// A correctly placed legacy copy may need upgrading on every read.
    /// Only a known placement error justifies waiting beyond the write cap.
    pub(super) fn queue(
        &self,
        message_id: &str,
        posted: Posted,
        data: Bytes,
        replacement: Option<(Expect, Replacement)>,
    ) {
        let correct = matches!(replacement, Some((_, Replacement::Misplaced)));
        let queued = if correct {
            force_reserve_bytes(&self.queued_bytes, data.len())
        } else if let Some(queued) =
            try_reserve_bytes(&self.queued_bytes, data.len(), self.max_queued_bytes)
        {
            queued
        } else {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let write = Write {
            message_id: message_id.into(),
            posted,
            data,
            expect: replacement.map(|(expect, _)| expect),
            backup: matches!(replacement, Some((_, Replacement::Backup))),
            done: None,
            _queued: queued,
        };
        match self.writes.try_send(Command::Store(write)) {
            Err(mpsc::error::TrySendError::Full(write)) if correct => {
                let writes = self.writes.clone();
                tokio::spawn(async move { writes.send(write).await.ok() });
            }
            Err(_) => {
                self.skipped.fetch_add(1, Ordering::Relaxed);
            }
            Ok(()) => {}
        }
    }

    /// Wait for earlier offers, including a conflicting header that has not
    /// reached the index yet. A check never competes with a rename.
    pub(super) async fn check(
        &self,
        id: &str,
        range: Expect,
        digest: [u8; 32],
    ) -> Result<(), infinidysk_nntp::Error> {
        let (done, result) = tokio::sync::oneshot::channel();
        self.writes
            .send(Command::Check {
                id: id.into(),
                range,
                digest,
                done,
            })
            .await
            .map_err(|_| infinidysk_nntp::Error::Unavailable)?;
        result
            .await
            .map_err(|_| infinidysk_nntp::Error::Unavailable)?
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
                    pin.verified = None;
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
    // A v2 copy promoted from memory still has no observed part header.
    let version = if posted.part.is_some() { VERSION } else { 2 };
    let mut file = Vec::with_capacity(posted.header_len() + message_id.len() + data.len());
    file.extend_from_slice(MAGIC);
    file.extend_from_slice(&version.to_le_bytes());
    file.extend_from_slice(&id_len.to_le_bytes());
    file.extend_from_slice(&data_len.to_le_bytes());
    file.extend_from_slice(&[0; 4]);
    file.extend_from_slice(&posted.offset.to_le_bytes());
    file.extend_from_slice(&posted.announced.to_le_bytes());
    if let Some(part) = posted.part {
        file.extend_from_slice(&part.to_le_bytes());
    }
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
        part: header.get(V2_HEADER..HEADER).map(|bytes| {
            let mut raw = [0; 4];
            raw.copy_from_slice(bytes);
            u32::from_le_bytes(raw)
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
    let header_len = match version {
        VERSION => HEADER,
        2 => V2_HEADER,
        _ => return Err(Unreadable::Version(version)),
    };
    let (header, rest) = file
        .split_at_checked(header_len)
        .ok_or(Damaged("truncated"))?;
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
    Ok((Bytes::from(file).slice(header_len + id_len..), posted))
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
    /// Only a checked replacement or a pin can overwrite a cached copy.
    expect: Option<Expect>,
    backup: bool,
    done: Option<tokio::sync::oneshot::Sender<Result<(), PinError>>>,
    _queued: QueuedBytes,
}

enum Command {
    Store(Write),
    Check {
        id: Arc<str>,
        range: Expect,
        digest: [u8; 32],
        done: tokio::sync::oneshot::Sender<Result<(), infinidysk_nntp::Error>>,
    },
}

async fn write_behind(disk: Weak<Disk>, mut queue: mpsc::Receiver<Command>) {
    while let Some(command) = queue.recv().await {
        let Some(disk) = disk.upgrade() else { return };
        let mut write = match command {
            Command::Store(write) => write,
            Command::Check {
                id,
                range,
                digest,
                done,
            } => {
                let _ = done.send(disk.check_copy(id, range, digest).await);
                continue;
            }
        };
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
    async fn check_copy(
        self: Arc<Self>,
        id: Arc<str>,
        range: Expect,
        digest: [u8; 32],
    ) -> Result<(), infinidysk_nntp::Error> {
        let key = key(&id);
        let changes = Arc::clone(&self.changes).lock_owned().await;
        if self.lock().entry(key).is_none() && !self.indexing.load(Ordering::Acquire) {
            return Ok(());
        }
        let checked = tokio::task::spawn_blocking(move || {
            use std::io::Read as _;
            let _changes = changes;
            let path = self.path(key);
            let limit = (HEADER + id.len() + infinidysk_nntp::MAX_DECODED_LEN) as u64;
            let mut file = Vec::new();
            std::fs::File::open(&path)?
                .take(limit + 1)
                .read_to_end(&mut file)?;
            if let Ok((data, posted)) = decode(file, &id)
                && range.admits(posted.offset, data.len() as u64)
                && <[u8; 32]>::from(Sha256::digest(&data)) != digest
            {
                // Leave the entry indexed on failure so a retry checks it again.
                // A disproved pin keeps its reservation and needs a refill.
                std::fs::remove_file(path)?;
                self.lock().remove(key);
                self.damage.fetch_add(1, Ordering::Release);
            }
            Ok::<_, io::Error>(())
        })
        .await
        .map_err(|_| infinidysk_nntp::Error::Unavailable)?;
        match checked {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result.map_err(infinidysk_nntp::Error::Io),
        }
    }

    /// The writer owns the operation through rename, even if the pin is cancelled.
    async fn store(&self, write: &Write, mut pin: bool) -> Result<(), PinError> {
        let key = key(&write.message_id);
        let _change = self.changes.lock().await;
        if self.restoring.load(Ordering::Acquire) {
            return Err(PinError::Indexing);
        }
        // An earlier write can land while a backup is queued. Keep the
        // first placed copy unless this one improves its part number.
        if !pin
            && let Some(expect) = write
                .expect
                .filter(|e| write.backup || e.offset.is_none() || e.conflicts(write.posted.part))
            // During the scan an absent index entry tells us nothing.
            // Afterwards, recheck can forget an unreadable file for replacement.
            && (self.indexing.load(Ordering::Acquire) || self.lock().entry(key).is_some())
        {
            match tokio::fs::read(self.path(key)).await {
                Ok(file) => {
                    if let Ok((data, posted)) = decode(file, &write.message_id)
                        && !write
                            .posted
                            .improves(write.data.len(), posted, data.len(), expect)
                    {
                        return Ok(());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(PinError::Unavailable),
            }
        }
        let bytes = (write.posted.header_len() + write.message_id.len() + write.data.len()) as u64;
        let mut extra = 0;
        let (held, committed, ordinary) = {
            let index = self.lock();
            if let Some(p) = index.pins.get(&key) {
                let mut required = p.required();
                if !pin {
                    // A verified unnumbered pin can benefit from a numbered
                    // playback search. The owners' requirements always win.
                    let playback = write.expect.ok_or(PinError::Conflict)?;
                    required.number = required.number.or(playback.number);
                    if !write.posted.preferred(Some(required))
                        || p.verified.is_none_or(|old| old.preferred(Some(required)))
                    {
                        return Err(PinError::Conflict);
                    }
                    pin = true;
                }
                if !required.admits(write.posted.offset, write.data.len() as u64) {
                    return Err(PinError::Placement(required));
                }
                if let Some(old) = p.verified
                    && (old.preferred(Some(required)) || !write.posted.preferred(Some(required)))
                {
                    return Ok(());
                }
                if !write.posted.preferred(Some(required)) && write.expect != Some(required) {
                    return Err(PinError::Placement(required));
                }
                // The changes lock excludes other reservations until insert
                // charges the extra bytes. A failed upgrade costs nothing.
                if bytes > p.bytes {
                    extra = bytes - p.bytes;
                    index.check_room(
                        self.max_bytes.load(Ordering::Relaxed),
                        free_space(&self.dir).ok_or(PinError::Unavailable)?,
                        extra,
                        extra,
                    )?;
                }
            } else if pin {
                return Err(PinError::Conflict);
            } else if write.expect.is_none() && index.entries.contains_key(&key) {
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
            // pin only needs room beyond its existing reservation.
            let incoming = if pin { extra } else { bytes };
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
                p.verified = pin.then_some(write.posted);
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
            part: Some(3),
        }
    }

    #[test]
    fn legacy_copies_are_fallbacks_only_for_numbered_reads() {
        let mut file = encode("a@b", posted(7, 4), b"body").unwrap();
        file[4..6].copy_from_slice(&2_u16.to_le_bytes());
        file.drain(V2_HEADER..HEADER);
        let crc = checksum(&file);
        file[12..16].copy_from_slice(&crc.to_le_bytes());
        let (data, legacy) = decode(file.clone(), "a@b").unwrap();
        assert_eq!(encode("a@b", legacy, &data).unwrap(), file);
        let plain = infinidysk_nntp::Expect::exact(7, 4);
        let numbered = plain.with_number(std::num::NonZeroU32::new(3));
        assert_eq!(data, "body");
        assert!(legacy.preferred(Some(plain)));
        assert!(!legacy.preferred(Some(numbered)));
        assert!(
            Posted {
                part: Some(0),
                ..legacy
            }
            .preferred(Some(numbered))
        );
    }

    #[test]
    fn files_round_trip_and_reject_damage() {
        let file = encode("a@b", posted(7, 4), b"body").unwrap();
        assert_eq!(
            decode(file.clone(), "a@b").ok(),
            Some((Bytes::from_static(b"body"), posted(7, 4)))
        );
        let reason = |file: Vec<u8>, id| decode(file, id).unwrap_err().to_string();
        for (at, what) in [
            (16, "posted offset"),
            (24, "announced length"),
            (32, "part"),
        ] {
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
        assert_eq!(old.to_string(), "format version 1, not 3");
        assert!(old.expected(), "an upgrade leaves files of the old version");
        // Version 1 had a 16-byte header, so its smallest files are shorter than ours.
        let mut small = b"IDSC".to_vec();
        small.extend_from_slice(&1_u16.to_le_bytes());
        small.extend_from_slice(&[0; 10]);
        small.extend_from_slice(b"a@b");
        assert!(small.len() < HEADER);
        let small = decode(small, "a@b").unwrap_err();
        assert_eq!(small.to_string(), "format version 1, not 3");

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
    async fn a_relaxed_hedge_only_upgrades_the_same_range_in_both_caches() {
        use crate::{Cache, CacheConfig, DiskConfig};
        use infinidysk_nntp::Body;

        let dir = std::env::temp_dir().join(format!("infinidysk-hedge-{}", std::process::id()));
        let cache = Cache::new(true, 1 << 20);
        cache
            .configure(&CacheConfig {
                memory_enabled: true,
                memory_bytes: 1 << 20,
                disk: Some(DiskConfig {
                    dir: dir.clone(),
                    max_bytes: 1 << 30,
                    max_age: Duration::from_secs(3600),
                }),
            })
            .await;
        let disk = Disk::open(dir.clone(), 1 << 30, 3600).await.unwrap();
        until(|| !disk.stats().indexing).await;
        let body = |part, offset, data: &'static str| Body {
            data: data.into(),
            offset,
            part: Some(part),
            total: Some(5),
            file_size: 20,
            announced: data.len() as u64,
        };
        let relaxed = Expect::exact(8, 4)
            .with_number(std::num::NonZeroU32::new(3))
            .as_posted();
        for (id, part, offset, data, wanted, expected) in [
            ("upgrade", 4, 4, "good", 3, "good"),
            ("equal", 3, 4, "late", 3, "held"),
            ("moved", 4, 0, "late", 4, "held"),
            ("short", 4, 4, "bad", 4, "held"),
        ] {
            cache.insert(id, &body(part, 4, "held"));
            cache.keep_hedge(id, &body(3, offset, data), relaxed);
            until(|| disk.queued_bytes.load(Ordering::Relaxed) == 0).await;
            let exact = Expect::exact(4, 4).with_number(std::num::NonZeroU32::new(wanted));
            assert!(cache.has_memory_hit(id, Some(exact)), "{id}");
            assert_eq!(disk.get(id, None).await.unwrap().0, expected, "{id}");
        }
        std::fs::remove_dir_all(dir).unwrap();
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
        disk.queue(
            "a@b",
            posted(0, 5),
            Bytes::from_static(b"right"),
            Some((Expect::exact(0, 5), Replacement::Misplaced)),
        );
        assert!(written("a@b").await);

        // An offer queued before a replacement is overwritten; one after it is dropped.
        disk.offer("c@d", posted(5, 5), Bytes::from_static(b"wrong"));
        disk.queue(
            "c@d",
            posted(0, 5),
            Bytes::from_static(b"right"),
            Some((Expect::exact(0, 5), Replacement::Misplaced)),
        );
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

        // Explicit pin writes await the writer and charge the counter so offers back off.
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
        until(|| !disk.stats().indexing).await;
        disk.offer("correct@cap", posted(4, 4), Bytes::from_static(b"miss"));
        until(|| disk.stats().items == 1 && disk.queued_bytes.load(Ordering::Relaxed) == 0).await;
        // Hold the full byte budget so offers must be skipped even while channel slots are free.
        let hold = force_reserve_bytes(&disk.queued_bytes, QUEUED_WRITE_BYTES);
        disk.offer(
            "over@cap",
            posted(0, 16),
            Bytes::from_static(b"0123456789abcdef"),
        );
        disk.queue(
            "over@cap",
            posted(0, 4),
            Bytes::from_static(b"body"),
            Some((Expect::exact(0, 4), Replacement::Upgrade)),
        );
        assert_eq!(disk.stats().skipped, 2);
        assert_eq!(
            disk.queued_bytes.load(Ordering::Relaxed),
            QUEUED_WRITE_BYTES
        );

        let fix = Some((
            Expect::exact(0, 4).with_number(std::num::NonZeroU32::new(4)),
            Replacement::Misplaced,
        ));
        // A second late fallback must not replace the corrected article.
        for bytes in [b"body", b"late"] {
            disk.queue("correct@cap", posted(0, 4), Bytes::from_static(bytes), fix);
            until(|| disk.queued_bytes.load(Ordering::Relaxed) == QUEUED_WRITE_BYTES).await;
            assert_eq!(disk.get("correct@cap", None).await.unwrap().0, "body");
        }
        assert_eq!(disk.stats().skipped, 2);
        drop(hold);
        assert_eq!(disk.queued_bytes.load(Ordering::Relaxed), 0);
        disk.offer("under@cap", posted(0, 4), Bytes::from_static(b"body"));
        until(|| disk.stats().items == 2 && disk.queued_bytes.load(Ordering::Relaxed) == 0).await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}
