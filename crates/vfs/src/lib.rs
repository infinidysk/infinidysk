//! The tree served by `WebDAV` and FUSE alike:
//!
//! - `/content/<category>/<job>/…`: imported files.
//! - `/.ids/a/b/c/d/e/<id>`: every file by id, sharded by the id's first five hex digits.
//! - `/completed-symlinks/<category>/<job>/…`: completed downloads, each file a link to
//!   its `/.ids` path under the mount directory.
//! - `/nzbs/<category>/<file>`: queued NZBs.
//! - `/README`.

mod fence;
mod hide;
mod hosted;
mod live;
mod reader;
mod scope;
mod session;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::hash::RandomState;
use std::io::Cursor;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use infinidysk_core::{
    BlobId, FileMeta, FilePart, ItemId, ItemKind, Par2Proof, Segment, Segments, Slice, blob,
};
use infinidysk_db::{Db, HealthState, Item, QueueEntry};
use infinidysk_debrid::ReadMode;
use infinidysk_nntp::Client;
use infinidysk_stream::{Budget, Cache, Fault, Gaps};
use uuid::Uuid;

pub use fence::{
    ArmedWrites, Publication, ReadFence, ReadLease, ReadVersion, RetiredWrites, WriteLease, Writers,
};
pub use hosted::{Hosted, Revocations, Revoked, fault_kind, file_ref};
pub use reader::{PartsReader, PinLayout, ReadAhead, Reader};
pub use session::{
    Delivery, FuseOp, FuseOps, Handle, OpInFlight, Origin, PendingOp, PendingRead, ReadStage,
    Request, Session, Sessions, Tracing,
};

/// What the kernel applied to the FUSE mount, read back after tuning; `None` where
/// unreadable.
#[derive(Clone, Debug, Default)]
pub struct Kernel {
    /// The connection's FUSE control directory.
    pub connection: Option<std::path::PathBuf>,
    pub read_ahead_kb: Option<u64>,
    /// Requests the kernel keeps in flight before it queues the rest.
    pub max_background: Option<u32>,
    pub congestion_threshold: Option<u32>,
}

impl Kernel {
    /// Requests the kernel holds that are not answered yet, queued or in our hands.
    #[must_use]
    pub fn waiting(&self) -> Option<u64> {
        let dir = self.connection.as_ref()?;
        std::fs::read_to_string(dir.join("waiting"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Db(#[from] infinidysk_db::Error),
    #[error("stored blob is unreadable")]
    Blob(#[from] blob::Error),
    #[error("stored data is invalid: {0}")]
    Corrupt(&'static str),
    /// A debrid account or its file host does not serve a hosted file. The file stays.
    #[error(transparent)]
    Hosted(#[from] infinidysk_debrid::Error),
    #[error("server is shutting down")]
    ShuttingDown,
}

/// Hex digits of the id prefix that shard `/.ids`.
const SHARD_DEPTH: usize = 5;
const HEX: &[u8; 16] = b"0123456789abcdef";
const README: &str = "\
content             imported files, by category and download
completed-symlinks  completed downloads; each file links to its .ids path
.ids                every file by id
nzbs                queued NZBs, by category
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Root,
    Readme,
    /// `/content` or anything under it.
    Item(Item),
    /// `/.ids` (empty prefix) or one of its shard directories.
    Shard(String),
    /// A file under `/.ids`, named by its id.
    IdFile(Item),
    Nzbs,
    NzbCategory(String),
    Nzb(QueueEntry),
    /// `/completed-symlinks` (`None`) or a directory under it mirroring `/content`.
    Links(Option<Item>),
    /// A file under `/completed-symlinks`, pointing at `target`.
    Link {
        item: Item,
        target: String,
    },
    /// Synthetic intermediate directory resolved only by `lookup` for imported `legacy_paths`.
    LegacyDir(String),
    /// A file resolved by `lookup` through imported `legacy_paths`.
    LegacyFile(Item),
}

/// High bit set on a compatibility use counter while retirement is committing or done;
/// hit admission refuses when set so no use can slip past an automatic retirement check.
const RETIRED_BIT: u64 = 1 << 63;

fn admit_legacy_use(counter: &AtomicU64) -> bool {
    counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            (v & RETIRED_BIT == 0 && v < RETIRED_BIT - 1).then_some(v + 1)
        })
        .is_ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Symlink,
}

impl Node {
    pub fn name(&self) -> String {
        match self {
            Self::Root => String::new(),
            Self::Readme => "README".to_owned(),
            Self::Item(item)
            | Self::Links(Some(item))
            | Self::Link { item, .. }
            | Self::LegacyFile(item) => item.name.clone(),
            Self::LegacyDir(name) => name.clone(),
            Self::Shard(prefix) if prefix.is_empty() => ".ids".to_owned(),
            Self::Shard(prefix) => prefix[prefix.len() - 1..].to_owned(),
            Self::IdFile(item) => item.id.to_string(),
            Self::Nzbs => "nzbs".to_owned(),
            Self::NzbCategory(category) => category.clone(),
            Self::Nzb(entry) => entry.file_name.clone(),
            Self::Links(None) => "completed-symlinks".to_owned(),
        }
    }

    pub fn kind(&self) -> Kind {
        match self {
            Self::Item(item) | Self::Links(Some(item)) if item.kind == ItemKind::Directory => {
                Kind::Dir
            }
            Self::Root
            | Self::Shard(_)
            | Self::Nzbs
            | Self::NzbCategory(_)
            | Self::Links(_)
            | Self::LegacyDir(_) => Kind::Dir,
            Self::Link { .. } => Kind::Symlink,
            Self::Readme | Self::Item(_) | Self::IdFile(_) | Self::Nzb(_) | Self::LegacyFile(_) => {
                Kind::File
            }
        }
    }

    /// Bytes a read returns; a link's size is its target's length.
    pub fn size(&self) -> u64 {
        match self {
            Self::Readme => README.len() as u64,
            Self::Item(item) | Self::IdFile(item) | Self::LegacyFile(item) => {
                item.size.unwrap_or(0)
            }
            Self::Nzb(entry) => entry.nzb_size,
            Self::Link { target, .. } => target.len() as u64,
            _ => 0,
        }
    }

    /// Unix milliseconds, whole seconds; entries without a date of their own get a fixed one.
    pub fn modified(&self) -> i64 {
        let at = match self {
            Self::Item(item)
            | Self::IdFile(item)
            | Self::LegacyFile(item)
            | Self::Links(Some(item))
            | Self::Link { item, .. } => item.created_at,
            Self::Nzb(entry) => entry.created_at,
            _ => 0,
        };
        // Matches WebDAV dates and C#/rclone mounts, so exact-mtime scanners see no change.
        if at > 0 {
            at - at % 1000
        } else {
            FIXED_MODIFIED
        }
    }
}

/// 2000-01-01 UTC. Constant so media servers never see fixed folders as changed.
const FIXED_MODIFIED: i64 = 946_684_800_000;

/// Told which segment (flat index across parts) of which file playback zero-filled.
/// The version is `None` for a read no repair publication coordinates.
pub type FaultReport = Arc<dyn Fn(ItemId, Option<ReadVersion>, usize, Fault) + Send + Sync>;
type GapEntries = Arc<Mutex<HashMap<ItemId, (Option<ReadVersion>, Arc<Gaps>)>>>;

struct Opening {
    generation: i64,
    /// The item the repair context came from, refreshed when the node had no NZB link.
    item: Item,
    meta: Arc<FileMeta>,
    source: Option<(BlobId, i64)>,
    /// `None` when no repair can publish or be served.
    version: Option<ReadVersion>,
    _lease: Option<ReadLease>,
}

struct LegacyPaths {
    uses: Arc<AtomicU64>,
    aliases: LegacyAliases,
    dirs: Mutex<Option<(u64, Arc<HashSet<String>>)>>,
    refresh: tokio::sync::Mutex<()>,
}

/// Folders at the root of an imported app that showed what another one held, by the same
/// names. `legacy_paths` holds only the paths below `folder`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegacyAliases {
    pub folder: String,
    pub names: Vec<String>,
}

impl LegacyAliases {
    /// `parts` below the folder that `legacy_paths` knows, when they begin with an alias.
    fn resolve(&self, parts: &[&str]) -> Option<String> {
        let (top, rest) = parts.split_first()?;
        let known = self.names.iter().any(|name| name == top);
        known.then(|| [&[self.folder.as_str()], rest].concat().join("/"))
    }
}

pub struct Vfs {
    db: Db,
    client: Arc<Client>,
    budget: Budget,
    cache: Option<Arc<Cache>>,
    report: Option<FaultReport>,
    fences: fence::Fences,
    /// Whether a repair worker may publish while files are open; set before serving.
    publisher: bool,
    /// Snapshot the size and policy together once per open.
    read_ahead: Mutex<ReadAhead>,
    /// Damage caps for gap-tolerant media; off, every file stops at its 3rd fill in a row.
    gap_tolerance: AtomicBool,
    /// Holes of recently read files, shared by all their readers.
    gaps: GapEntries,
    /// Where the tree is mounted for the apps that follow links; link targets start here.
    mount_dir: String,
    sessions: Arc<Sessions>,
    /// Decoded metadata by blob and [`Db::blob_epoch`], so reopening a file skips
    /// fetching and decoding it.
    metas: Metas,
    deleted: Arc<hide::Deleted>,
    /// Installed at startup when file manager deletes are enabled.
    remover: OnceLock<Remover>,
    /// Flagged `lookup`-only fallback for imported `legacy_paths`, cleared once retired.
    legacy_paths: RwLock<Option<Arc<LegacyPaths>>>,
    /// The debrid accounts that serve hosted files.
    hosted: Option<hosted::Source>,
}

/// Deletes a download a client asked to delete, after [`Vfs::remove`]'s own checks: the
/// item, whether a folder delete is recursive (`WebDAV`: true, FUSE `rmdir`: false), the
/// delivery path, and the client (user agent/address or process/ids).
pub type Remover = Box<
    dyn Fn(
            Item,
            bool,
            Delivery,
            String,
        ) -> Pin<Box<dyn Future<Output = Result<Removal, Error>> + Send>>
        + Send
        + Sync,
>;

/// What [`Vfs::remove`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removal {
    Removed,
    NotFound,
    /// Client deletes are off: the tree is read-only.
    ReadOnly,
    /// Deleting this item is not allowed; the reason is for the log.
    Refused(&'static str),
    /// A non-recursive delete (`rmdir`) targeted a folder that still holds entries.
    NotEmpty,
    /// Which categories the Arrs use is not known yet; try again later.
    NotReady,
    /// A reader has the item, or a file below it, open.
    Busy,
}

/// Default decoded metadata cache cap (64 MB, `Balanced` preset).
const DEFAULT_META_CACHE_BYTES: u64 = 64_000_000;
/// Fixed overhead per cached `FileMeta` entry (`Arc`, struct headers, cache node).
const META_BASE_BYTES: u64 = 256;
/// Allocator header and alignment overhead per non-empty heap-allocated string or vector.
const HEAP_ALLOC_OVERHEAD: u64 = 16;

/// One shard: each shard caps its entries at its share of the capacity, and one large
/// file's metadata is several MB. Opens are too rare to contend on it.
type Metas = quick_cache::sync::Cache<
    (BlobId, u64),
    (i64, Arc<FileMeta>),
    BySegments,
    RandomState,
    quick_cache::sync::DefaultLifecycle<(BlobId, u64), (i64, Arc<FileMeta>)>,
>;

#[derive(Clone)]
struct BySegments;

impl quick_cache::Weighter<(BlobId, u64), (i64, Arc<FileMeta>)> for BySegments {
    fn weight(&self, _: &(BlobId, u64), (_, meta): &(i64, Arc<FileMeta>)) -> u64 {
        meta_weight(meta)
    }
}

/// Deterministic heap-byte estimate for a decoded [`FileMeta`].
fn meta_weight(meta: &FileMeta) -> u64 {
    let body = match meta {
        FileMeta::Nzb(f) => {
            segments_weight(&f.segments).saturating_add(proof_weight(f.proof.as_ref()))
        }
        FileMeta::Multipart(f) => parts_weight(&f.parts),
        FileMeta::Sliced(f) => {
            let slices = (f.slices.len() as u64).saturating_mul(size_of::<Slice>() as u64);
            let parts = f
                .slices
                .iter()
                .fold(0_u64, |acc, s| acc.saturating_add(parts_weight(&s.parts)));
            slices.saturating_add(parts)
        }
    };
    META_BASE_BYTES.saturating_add(body)
}

fn parts_weight(parts: &[FilePart]) -> u64 {
    let base = (parts.len() as u64).saturating_mul(size_of::<FilePart>() as u64);
    parts.iter().fold(base, |acc, part| {
        acc.saturating_add(segments_weight(&part.segments))
            .saturating_add(proof_weight(part.proof.as_ref()))
    })
}

fn segments_weight(segments: &Segments) -> u64 {
    let items_base = (segments.items.len() as u64).saturating_mul(size_of::<Segment>() as u64);
    let damage = (segments
        .missing
        .len()
        .saturating_add(segments.corrupt.len()) as u64)
        .saturating_mul(size_of::<u32>() as u64);
    segments
        .items
        .iter()
        .fold(items_base.saturating_add(damage), |acc, seg| {
            let id = string_weight(&seg.id);
            let fallbacks = if seg.fallbacks.is_empty() {
                0
            } else {
                let vec_bytes = (seg.fallbacks.len() as u64)
                    .saturating_mul(size_of::<String>() as u64)
                    .saturating_add(HEAP_ALLOC_OVERHEAD);
                seg.fallbacks
                    .iter()
                    .fold(vec_bytes, |sum, fb| sum.saturating_add(string_weight(fb)))
            };
            acc.saturating_add(id).saturating_add(fallbacks)
        })
}

fn string_weight(s: &str) -> u64 {
    if s.is_empty() {
        0
    } else {
        (s.len() as u64).saturating_add(HEAP_ALLOC_OVERHEAD)
    }
}

fn proof_weight(proof: Option<&Par2Proof>) -> u64 {
    let Some(p) = proof else {
        return 0;
    };
    let md5 = (p.slice_md5.len() as u64).saturating_mul(size_of::<[u8; 16]>() as u64);
    let crc = (p.slice_crc32.len() as u64).saturating_mul(size_of::<u32>() as u64);
    let vec_overhead = if p.slice_md5.is_empty() && p.slice_crc32.is_empty() {
        0
    } else {
        HEAP_ALLOC_OVERHEAD * 2
    };
    md5.saturating_add(crc).saturating_add(vec_overhead)
}

/// Decoded file-metadata cache occupancy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MetaCacheStats {
    /// Estimated decoded metadata bytes currently cached.
    pub bytes: u64,
    /// Maximum estimated metadata bytes the cache will hold.
    pub capacity: u64,
    /// Number of cached metadata entries.
    pub items: u64,
}

impl Vfs {
    /// Readers use the given read-ahead policy and share `budget`.
    pub fn new(
        db: Db,
        client: Arc<Client>,
        budget: Budget,
        read_ahead: impl Into<ReadAhead>,
        mount_dir: &str,
    ) -> Self {
        Self {
            db,
            client,
            budget,
            cache: None,
            report: None,
            fences: fence::Fences::default(),
            publisher: false,
            read_ahead: Mutex::new(read_ahead.into()),
            gap_tolerance: AtomicBool::new(true),
            gaps: Arc::default(),
            mount_dir: mount_dir.trim_end_matches('/').to_owned(),
            sessions: Arc::default(),
            metas: Metas::with_options(
                quick_cache::OptionsBuilder::new()
                    .shards(1)
                    .estimated_items_capacity(1024)
                    .weight_capacity(DEFAULT_META_CACHE_BYTES)
                    .build()
                    .expect("both required options are set"),
                BySegments,
                RandomState::new(),
                quick_cache::sync::DefaultLifecycle::default(),
            ),
            deleted: Arc::default(),
            remover: OnceLock::new(),
            legacy_paths: RwLock::new(None),
            hosted: None,
        }
    }

    /// Lets clients delete downloads through [`Self::remove`]. Only the first call has an
    /// effect.
    pub fn set_remover(&self, remover: Remover) {
        // A second remover is ignored; startup sets one at most.
        let _ = self.remover.set(remover);
    }

    /// Whether file managers can request download deletes.
    pub fn can_remove(&self) -> bool {
        self.remover.get().is_some()
    }

    /// Enables or disables the `lookup`-only fallback for imported `legacy_paths`.
    /// When `Some(uses)`, each resolved legacy file increments `uses`.
    pub fn set_legacy_paths(&self, uses: Option<Arc<AtomicU64>>) {
        self.set_aliased_legacy_paths(uses, LegacyAliases::default());
    }

    /// Like [`set_legacy_paths`](Self::set_legacy_paths), and resolves the folders in
    /// `aliases` too. A file found through one counts as a use like any other.
    pub fn set_aliased_legacy_paths(&self, uses: Option<Arc<AtomicU64>>, aliases: LegacyAliases) {
        let state = uses.map(|uses| {
            Arc::new(LegacyPaths {
                uses,
                aliases,
                dirs: Mutex::new(None),
                refresh: tokio::sync::Mutex::new(()),
            })
        });
        *self
            .legacy_paths
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = state;
    }

    /// Whether `lookup`-only resolution of imported `legacy_paths` is active.
    pub fn legacy_paths_enabled(&self) -> bool {
        self.legacy_paths
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// The in-memory usage counter for `lookup`-only `legacy_paths`, when active.
    pub fn legacy_paths_uses(&self) -> Option<Arc<AtomicU64>> {
        self.legacy_paths
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|l| Arc::clone(&l.uses))
    }

    /// Caps the decoded metadata cache at `bytes` (default 64 MB).
    #[must_use]
    pub fn with_meta_cache_bytes(self, bytes: u64) -> Self {
        self.metas.set_capacity(bytes);
        self
    }

    /// Updates the decoded metadata cache capacity live.
    pub fn set_meta_cache_bytes(&self, bytes: u64) {
        self.metas.set_capacity(bytes);
    }

    /// Reuse the importer's decoded metadata for a newly inserted blob (generation
    /// zero). A write since publication makes the old epoch unreachable by opens.
    pub fn cache_import(&self, id: BlobId, epoch: u64, meta: FileMeta) {
        if epoch == self.db.blob_epoch() {
            self.metas.insert((id, epoch), (0, Arc::new(meta)));
        }
    }

    /// Decoded file-metadata cache occupancy.
    #[must_use]
    pub fn meta_cache_stats(&self) -> MetaCacheStats {
        MetaCacheStats {
            bytes: self.metas.weight(),
            capacity: self.metas.capacity(),
            items: self.metas.len() as u64,
        }
    }

    /// Deletes `node` for a client (`WebDAV` `DELETE` or FUSE `unlink`/`rmdir`): a download's
    /// folder or a file in it while nobody reads it. With `recursive = true`, a folder delete
    /// takes everything below it; with `recursive = false`, a non-empty folder answers
    /// [`Removal::NotEmpty`]. The remover decides the rest.
    pub async fn remove(
        &self,
        node: &Node,
        recursive: bool,
        delivery: Delivery,
        client: &str,
    ) -> Result<Removal, Error> {
        let Some(remover) = self.remover.get() else {
            return Ok(Removal::ReadOnly);
        };
        let Node::Item(item) = node else {
            return Ok(Removal::Refused(
                "only downloads under /content can be deleted",
            ));
        };
        // `/content/<category>/<job>/…`: `/content` and its categories stay.
        if item.path.split('/').filter(|p| !p.is_empty()).count() < 3 {
            return Ok(Removal::Refused("categories cannot be deleted"));
        }
        if self
            .sessions
            .open()
            .iter()
            .any(|s| is_at_or_below(&s.path, &item.path))
        {
            return Ok(Removal::Busy);
        }
        remover(item.clone(), recursive, delivery, client.to_owned()).await
    }

    /// Lets [`Self::begin_publication`] replace bytes under open readers.
    #[must_use]
    pub const fn with_repair_publisher(mut self) -> Self {
        self.publisher = true;
        self
    }

    /// Whether reads coordinate with repairs: a publisher exists or stored repairs may
    /// be served. Without either, files open the plain reader.
    pub fn coordinates_repairs(&self) -> bool {
        self.publisher || self.db.may_have_repairs()
    }

    /// Shared read admission for every FUSE path and handle of an item.
    pub fn read_fence(&self, item: ItemId) -> ReadFence {
        self.fences.get(item)
    }

    /// [`Self::read_fence`] when reads coordinate with repairs. No repair changes the bytes
    /// of a hosted file.
    pub fn coordinated_fence(&self, item: &Item) -> Option<ReadFence> {
        (item.kind != ItemKind::TorrentFile && self.coordinates_repairs())
            .then(|| self.fences.get(item.id))
    }

    pub fn uses_database(&self, db: &Db) -> bool {
        self.db.same_owner(db)
    }

    /// Check known refresh conflicts before starting provider reads. The
    /// final publication check also covers newly discovered shared articles.
    pub fn repair_publication_busy(&self, nzb: BlobId) -> bool {
        self.fences.refresh_busy(nzb)
    }

    /// Keep active refreshes visible outside the recent results window.
    pub fn repair_refreshes(&self) -> Vec<BlobId> {
        self.fences.refreshes()
    }

    /// A repair still waiting for the kernel to discard old pages.
    pub fn repair_refresh_pending(&self, nzb: BlobId) -> bool {
        self.fences.refreshing(nzb)
    }

    /// Close admission only for this NZB and globally shared named articles.
    pub fn begin_publication(
        &self,
        nzb: BlobId,
        patches: &[infinidysk_core::repair::Patch],
    ) -> std::io::Result<Publication> {
        if !self.publisher {
            return Err(std::io::Error::other(
                "repair publication needs a VFS built with a repair publisher",
            ));
        }
        self.fences.publish(nzb, patches)
    }

    /// Readers serve and keep segments through `cache`.
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<Cache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Tells `report` about every segment playback could not get.
    #[must_use]
    pub fn with_report(mut self, report: FaultReport) -> Self {
        self.report = Some(report);
        self
    }

    /// Read-ahead for files opened from now on.
    pub fn set_read_ahead(&self, read_ahead: impl Into<ReadAhead>) {
        *self
            .read_ahead
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = read_ahead.into();
    }

    /// Whether gap-tolerant media may play past damage up to the health caps.
    pub fn set_gap_tolerance(&self, on: bool) {
        self.gap_tolerance.store(on, Ordering::Relaxed);
    }

    /// Decoded bytes all readers may hold together.
    pub const fn budget(&self) -> &Budget {
        &self.budget
    }

    pub const fn db(&self) -> &Db {
        &self.db
    }

    /// Native aliases and active readers retain their source/article identities.
    pub fn repair_pins(
        &self,
    ) -> (
        std::collections::BTreeSet<BlobId>,
        std::collections::BTreeSet<String>,
    ) {
        let gaps = self
            .gaps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.fences.repair_pins(|item| gaps.contains_key(&item))
    }

    /// Item files open now, and traced reads.
    pub const fn sessions(&self) -> &Arc<Sessions> {
        &self.sessions
    }

    /// The node at `path` (`/`-separated, decoded; leading and repeated `/` ignored).
    pub async fn lookup(&self, path: &str) -> Result<Option<Node>, Error> {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        if parts
            .iter()
            .any(|p| *p == "." || *p == ".." || p.contains('\0'))
        {
            return Ok(None);
        }
        let Some((top, rest)) = parts.split_first() else {
            return Ok(Some(Node::Root));
        };
        match *top {
            "README" => Ok(rest.is_empty().then_some(Node::Readme)),
            "content" => Ok(self
                .db
                .item_by_path(&content_path(rest))
                .await?
                .filter(visible)
                .map(Node::Item)),
            ".ids" => self.lookup_id(rest).await,
            "nzbs" => self.lookup_nzb(rest).await,
            "completed-symlinks" => self.lookup_link(rest).await,
            _ => self.lookup_legacy(&parts).await,
        }
    }

    /// Resolves a file from `legacy_paths` for the flagged `/api/files/stream` endpoint
    /// without requiring `legacy_paths` VFS lookup or incrementing its symlink counter.
    pub async fn lookup_legacy_stream(&self, path: &str) -> Result<Option<Node>, Error> {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty()
            || parts
                .iter()
                .any(|p| *p == "." || *p == ".." || p.contains('\0'))
        {
            return Ok(None);
        }
        let vpath = parts.join("/");
        Ok(self.legacy_file_item(&vpath).await?.map(Node::LegacyFile))
    }

    async fn lookup_legacy(&self, parts: &[&str]) -> Result<Option<Node>, Error> {
        let Some(legacy) = self
            .legacy_paths
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return Ok(None);
        };
        let Some(&name) = parts.last() else {
            return Ok(None);
        };
        for vpath in std::iter::once(parts.join("/")).chain(legacy.aliases.resolve(parts)) {
            if let Some(item) = self.legacy_file_item(&vpath).await? {
                let admitted = admit_legacy_use(&legacy.uses);
                return Ok(admitted.then_some(Node::LegacyFile(item)));
            }
            if self.legacy_dir_exists(&legacy, &vpath).await? {
                let retired = legacy.uses.load(Ordering::Acquire) & RETIRED_BIT != 0;
                return Ok((!retired).then(|| Node::LegacyDir(name.to_owned())));
            }
        }
        Ok(None)
    }

    async fn legacy_file_item(&self, vpath: &str) -> Result<Option<Item>, Error> {
        let Some(id) = self.db.legacy_path(vpath).await? else {
            return Ok(None);
        };
        Ok(self
            .db
            .item(id)
            .await?
            .filter(|i| i.kind != ItemKind::Directory && visible(i)))
    }

    async fn legacy_dir_exists(&self, legacy: &LegacyPaths, vpath: &str) -> Result<bool, Error> {
        let epoch = self.db.legacy_epoch();
        {
            let cached = legacy
                .dirs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((cached_epoch, dirs)) = cached.as_ref()
                && *cached_epoch == epoch
            {
                return Ok(dirs.contains(vpath));
            }
        }
        let refresh = legacy.refresh.lock().await;
        let epoch = self.db.legacy_epoch();
        {
            let cached = legacy
                .dirs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((cached_epoch, dirs)) = cached.as_ref()
                && *cached_epoch == epoch
            {
                return Ok(dirs.contains(vpath));
            }
        }
        let paths = self.db.legacy_paths().await?;
        let mut dirs = HashSet::new();
        for path in paths {
            let mut cur = path.as_str();
            while let Some((parent, _)) = cur.rsplit_once('/') {
                if parent.is_empty() || !dirs.insert(parent.to_owned()) {
                    break;
                }
                cur = parent;
            }
        }
        let found = dirs.contains(vpath);
        *legacy
            .dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((epoch, Arc::new(dirs)));
        drop(refresh);
        Ok(found)
    }

    async fn lookup_id(&self, rest: &[&str]) -> Result<Option<Node>, Error> {
        let (shards, file) = rest.split_at(rest.len().min(SHARD_DEPTH));
        let mut prefix = String::with_capacity(SHARD_DEPTH);
        for shard in shards {
            match shard.as_bytes() {
                [c] if HEX.contains(c) => prefix.push(char::from(*c)),
                _ => return Ok(None),
            }
        }
        let [name] = file else {
            return Ok(file.is_empty().then_some(Node::Shard(prefix)));
        };
        let Ok(id) = name.parse::<ItemId>() else {
            return Ok(None);
        };
        if *name != id.to_string() || !name.starts_with(&prefix) {
            return Ok(None);
        }
        Ok(self
            .db
            .item(id)
            .await?
            .filter(|i| i.kind != ItemKind::Directory && visible(i))
            .map(Node::IdFile))
    }

    async fn lookup_nzb(&self, rest: &[&str]) -> Result<Option<Node>, Error> {
        let (category, file) = match rest {
            [] => return Ok(Some(Node::Nzbs)),
            [category] => (*category, None),
            [category, file] => (*category, Some(*file)),
            _ => return Ok(None),
        };
        let queue = self.db.queue().await?;
        let mut entries = queue.into_iter().filter(|e| e.category == category);
        Ok(match file {
            None => entries
                .next()
                .map(|_| Node::NzbCategory(category.to_owned())),
            Some(file) => entries.find(|e| e.file_name == file).map(Node::Nzb),
        })
    }

    async fn lookup_link(&self, rest: &[&str]) -> Result<Option<Node>, Error> {
        if rest.is_empty() {
            return Ok(Some(Node::Links(None)));
        }
        let now = Instant::now();
        if (2..=rest.len()).any(|n| self.deleted.hides(&content_path(&rest[..n]), now)) {
            return Ok(None);
        }
        let Some(item) = self
            .db
            .item_by_path(&content_path(rest))
            .await?
            .filter(visible)
        else {
            return Ok(None);
        };
        let job = match rest.len() {
            1 => None,
            2 => Some(item.id),
            _ => self
                .db
                .item_by_path(&content_path(&rest[..2]))
                .await?
                .map(|i| i.id),
        };
        if let Some(job) = job
            && !self.db.is_completed_dir(job).await?
        {
            return Ok(None);
        }
        Ok(match (rest.len(), item.kind) {
            (_, ItemKind::Directory) => Some(Node::Links(Some(item))),
            (1 | 2, _) => None,
            _ => Some(self.link(item)),
        })
    }

    /// Accepts an app deleting a download's links or folders under
    /// `/completed-symlinks/<category>/` after it imported them: hides `node` until the
    /// download's history row goes. `false` for anything else, which stays read-only.
    pub async fn delete_link(&self, node: &Node) -> bool {
        let (Node::Links(Some(item)) | Node::Link { item, .. }) = node else {
            return false;
        };
        if item.parent == Some(ItemId::CONTENT) {
            return false;
        }
        // Without the job the entry still hides, while it is asked for.
        let job = match self.db.job_at(hide::job_dir(&item.path)).await {
            Ok(job) => job.map(|(id, _)| id),
            Err(e) => {
                tracing::warn!(
                    reason = %e,
                    "could not look up the download of a deleted completed link; \
                     it shows again once apps stop asking for it"
                );
                None
            }
        };
        hide::hide(&self.deleted, &self.db, &item.path, job);
        true
    }

    fn link(&self, item: Item) -> Node {
        let target = self.id_link(item.id);
        Node::Link { item, target }
    }

    /// Where a file's `/.ids` entry is under the mount directory; links point here.
    pub fn id_link(&self, id: ItemId) -> String {
        format!("{}/{}", self.mount_dir, id.ids_path())
    }

    /// Children of a directory, in listing order; empty for files.
    pub async fn list(&self, node: &Node) -> Result<Vec<Node>, Error> {
        Ok(match node {
            Node::Root => {
                let content = self
                    .db
                    .item(ItemId::CONTENT)
                    .await?
                    .ok_or(Error::Corrupt("/content is missing"))?;
                vec![
                    Node::Shard(String::new()),
                    Node::Readme,
                    Node::Links(None),
                    Node::Item(content),
                    Node::Nzbs,
                ]
            }
            Node::Item(item) if item.kind == ItemKind::Directory => self
                .db
                .children(item.id)
                .await?
                .into_iter()
                .filter(visible)
                .map(Node::Item)
                .collect(),
            Node::Shard(prefix) if prefix.len() < SHARD_DEPTH => HEX
                .iter()
                .map(|c| Node::Shard(format!("{prefix}{}", char::from(*c))))
                .collect(),
            Node::Shard(prefix) => {
                let (start, end) = id_range(prefix)?;
                self.db
                    .files_in_id_range(start, end)
                    .await?
                    .into_iter()
                    .filter(visible)
                    .map(Node::IdFile)
                    .collect()
            }
            Node::Nzbs => {
                let mut categories: Vec<String> = self
                    .db
                    .queue()
                    .await?
                    .into_iter()
                    .map(|e| e.category)
                    .filter(|c| !c.is_empty() && !c.contains('/'))
                    .collect();
                categories.sort_unstable();
                categories.dedup();
                categories.into_iter().map(Node::NzbCategory).collect()
            }
            Node::NzbCategory(category) => {
                let mut entries: Vec<QueueEntry> = self
                    .db
                    .queue()
                    .await?
                    .into_iter()
                    .filter(|e| &e.category == category && !e.file_name.contains('/'))
                    .collect();
                entries.sort_by(|a, b| a.file_name.cmp(&b.file_name));
                entries.into_iter().map(Node::Nzb).collect()
            }
            Node::Links(None) => self
                .db
                .children(ItemId::CONTENT)
                .await?
                .into_iter()
                .filter(|i| i.kind == ItemKind::Directory)
                .map(|i| Node::Links(Some(i)))
                .collect(),
            Node::Links(Some(dir)) if dir.parent == Some(ItemId::CONTENT) => self
                .db
                .completed_dirs(dir.id)
                .await?
                .into_iter()
                .filter(|i| !self.deleted.hides(&i.path, Instant::now()))
                .map(|i| Node::Links(Some(i)))
                .collect(),
            Node::Links(Some(dir)) => self
                .db
                .children(dir.id)
                .await?
                .into_iter()
                .filter(|i| visible(i) && !self.deleted.hides(&i.path, Instant::now()))
                .map(|i| match i.kind {
                    ItemKind::Directory => Node::Links(Some(i)),
                    _ => self.link(i),
                })
                .collect(),
            _ => Vec::new(),
        })
    }

    /// A reader over a file's bytes; `None` for directories. Item files are listed in
    /// [`sessions`](Self::sessions) while open.
    pub async fn open(&self, node: &Node, origin: Origin) -> Result<Option<Handle>, Error> {
        let memory =
            |bytes: Vec<u8>| Ok(Some(Handle::new(Reader::Memory(Cursor::new(bytes)), None)));
        match node {
            Node::Readme => memory(README.as_bytes().to_vec()),
            Node::Link { target, .. } => memory(target.clone().into_bytes()),
            Node::Nzb(entry) => {
                let raw = self
                    .db
                    .blob(entry.nzb_blob)
                    .await?
                    .ok_or(Error::Corrupt("NZB blob is missing"))?;
                memory(blob::decode_nzb(&raw)?)
            }
            Node::Item(item) | Node::IdFile(item) | Node::LegacyFile(item)
                if item.kind == ItemKind::TorrentFile =>
            {
                self.open_hosted(item, origin).await.map(Some)
            }
            Node::Item(item) | Node::IdFile(item) | Node::LegacyFile(item)
                if item.kind != ItemKind::Directory =>
            {
                let Opening {
                    item: current,
                    meta,
                    source,
                    version,
                    _lease,
                    ..
                } = self.opening(item).await?;
                let whole_articles = origin.delivery == Delivery::Fuse;
                let Some(session) =
                    self.sessions
                        .start(item.id, item.path.clone(), item.size.unwrap_or(0), origin)
                else {
                    return Err(Error::ShuttingDown);
                };
                let read_ahead = *self
                    .read_ahead
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let reader = live::Opened {
                    db: self.db.clone(),
                    item: current,
                    client: Arc::clone(&self.client),
                    budget: self.budget.clone(),
                    cache: self.cache.clone(),
                    read_ahead,
                    trace: session.trace(),
                    report: self.report.clone(),
                    gaps: Some((
                        Arc::clone(&self.gaps),
                        self.gap_tolerance.load(Ordering::Relaxed),
                    )),
                    watch: Some(session.watch()),
                    whole_articles,
                }
                .reader(&meta, source, version)?;
                Ok(Some(Handle::new(reader, Some(session))))
            }
            _ => Ok(None),
        }
    }

    /// A reader for media analysis: shared cache, minimum read window, no session or
    /// fault reports, and reads fail instead of zero-filling. A hosted file is probed: it
    /// is not read ahead either.
    pub async fn open_analysis(&self, item: &Item) -> Result<Reader, Error> {
        if item.kind == ItemKind::TorrentFile {
            let (reader, _) = self.hosted_reader(item, ReadMode::Probe).await?;
            return Ok(Reader::Hosted(Box::new(reader)));
        }
        let Opening {
            item,
            meta,
            source,
            version,
            _lease,
            ..
        } = self.opening(item).await?;
        let mut reader = live::Opened {
            db: self.db.clone(),
            item,
            client: Arc::clone(&self.client),
            budget: self.budget.clone(),
            cache: self.cache.clone(),
            read_ahead: ReadAhead::Fixed(0),
            trace: None,
            report: None,
            gaps: None,
            watch: None,
            whole_articles: true,
        }
        .reader(&meta, source, version)?;
        if let Reader::Live(live) = &mut reader {
            live.settle_publications();
        }
        Ok(reader)
    }

    async fn opening(&self, item: &Item) -> Result<Opening, Error> {
        if !self.coordinates_repairs() {
            let (generation, meta) = self.meta(item).await?;
            return Ok(Opening {
                generation,
                item: item.clone(),
                meta,
                source: None,
                version: None,
                _lease: None,
            });
        }
        // A retained node may predate a restored NZB link; without it the repair
        // context below could not find committed repairs.
        let current;
        let item = if item.nzb_blob.is_none() {
            current = self.db.item(item.id).await?;
            current.as_ref().unwrap_or(item)
        } else {
            item
        };
        // A health write can advance the metadata generation mid-open; reload a few times.
        let mut stale = 0;
        loop {
            let stamp = self.fences.stamp();
            let (generation, meta) = self.meta(item).await?;
            match self
                .fences
                .admit(stamp, item.id, scope::Scope::new(item.nzb_blob, &meta))
            {
                fence::Admission::Retry => {}
                fence::Admission::Wait(mut done) => {
                    let _ = done.changed().await;
                }
                fence::Admission::Ready(fence) => {
                    let lease = fence.read().await?;
                    if stamp != self.fences.stamp() {
                        continue;
                    }
                    let Some(source) = self.repair_context(item, generation, &meta).await? else {
                        stale += 1;
                        if stale >= 3 {
                            return Err(Error::Corrupt(
                                "repair metadata changed while opening file",
                            ));
                        }
                        continue;
                    };
                    return Ok(Opening {
                        generation,
                        item: item.clone(),
                        meta,
                        source,
                        version: Some(fence.version()),
                        _lease: Some(lease),
                    });
                }
            }
        }
    }

    async fn repair_context(
        &self,
        item: &Item,
        meta_generation: i64,
        meta: &FileMeta,
    ) -> Result<Option<Option<(BlobId, i64)>>, Error> {
        let Some((metadata, nzb)) = item.meta_blob.zip(item.nzb_blob) else {
            return Ok(Some(None));
        };
        let Some((generation, current)) =
            self.db.repair_generations(item.id, metadata, nzb).await?
        else {
            return if self.db.may_have_repairs() && meta.has_placeholders() {
                Err(Error::Corrupt("repair source changed while opening file"))
            } else {
                Ok(Some(None))
            };
        };
        // Cached metadata can straddle a blob update; never pair it with newer NZB bytes.
        // `None` asks the caller to reload the metadata and admit again.
        if current != meta_generation {
            return Ok(None);
        }
        Ok(Some(Some((nzb, generation))))
    }

    /// The file's decoded metadata and its blob generation; concurrent first opens
    /// fetch it once.
    async fn meta(&self, item: &Item) -> Result<(i64, Arc<FileMeta>), Error> {
        let id = item
            .meta_blob
            .ok_or(Error::Corrupt("file has no metadata"))?;
        // Read before the blob, so an update racing this load lands under a newer epoch.
        let key = (id, self.db.blob_epoch());
        self.metas
            .get_or_insert_async(&key, async {
                let (generation, raw) = self
                    .db
                    .blob_with_generation(id)
                    .await?
                    .ok_or(Error::Corrupt("metadata blob is missing"))?;
                Ok((generation, Arc::new(blob::decode_meta(&raw)?)))
            })
            .await
    }

    /// Like [`open_analysis`](Self::open_analysis), but uncached, for a file not stored yet.
    pub fn open_meta(&self, meta: &FileMeta) -> Result<Reader, Error> {
        self.open_meta_with_source(meta, None)
    }

    /// Open an unpublished file with the NZB generation that verified its omitted articles.
    pub fn open_meta_with_source(
        &self,
        meta: &FileMeta,
        source: Option<(BlobId, i64)>,
    ) -> Result<Reader, Error> {
        Ok(Reader::new(
            meta,
            source,
            &self.client,
            &self.budget,
            None,
            0,
            None,
            None,
        )?
        .into_strict())
    }
}

/// Hidden files wait for their replacement and are not served.
fn visible(item: &Item) -> bool {
    item.health_state != HealthState::Hidden
}

/// `/content/<rest…>` for path components `rest`.
fn content_path(rest: &[&str]) -> String {
    let mut path = "/content".to_owned();
    for part in rest {
        path.push('/');
        path.push_str(part);
    }
    path
}

/// Ids starting with the hex `prefix`, as `start..end` (`None` = unbounded).
fn id_range(prefix: &str) -> Result<(ItemId, Option<ItemId>), Error> {
    let bits = 4 * u32::try_from(prefix.len()).map_err(|_| Error::Corrupt("shard prefix"))?;
    let value = u128::from_str_radix(prefix, 16).map_err(|_| Error::Corrupt("shard prefix"))?;
    let shift = 128 - bits;
    let end = value
        .checked_add(1)
        .filter(|end| end.leading_zeros() >= 128 - bits)
        .map(|end| ItemId(Uuid::from_u128(end << shift)));
    Ok((ItemId(Uuid::from_u128(value << shift)), end))
}

/// Whether `path` is `dir` or below it; `/a/b2` is not below `/a/b`.
fn is_at_or_below(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_ranges_cover_exactly_the_prefix() {
        let (start, end) = id_range("abcde").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(start.0, Uuid::from_u128(0xabcde << 108));
        assert_eq!(end.map(|e| e.0), Some(Uuid::from_u128(0xabcdf << 108)));
        assert_eq!(id_range("fffff").map(|r| r.1).ok(), Some(None));
    }

    #[test]
    fn a_reader_below_a_deleted_folder_counts_and_a_sibling_does_not() {
        let job = "/content/manual/job";
        assert!(is_at_or_below(job, job));
        assert!(is_at_or_below("/content/manual/job/a.mkv", job));
        assert!(!is_at_or_below("/content/manual/job2/a.mkv", job));
        assert!(!is_at_or_below("/content/manual", job));
    }

    #[test]
    fn meta_weight_accounts_for_message_ids_fallbacks_and_par2_hashes() {
        use infinidysk_core::NzbFile;

        let plain = FileMeta::Nzb(NzbFile {
            segments: Segments {
                items: vec![Segment {
                    id: "part1@example.test".to_owned(),
                    size: 750_000,
                    fallbacks: Vec::new(),
                }],
                sizes_trusted: true,
                missing: Vec::new(),
                corrupt: Vec::new(),
            },
            proof: None,
        });
        let with_extras = FileMeta::Nzb(NzbFile {
            segments: Segments {
                items: vec![Segment {
                    id: "part1@example.test".to_owned(),
                    size: 750_000,
                    fallbacks: vec![
                        "fallback1@example.test".to_owned(),
                        "fallback2@example.test".to_owned(),
                    ],
                }],
                sizes_trusted: true,
                missing: vec![0],
                corrupt: Vec::new(),
            },
            proof: Some(Par2Proof {
                set_id: None,
                file_length: 750_000,
                slice_size: 750,
                slice_md5: vec![[0_u8; 16]; 1000],
                slice_crc32: vec![0_u32; 1000],
                file_id: [0_u8; 16],
                file_md5: [0_u8; 16],
                md5_16k: [0_u8; 16],
            }),
        });

        let w_plain = meta_weight(&plain);
        let w_extras = meta_weight(&with_extras);
        assert!(w_plain > META_BASE_BYTES);
        // 1000 PAR2 slices alone add 20,000 bytes plus fallbacks.
        assert!(
            w_extras >= w_plain + 20_000,
            "expected PAR2 + fallbacks to add >= 20 KB: plain={w_plain}, extras={w_extras}"
        );

        let capacity = (w_plain + w_extras) * 4;
        let metas = Metas::with_options(
            quick_cache::OptionsBuilder::new()
                .shards(1)
                .estimated_items_capacity(16)
                .weight_capacity(capacity)
                .build()
                .expect("both required options are set"),
            BySegments,
            RandomState::new(),
            quick_cache::sync::DefaultLifecycle::default(),
        );
        let k_plain = (BlobId(Uuid::from_u128(1)), 0);
        let k_extras = (BlobId(Uuid::from_u128(2)), 0);
        metas.insert(k_plain, (1, Arc::new(plain)));
        metas.insert(k_extras, (1, Arc::new(with_extras)));
        assert_eq!(metas.weight(), w_plain + w_extras);
        let shrunk = w_plain * 2;
        metas.set_capacity(shrunk);
        assert_eq!(metas.capacity(), shrunk);
        assert_eq!(metas.get(&k_extras), None);
        assert_eq!(
            metas.weight(),
            if metas.get(&k_plain).is_some() {
                w_plain
            } else {
                0
            }
        );
    }
}
