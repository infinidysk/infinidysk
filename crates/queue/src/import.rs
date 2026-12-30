//! Turns a parsed NZB into importable files: names from PAR2, segment layouts from yEnc
//! headers, archive members mapped onto volume segments, then filtering, a STAT sample
//! and media checks that fail releases the Arr should replace.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::num::NonZeroU32;
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use infinidysk_archive::crypt::{Derived, Kdf};
use infinidysk_archive::{Format, rar, sevenzip};
use infinidysk_core::crypt::Crypt;
use infinidysk_core::trace::{self, Causes, Probe, Trace};
use infinidysk_core::{
    BlobId, FileMeta, FilePart, MultipartFile, NzbFile, Par2Proof, media,
    repair::{self, Omitted},
};
use infinidysk_db::{FirstCheck, repair::Committed};
use infinidysk_nntp::{ArticleFuture, Articles, Body, Client, Expect, Workload};
use tokio::sync::Semaphore;

use crate::names::{self, Kind};
use crate::nzb::{self, Nzb};

mod archive;
mod articles;
mod check;
mod inspect;
mod layout;
mod outputs;
mod par2;
mod progress;
mod volume;

use archive::{expand, rar_set, sevenzip_set};
use articles::join_all;
use check::{check_articles, media_outputs, ready, verify};
use layout::layout;
use outputs::{filter, name, require};
use par2::{proof, read_par2};

pub use inspect::{
    Access, ArchiveSet, ArchiveType, Encrypted, Failure, FailureKind, Inspected, Inspection,
    Inspector, Level, Timings,
};
pub use progress::{Progress, Snapshot, Step};

/// Per-job limit for body reads and verification. Existence STATs share a client window.
const CONCURRENCY: usize = 16;
/// Futures one [`join_all`] runs at once: enough to keep every request slot busy.
const WINDOW: usize = 4 * CONCURRENCY;
const PAR2_MAGIC: &[u8] = b"PAR2\0PKT";
const PAR2_MAX_BYTES: usize = 32_000_000;
const PAR2_MAX_ARTICLES: usize = 64;
/// Budget across every PAR2 file of a job, for packs that post one index per file.
const PAR2_TOTAL_BYTES: usize = 128_000_000;
const PAR2_TOTAL_ARTICLES: usize = 256;
const STAT_ATTEMPTS: usize = 3;
/// Bytes kept from the start of an article read only for its headers: what
/// [`infinidysk_par2::hash_16k`] reads, and room for the headers opening a volume.
const HEAD: usize = 16 << 10;
/// Bytes kept of a volume's last article before where its scan resumes, and at least at
/// its end.
const TAIL: usize = 64 << 10;
/// Bodies a job adds, at least, before it sweeps all it holds again; see [`Job::hold`].
const SWEEP_EVERY: usize = 16;
/// Archive key derivations running at once across all imports: half the cores, at least one,
/// so the rest stay free for playback.
static DERIVATIONS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(derivation_slots()));

fn derivation_slots() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().div_ceil(2))
}
/// Requests a first health check expects per file: two random bodies and a box walk; the
/// first segment is usually held already.
const FIRST_CHECK_REQUESTS: usize = 3;
/// Trace events kept per request: a few attempts' steps.
const REQUEST_EVENTS: usize = 64;
/// A video named like a sample and smaller than this fraction of the largest video is dropped.
const SAMPLE_FRACTION: u64 = 5;

/// Requests the article sample and the media checks take.
fn checks(segments: usize, media: usize, percent: u8) -> usize {
    media::import_sample_len(segments, percent) + 2 * media
}

/// What an import checks beyond the fixed policy.
#[derive(Debug, Clone)]
pub struct Rules {
    /// Share of segments the existence sample probes.
    pub check_percent: u8,
    /// Verify decoded offsets even when the first and last articles fit.
    pub verify_article_offsets: bool,
    /// Extra filename globs to drop.
    pub blocklist: Vec<String>,
    /// Media kinds the Arrs owning each lowercased category import.
    pub owners: HashMap<String, Vec<media::Kind>>,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            check_percent: media::SAMPLE_PERCENT,
            verify_article_offsets: false,
            blocklist: Vec::new(),
            owners: HashMap::new(),
        }
    }
}

/// One file to create under the job directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// Sanitized path components below the job directory.
    pub path: Vec<String>,
    pub meta: FileMeta,
    pub origin: Origin,
}

/// What gave an output its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameSource {
    /// The PAR2 index, matched by the hash of the file's first 16 KB.
    Par2,
    /// The NZB subject.
    Subject,
    /// A RAR or 7z header.
    ArchiveHeader,
}

/// How the planner found an output; an inspection reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Origin {
    pub source: NameSource,
    /// The inspected archive set it is a member of; always `None` in an import.
    pub set: Option<usize>,
}

/// What an import found.
#[derive(Debug)]
pub enum Imported {
    Files {
        outputs: Vec<Output>,
        /// First health checks by output index.
        checks: Vec<Option<FirstCheck>>,
    },
    /// The job holds this NZB file in place of a release, as posted (plain, gzip or bzip2).
    Nzb(Vec<u8>),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Providers could not answer; the job should be retried later.
    #[error("providers unavailable: {0}")]
    Retry(#[source] infinidysk_nntp::Error),
    /// Articles are gone on every provider.
    #[error("{0}")]
    Missing(String),
    /// An archive is encrypted and the job has no password, or a wrong one.
    #[error("{0}")]
    Password(String),
    /// Archive content that cannot be streamed with any password.
    #[error("{0}")]
    Unsupported(String),
    #[error("{0}")]
    Failed(String),
    /// A capability or configuration failure that PAR2 cannot fix.
    #[error("{0}")]
    Unrepairable(String),
    /// An inspection reached one of its limits; an import has none.
    #[error("{0}")]
    Limit(&'static str),
}

fn failed(msg: impl Into<String>) -> Error {
    Error::Failed(msg.into())
}

fn missing(name: &str) -> Error {
    Error::Missing(format!(
        "Missing articles: {name} has segments missing on every provider. \
         The NZB is likely taken down or expired."
    ))
}

fn misplaced(name: &str) -> Error {
    Error::Missing(format!(
        "{name}: no provider has a segment posted where the layout puts it"
    ))
}

fn lacks(name: &str) -> Error {
    Error::Missing(format!("{name}: the NZB lacks segments of this file"))
}

/// Runs a file's first health check within its import.
pub trait Verifier: Send + Sync {
    /// The first health check of `output`, posted at `posted` (Unix ms), reading through
    /// `articles`; `None` when the file gets none. Confirmed damage is
    /// [`Error::Missing`], a provider failure [`Error::Retry`].
    fn verify<'a>(
        &'a self,
        articles: &'a dyn Articles,
        output: &'a Output,
        posted: Option<i64>,
    ) -> Pin<Box<dyn Future<Output = Result<Option<FirstCheck>, Error>> + Send + 'a>>;
}

/// One NZB file entry.
struct Input {
    name: String,
    source: NameSource,
    kind: Kind,
    listing: Arc<Listing>,
    first: Option<First>,
    proof: Option<Par2Proof>,
}

/// In NZB order, including repeated message IDs.
struct Listing {
    ids: Vec<String>,
    numbers: Vec<Option<NonZeroU32>>,
}

/// What a job keeps of an article body: all of it, or its first bytes and its last ones,
/// where archive headers and the edges of members lie.
struct Held {
    part: Option<u32>,
    /// The completed search can rule out matches only within its bounds.
    searched: Option<Expect>,
    /// Where yEnc places the body in its posted file. An id listed twice can name another
    /// part on another provider, so a body serves only this place.
    offset: u64,
    /// Decoded length of the whole body.
    len: u64,
    /// The whole body until it is cut, then its first bytes.
    head: Bytes,
    /// Empty until the body is cut, then its last bytes.
    tail: Bytes,
    /// Bytes to drop once the job is the body's only holder. While the segment cache holds
    /// the body too, keeping it whole costs nothing and copying its ends would.
    cut: Range<usize>,
}

impl Held {
    fn conflicts(&self, expect: Expect) -> bool {
        expect.conflicts(self.part)
            && !self.searched.is_some_and(|old| {
                old.number == expect.number
                    && (old.offset.is_none() || old.offset == expect.offset)
                    && old.min_len <= expect.min_len
                    && old.max_len >= expect.max_len
            })
    }

    fn with_part(mut self, part: Option<u32>) -> Self {
        self.part = part;
        self
    }

    /// `data`, posted at `offset`.
    fn whole(offset: u64, data: Bytes) -> Self {
        Self::cut(offset, data, 0, 0)
    }

    /// `data`, posted at `offset`, of which later steps read only the first `head` bytes
    /// and those from `tail` on.
    fn cut(offset: u64, data: Bytes, head: usize, tail: usize) -> Self {
        let mut held = Self {
            part: None,
            searched: None,
            offset,
            len: data.len() as u64,
            cut: head..tail.min(data.len()),
            head: data,
            tail: Bytes::new(),
        };
        held.settle();
        held
    }

    /// Drops the cut bytes once nothing else holds the body, copying the ends so the body
    /// itself is freed.
    fn settle(&mut self) {
        if self.cut.is_empty() || !self.head.is_unique() {
            return;
        }
        self.tail = Bytes::copy_from_slice(&self.head[self.cut.end..]);
        self.head = Bytes::copy_from_slice(&self.head[..self.cut.start]);
        self.cut = 0..0;
    }

    /// The bytes dropped or to drop, as [`Held::cut`] takes them; empty for a whole body.
    fn dropped(&self) -> Range<usize> {
        if self.cut.is_empty() {
            self.head.len()..usize::try_from(self.len).unwrap_or(usize::MAX) - self.tail.len()
        } else {
            self.cut.clone()
        }
    }

    /// The whole body, when it is kept.
    fn data(&self) -> Option<&Bytes> {
        (self.head.len() as u64 == self.len).then_some(&self.head)
    }

    /// Bytes `range` of the body, when they are kept.
    fn get(&self, range: Range<u64>) -> Option<&[u8]> {
        let tail_at = self.len - self.tail.len() as u64;
        let (from, start) = if range.end <= self.head.len() as u64 {
            (&self.head, 0)
        } else if range.start >= tail_at {
            (&self.tail, tail_at)
        } else {
            return None;
        };
        from.get(
            usize::try_from(range.start - start).ok()?..usize::try_from(range.end - start).ok()?,
        )
    }
}

type Headers = Mutex<HashMap<[u8; 32], Bytes>>;

/// A file's first article: where yEnc places it. The job keeps its bytes.
#[derive(Clone)]
struct First {
    // Two files can select different headers under the same message ID.
    // Keep the facts used for classification with the file that selected them.
    format: Option<Format>,
    hash_16k: Option<infinidysk_par2::Id>,
    par2: Option<Bytes>,
    /// The entry that supplied byte zero, in the original NZB listing.
    index: usize,
    offset: u64,
    file_size: u64,
    total: Option<u32>,
    len: u64,
    /// Set when offset verification may place this article without reading it again.
    digest: Option<[u8; 32]>,
    /// For a RAR volume, where its scan reads next past this article; `None` keeps the
    /// file's last article whole.
    resume: Option<u64>,
}

impl First {
    /// Hands the header article to the job: whole, or for a later RAR
    /// volume posted in several articles only the bytes later steps read, its headers. A
    /// volume posted in one keeps it whole: its end is read too.
    fn keep(
        job: &Job,
        listing: &Listing,
        index: usize,
        mut body: Body,
        searched: Option<Expect>,
        headers: &Headers,
    ) -> Self {
        let segments = listing.ids.len();
        let len = body.data.len();
        // Even an unexpected short tail can require placement. Another file
        // may have replaced this ID's held bytes by the time we find out.
        let digest = (segments > 1).then(|| articles::digest(&body.data));
        let format = infinidysk_archive::detect(&body.data);
        // A short article identifies the posting only if it covers the whole file.
        let hash_16k = (body.offset == 0
            && (len >= HEAD
                || len as u64 == body.file_size
                || (body.file_size == 0 && segments == 1)))
            .then(|| infinidysk_par2::hash_16k(&body.data));
        // Repeated IDs can select different PAR2 headers. Share each distinct
        // payload across files before the PAR2 reader applies its byte budget.
        let par2 = (body.offset == 0 && body.data.starts_with(PAR2_MAGIC)).then(|| {
            let key = digest.unwrap_or_else(|| articles::digest(&body.data));
            body.data = headers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(key)
                .or_insert_with(|| body.data.clone())
                .clone();
            body.data.clone()
        });
        let scan = scan(&body.data);
        let held = match &scan {
            Some(s) if s.later && segments > 1 => {
                let head = usize::try_from(s.read).map_or(len, |read| read.max(HEAD));
                Held::cut(body.offset, body.data, head, len)
            }
            _ => Held::whole(body.offset, body.data),
        };
        let mut held = held.with_part(body.part);
        held.searched = searched;
        job.hold(listing.ids[index].clone(), held);
        Self {
            format,
            hash_16k,
            par2,
            index,
            offset: body.offset,
            file_size: body.file_size,
            total: body.total,
            len: len as u64,
            digest,
            resume: scan.map(|s| s.resume),
        }
    }
}

/// Where a `len`-byte article at volume offset `at` starts the bytes kept of it: the last
/// [`TAIL`] bytes before where the scan resumes (a member's end, whose last byte
/// [`check_ready`] reads) and all after (the headers closing the volume), or at least its
/// last [`TAIL`] bytes.
fn tail_from(resume: u64, at: u64, len: usize) -> usize {
    let resume = resume.saturating_sub(at).saturating_sub(TAIL as u64);
    usize::try_from(resume)
        .unwrap_or(usize::MAX)
        .min(len.saturating_sub(TAIL))
}

/// What a RAR scan reads of a volume whose first article is `head`.
struct Scan {
    /// The first member continues from the volume before and runs past `head`: a later
    /// volume, of which only headers are read again.
    later: bool,
    /// End of the bytes read in `head`.
    read: u64,
    /// Where the scan reads next past `head`, or at a header that crosses its end;
    /// `u64::MAX` when the archive ends in it.
    resume: u64,
}

/// Runs a RAR scan over `head` as [`scan_rar`] would. `None` for other files and for
/// encrypted or damaged headers: their articles stay whole.
fn scan(head: &[u8]) -> Option<Scan> {
    if !matches!(
        infinidysk_archive::detect(head),
        Some(Format::Rar4 | Format::Rar5)
    ) {
        return None;
    }
    let size = head.len() as u64;
    let mut scanner = rar::Scanner::new();
    let (mut at, mut buf, mut read) = (0, &head[..0], 0);
    // The first entry decides, not the main header: RAR 2.x never flags the first volume.
    let mut later = None;
    loop {
        match scanner.next(at, buf).ok()? {
            rar::Step::Need { offset, len } => {
                let end = offset.saturating_add(len);
                if end > size {
                    let later = later.unwrap_or(false);
                    return Some(Scan {
                        later,
                        read,
                        resume: offset,
                    });
                }
                if offset == at && buf.len() as u64 >= len {
                    return None;
                }
                read = read.max(end);
                at = offset;
                buf = &head[usize::try_from(offset).ok()?..usize::try_from(end).ok()?];
            }
            rar::Step::Entry(e) => {
                // A member that is itself an archive volume has headers anywhere in its
                // data: its articles stay whole.
                let leaf = e.name.rsplit('/').next().unwrap_or(&e.name);
                if matches!(
                    names::classify(leaf),
                    Kind::Rar { .. } | Kind::SevenZip { .. }
                ) {
                    return None;
                }
                later.get_or_insert(e.split_before && e.data.end >= size);
            }
            rar::Step::End { .. } => {
                return Some(Scan {
                    later: false,
                    read,
                    resume: u64::MAX,
                });
            }
            rar::Step::Key(_) => return None,
        }
    }
}

/// A file read through its segments: a posted file, or an archive member that is itself
/// an archive.
struct Volume {
    name: String,
    parts: Vec<FilePart>,
    /// Where each part's bytes start in the volume.
    starts: Vec<u64>,
    /// Set when the parts hold ciphertext; reads return plaintext.
    crypt: Option<Crypt>,
    /// Set instead of `crypt` when the parts hold several CBC chains.
    slices: Vec<Chain>,
}

/// One slice of a sliced file as the importer reads it.
#[derive(Clone)]
struct Chain {
    /// Plaintext offset in the file where the slice's bytes start.
    start: u64,
    /// Posted offset of the slice's first ciphertext block.
    at: u64,
    crypt: Crypt,
    skip: u64,
}

/// Articles held by the job and the size at which to check for cache evictions again.
struct Bodies {
    entries: HashMap<String, Held>,
    /// Last articles and pair probes whose sizes we inferred after a missing or corrupt BODY.
    unavailable_tails: HashSet<String>,
    /// Reads that found only copies at another offset or of another decoded length.
    misplaced: HashMap<String, HashSet<u64>>,
    /// NZB files to measure on every subsequent pass.
    remeasure: HashSet<usize>,
    /// Exact first ranges to try once per file after a gap or overlap at the header.
    header_lengths: HashMap<usize, u32>,
    /// A fresh random spot check must not hide a separate BODY failure.
    other_failure: bool,
    next_sweep: usize,
}

impl Default for Bodies {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            unavailable_tails: HashSet::new(),
            misplaced: HashMap::new(),
            remeasure: HashSet::new(),
            header_lengths: HashMap::new(),
            other_failure: false,
            next_sweep: SWEEP_EVERY,
        }
    }
}

impl Bodies {
    /// A shared ID can be correct at another offset in a different file.
    /// Only a newly implicated file warrants another pass.
    fn replan(&mut self, nzb: &Nzb, new_header: bool) -> bool {
        let before = self.remeasure.len();
        for (i, file) in nzb.files.iter().enumerate() {
            let Some(first) = self.entries.get(&file.segments[0].id) else {
                continue;
            };
            if file.segments.iter().enumerate().any(|(index, segment)| {
                self.misplaced
                    .get(&segment.id)
                    .is_some_and(|offsets| offsets.contains(&(index as u64 * first.len)))
            }) {
                self.remeasure.insert(i);
            }
        }
        if !new_header && self.remeasure.len() == before {
            return false;
        }
        self.misplaced.clear();
        self.entries.clear();
        self.unavailable_tails.clear();
        self.other_failure = false;
        true
    }

    fn sweep(&mut self) {
        self.entries.values_mut().for_each(Held::settle);
        let len = self.entries.len();
        self.next_sweep = len.saturating_add(SWEEP_EVERY.max(len / 64));
    }
}

/// One import's access to the providers.
// ponytail: the budget is per attempt; requests of a cancelled attempt that are still
// draining do not count against the next one. Carry the slot in the transport ticket if
// that overshoot ever matters.
struct Job {
    client: Arc<Client>,
    source: Option<(BlobId, i64)>,
    /// A PAR2 repair may follow; an inner NZB has one but no `source`.
    repair: bool,
    /// Full offset verification applies to imports only. Dry runs keep their own budget.
    verify_article_offsets: bool,
    requests: Semaphore,
    progress: Arc<Progress>,
    /// Extra filename globs to drop.
    blocklist: Vec<String>,
    /// Validated bodies by message-id: first and last segments and archive headers, read
    /// again by later steps. Articles read only for headers keep just their ends.
    bodies: Mutex<Bodies>,
    /// Archive password from the NZB name or its metadata.
    password: Option<String>,
    /// Keys derived from `password`, once per KDF: volumes of a set share one salt.
    keys: Mutex<HashMap<Kdf, Arc<tokio::sync::OnceCell<Derived>>>>,
    /// Request time by what it waited on; `budget` is a slot of [`CONCURRENCY`].
    waits: Mutex<Causes>,
    /// Set for a dry run: the inspection's budget and what the planner saw.
    inspection: Option<Arc<inspect::Run>>,
}

impl Job {
    fn blocks(&self, name: &str) -> bool {
        names::is_blocked(name, &self.blocklist)
    }

    /// The bodies. One the segment cache has let go of is cut when it is read
    /// ([`Job::held`]) and by the next sweep ([`Job::step`], [`Job::hold`]).
    fn bodies(&self) -> MutexGuard<'_, Bodies> {
        self.bodies.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Cuts every body the segment cache has let go of.
    fn sweep(&self) {
        self.bodies().sweep();
    }

    /// Starts `step`, after a sweep.
    fn step(&self, step: Step, requests: usize) {
        self.sweep();
        self.progress.plan(step, requests);
    }

    /// Keeps `held` as article `id`. Steps that only fetch read no body again, so a
    /// sweep follows each time the job has grown by a 64th, at least [`SWEEP_EVERY`]
    /// bodies: what the cache lets go of meanwhile stays whole no longer than that, and
    /// the walks stay linear in the bodies held.
    fn hold(&self, id: String, held: Held) {
        let mut bodies = self.bodies();
        if bodies.entries.insert(id, held).is_none() && bodies.entries.len() >= bodies.next_sweep {
            bodies.sweep();
        }
    }

    /// The requested slice and whether its number still needs checking.
    fn held(&self, id: &str, expect: Expect, range: Range<u64>) -> Option<(Vec<u8>, bool)> {
        if id.is_empty()
            || self
                .client
                .may_repair(infinidysk_nntp::RepairKey::Article(id))
        {
            return None;
        }
        self.bodies().entries.get_mut(id).and_then(|held| {
            if !expect.admits(held.offset, held.len) {
                return None;
            }
            let read = held.get(range).map(<[u8]>::to_vec);
            held.settle();
            Some((read?, held.conflicts(expect)))
        })
    }

    /// One search per held copy and expectation, even if a scanner reads
    /// several small headers from the same article. Keep the actual posted part.
    fn checked(&self, id: &str, expect: Expect, winner: Option<&Body>) {
        if let Some(held) = self.bodies().entries.get_mut(id)
            && expect.admits(held.offset, held.len)
            && held.conflicts(expect)
        {
            if let Some(body) = winner {
                let cut = held.dropped();
                *held = Held::cut(body.offset, body.data.clone(), cut.start, cut.end)
                    .with_part(body.part);
            }
            held.searched = Some(expect);
        }
    }

    /// Keep the observed number with any bytes reused by an archive walk.
    async fn article(
        &self,
        id: &str,
        expect: Option<Expect>,
    ) -> Result<(Bytes, Option<u32>, Option<Expect>), infinidysk_nntp::Error> {
        let cached = self
            .bodies()
            .entries
            .get(id)
            .filter(|held| expect.is_none_or(|e| e.admits(held.offset, held.len)))
            .and_then(|held| {
                Some((
                    (held.data()?.clone(), held.part, held.searched),
                    expect.is_some_and(|e| held.conflicts(e)),
                ))
            });
        let (cached, search) = cached.map_or((None, false), |(hit, search)| (Some(hit), search));
        if !search
            && !self
                .client
                .may_repair(infinidysk_nntp::RepairKey::Article(id))
            && let Some(hit) = &cached
        {
            return Ok(hit.clone());
        }
        let (_slot, probe) = self.slot().await;
        self.progress.request();
        let body = async {
            if let Some(hit) = &cached
                && self
                    .client
                    .may_repair(infinidysk_nntp::RepairKey::Article(id))
            {
                let repair = match self.client.repaired(id, None).await {
                    Err(infinidysk_nntp::Error::DamagedRepair(_)) => None,
                    repair => repair?,
                };
                if let Some(b) = repair.filter(|b| expect.is_none_or(|e| e.admits_body(b))) {
                    return Ok((b.data, None, None));
                }
                if !search {
                    return Ok(hit.clone());
                }
            }
            let (result, searched) = self
                .client
                .import_body(id, &probe, expect, self.inspected())
                .await;
            match result {
                Ok(b) if expect.is_none_or(|e| !e.conflicts(b.part)) => {
                    if search && let Some(e) = expect {
                        self.checked(id, e, Some(&b));
                    }
                    Ok((b.data, b.part, None))
                }
                other => {
                    if let Some((data, part, _)) = cached {
                        if let Some(e) = searched {
                            self.checked(id, e, None);
                        }
                        return Ok((data, part, searched));
                    }
                    other.map(|b| (b.data, b.part, searched))
                }
            }
        }
        .await;
        self.progress.answer();
        self.done(&probe);
        // Archive and readiness reads propagate this error. A verifier's
        // container walk can instead count the read as inconclusive.
        if let (Err(infinidysk_nntp::Error::Placement(p)), Some(expected)) = (&body, expect)
            && p.agree
            && let Some(offset) = expected.offset
            && (offset != p.offset || p.decoded.is_some_and(|len| !expected.admits(p.offset, len)))
        {
            self.bodies()
                .misplaced
                .entry(id.to_owned())
                .or_default()
                .insert(offset);
        } else if body.is_err() {
            self.bodies().other_failure = true;
        }
        body
    }

    fn probe(&self) -> Probe {
        let probe = Probe {
            trace: Some(Arc::new(Trace::new(REQUEST_EVENTS))),
            wait: None,
            watch: None,
            segment: 0,
            hedge: false,
            size: 0,
            held: Some(Arc::clone(&self.progress.held)),
        };
        probe.step(trace::Step::Queued);
        probe
    }

    /// Takes a request slot, traced from now until [`Job::done`].
    async fn slot(&self) -> (Option<tokio::sync::SemaphorePermit<'_>>, Probe) {
        let probe = self.probe();
        let slot = self.requests.acquire().await.ok();
        probe.step(trace::Step::Budgeted);
        (slot, probe)
    }

    fn done(&self, probe: &Probe) {
        if let Some(trace) = &probe.trace {
            let (records, _) = trace.records();
            self.waits
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .add_waits(&records);
        }
    }
}

/// A [`Verifier`]'s requests, within the job's budget and progress, reusing the bodies
/// earlier steps verified.
impl Articles for Job {
    fn stat<'a>(&'a self, id: &'a str) -> ArticleFuture<'a, ()> {
        Box::pin(async move {
            let (_slot, probe) = self.slot().await;
            self.progress.request();
            let found = self.client.stat(id, Workload::Queue, Some(&probe)).await;
            self.progress.answer();
            self.done(&probe);
            found
        })
    }

    fn body<'a>(&'a self, id: &'a str, expect: Option<Expect>) -> ArticleFuture<'a, Bytes> {
        Box::pin(async move { self.article(id, expect).await.map(|(data, _, _)| data) })
    }

    fn repair_source(&self) -> Option<(BlobId, i64)> {
        self.source
    }

    fn omitted<'a>(&'a self, key: &'a Omitted) -> ArticleFuture<'a, Bytes> {
        Box::pin(async move {
            if self.source != Some((key.nzb, key.generation)) {
                return Err(infinidysk_nntp::Error::NotFound);
            }
            let (_slot, probe) = self.slot().await;
            self.progress.request();
            let body = self.client.repaired_omitted(key).await;
            self.progress.answer();
            self.done(&probe);
            match body {
                Ok(Some(body)) => Ok(body.data),
                // No provider has an omitted article, so a lost repair leaves it missing.
                Ok(None) | Err(infinidysk_nntp::Error::DamagedRepair(_)) => {
                    Err(infinidysk_nntp::Error::NotFound)
                }
                Err(error) => Err(error),
            }
        })
    }
}

/// One attempt's access to the providers; with `inspection` it is a dry run.
fn job(
    client: &Arc<Client>,
    rules: &Rules,
    password: Option<&str>,
    progress: Arc<Progress>,
    inspection: Option<Arc<inspect::Run>>,
    source: Option<(BlobId, i64)>,
    repair: bool,
) -> Arc<Job> {
    Arc::new(Job {
        client: Arc::clone(client),
        source,
        repair,
        verify_article_offsets: rules.verify_article_offsets && inspection.is_none(),
        requests: Semaphore::new(CONCURRENCY),
        progress,
        blocklist: rules.blocklist.clone(),
        bodies: Mutex::default(),
        password: password.map(str::to_owned),
        keys: Mutex::default(),
        waits: Mutex::default(),
        inspection,
    })
}

fn classify(kind: Kind, format: Option<Format>, is_par2: bool) -> Kind {
    let is_rar = matches!(format, Some(Format::Rar4 | Format::Rar5));
    match kind {
        Kind::Par2 => Kind::Par2,
        Kind::Rar { .. } if is_rar => kind,
        Kind::Rar { .. } | Kind::SevenZip { volume: 0, .. } | Kind::Plain if is_par2 => Kind::Par2,
        Kind::Rar { .. } => Kind::Plain,
        Kind::Plain if is_rar => Kind::Rar {
            set: String::new(),
            volume: u32::MAX,
        },
        Kind::Plain | Kind::SevenZip { .. } | Kind::Split { .. } => kind,
    }
}

/// The kind of a file whose bytes passed its PAR2 proof.
fn proved_kind(name: &str, head: &[u8]) -> Kind {
    let format = infinidysk_archive::detect(head);
    match names::classify(name) {
        // A verified standalone 7z can have two opaque names.
        Kind::Plain if format == Some(Format::SevenZip) => Kind::SevenZip {
            set: name.to_owned(),
            volume: 0,
        },
        kind => classify(kind, format, false),
    }
}

/// The files of `nzb` before filtering and naming: first articles, PAR2 names, segment
/// layouts, then archive members, with the missing-data error of any dropped sidecar.
/// `at` gets the time each step ended; `percent` only sizes the progress estimate.
async fn plan(
    job: &Arc<Job>,
    nzb: &Nzb,
    percent: u8,
    started: Instant,
    at: &mut Timings,
    Committed { omitted, listed }: &Committed,
) -> Result<(Vec<Output>, Option<Error>), Error> {
    let mut disputed: Vec<_> = nzb
        .files
        .iter()
        .map(|f| layout::disputed(job, &f.segments))
        .collect();
    let data: Vec<_> = (0..nzb.files.len())
        .filter(|&i| names::classify(nzb.files[i].name()) != Kind::Par2)
        .collect();
    let layout_requests = |i: usize, displaced: bool| {
        let segments = nzb.files[i].segments.len();
        if job.verify_article_offsets || displaced {
            segments.saturating_sub(1)
        } else {
            usize::from(segments > 1) + disputed[i].len()
        }
    };
    let rest = data
        .iter()
        .map(|&i| layout_requests(i, false))
        .sum::<usize>()
        + checks(
            data.iter().map(|&i| nzb.files[i].segments.len()).sum(),
            data.iter()
                .filter(|&&i| media::kind(nzb.files[i].name()).is_some())
                .count()
                .max(1),
            percent,
        );
    job.step(Step::Headers, nzb.files.len() + rest);
    let listings: Vec<_> = nzb
        .files
        .iter()
        .map(|file| {
            Arc::new(Listing {
                ids: file.segments.iter().map(|s| s.id.clone()).collect(),
                numbers: file.numbers(),
            })
        })
        .collect();
    // The committed repair whose article each NZB file lists. That names the protected file
    // whatever a provider now serves as its first bytes.
    let repaired: Vec<Option<&repair::Source>> = nzb
        .files
        .iter()
        .map(|file| file.segments.iter().find_map(|s| listed.get(&s.id)))
        .collect();
    let headers = Arc::new(Headers::default());
    let lengths = job.bodies().header_lengths.clone();
    let results = join_all(listings.iter().enumerate().map(|(i, listing)| {
        let (job, listing, headers) = (Arc::clone(job), Arc::clone(listing), Arc::clone(&headers));
        let length = lengths.get(&i).copied();
        let bound = repaired[i].is_some();
        async move { articles::header(&job, &listing, &headers, length, bound).await }
    }))
    .await;
    drop(headers);
    let (mut firsts, misplaced): (Vec<_>, Vec<_>) =
        results.into_iter().collect::<Result<_, _>>()?;
    at.headers = Some(started.elapsed());

    job.step(Step::Par2, rest);
    let needed: HashSet<_> = repaired
        .iter()
        .flatten()
        .map(|source| (source.set, source.file))
        .collect();
    let par2 = read_par2(job, nzb, &listings, &firsts, &needed).await?;
    for first in firsts.iter_mut().flatten() {
        first.par2 = None;
    }
    at.par2 = Some(started.elapsed());
    // A short first article cannot identify a protected file on its own.
    // On retry only, allow a unique candidate and check the assembled prefix
    // against its PAR2 hash before exposing the volume.
    let mut retry_lengths = HashMap::new();
    let mut repairs = HashMap::new();
    for key in omitted {
        repairs
            .entry((key.set, key.file, key.file_length))
            .or_insert_with(Vec::new)
            .push(*key);
        retry_lengths.insert(key.file_length, 0usize);
    }
    if !omitted.is_empty() {
        for first in firsts.iter().flatten() {
            if let Some(count) = retry_lengths.get_mut(&first.file_size) {
                *count += 1;
            }
        }
    }
    let mut inputs: Vec<Input> = nzb
        .files
        .iter()
        .zip(firsts.into_iter().zip(listings))
        .enumerate()
        .map(|(i, (file, (first, listing)))| {
            let hash_16k = first
                .as_ref()
                .and_then(|b| b.hash_16k)
                .or_else(|| par2.split_hashes.get(&i).copied());
            // Only the set that the repair names proves its file. Another set can describe a
            // file of the same name, length and start.
            let bound = repaired[i].map(|source| {
                let at = *par2.by_id.get(&(Some(source.set), source.file))?;
                let (_, size, file) = &par2.files[at];
                (file.length == source.file_length).then_some((Some(source.set), *size, file, true))
            });
            let matched = hash_16k
                .filter(|_| bound.is_none())
                .and_then(|hash| {
                    let bytes = file.bytes();
                    let mut matches = par2.files.iter().filter(|(set, _, f)| {
                        // A short duplicate can leave the listing smaller than the
                        // source. A committed gap and matching headers establish its length.
                        f.hash_16k == hash
                            && ((f.length <= bytes && f.length * 100 >= bytes * 95)
                                || (first.as_ref().is_some_and(|b| b.file_size == f.length)
                                    && set.is_some_and(|id| {
                                        repairs.contains_key(&(id, f.id, f.length))
                                    })))
                    });
                    let candidate = matches.next()?;
                    let others: Vec<_> = matches.collect();
                    // Several sets can protect this one file. Its committed repair names
                    // the set that proves it.
                    if others.iter().all(|other| other.2.hash == candidate.2.hash)
                        && let Some((set, size, f)) =
                            [candidate].iter().chain(&others).find(|(set, _, f)| {
                                set.is_some_and(|id| repairs.contains_key(&(id, f.id, f.length)))
                            })
                    {
                        return Some((*set, *size, f, true));
                    }
                    // Disagreeing candidates still name the file. A proof binds only when every
                    // candidate carries the same one, and
                    // prefix matching cannot choose between recovery sets.
                    let agreed = others
                        .iter()
                        .all(|other| (other.1, &other.2) == (candidate.1, &candidate.2));
                    let set = candidate
                        .0
                        .filter(|_| others.iter().all(|other| *other == candidate));
                    Some((set, candidate.1, &candidate.2, agreed))
                })
                .or_else(|| {
                    let b = first.as_ref()?;
                    if omitted.is_empty()
                        || bound.is_some()
                        || hash_16k.is_some()
                        || b.offset != 0
                        || retry_lengths.get(&b.file_size) != Some(&1)
                    {
                        return None;
                    }
                    let mut candidates = par2
                        .files
                        .iter()
                        .filter(|(_, _, f)| f.length == b.file_size);
                    let (Some((Some(set), size, f)), None) = (candidates.next(), candidates.next())
                    else {
                        return None;
                    };
                    repairs.contains_key(&(*set, f.id, f.length)).then_some((
                        Some(*set),
                        *size,
                        f,
                        true,
                    ))
                })
                .or_else(|| bound.flatten());
            let name =
                matched.map_or_else(|| file.name().to_owned(), |(_, _, f, _)| f.name.clone());
            let kind = match (names::classify(&name), first.as_ref()) {
                (Kind::Par2, _) => Kind::Par2,
                (kind, None) => kind,
                // Not matched by its prefix. The signature can be the damaged part, so
                // the proof decides.
                (kind @ Kind::Rar { .. }, ..)
                    if matched.is_some() && (hash_16k.is_none() || bound.is_some()) =>
                {
                    kind
                }
                (kind, Some(b)) => {
                    let protected = matched.is_some()
                        || (par2.parity[i]
                            && hash_16k.is_some_and(|hash| {
                                par2.files.iter().any(|(_, _, f)| {
                                    f.hash_16k == hash
                                        && names::classify(&f.name) != Kind::Par2
                                        && (f.length == b.file_size
                                            || (file.segments.len() == 1 && f.length == b.len))
                                })
                            }));
                    let is_par2 = !protected && par2.parity[i];
                    classify(kind, b.format, is_par2)
                }
            };
            Input {
                name,
                source: if matched.is_some() {
                    NameSource::Par2
                } else {
                    NameSource::Subject
                },
                kind,
                listing,
                first,
                proof: matched.and_then(|(set_id, slice_size, f, agreed)| {
                    agreed.then(|| proof(set_id, slice_size, f)).flatten()
                }),
            }
        })
        .collect();

    // The first listed ID may be a later part. A repaired header has no
    // message ID, so never cache it under that ID (or a shared empty ID).
    let mut recovered = HashMap::new();
    let mut headers: HashMap<_, _> = omitted
        .iter()
        .filter(|k| k.range.start == 0)
        .map(|k| ((k.set, k.file, k.file_length), k))
        .collect();
    if !headers.is_empty() {
        for (i, input) in inputs.iter_mut().enumerate() {
            // A provider may now have part one. If its prefix claims a
            // repaired source, verify that posting just as strictly.
            let claims_header = input.proof.as_ref().is_some_and(|p| {
                p.set_id
                    .is_some_and(|set| headers.contains_key(&(set, p.file_id, p.file_length)))
            });
            // A displaced header with no proof may belong to a repaired
            // posting. Keep the original header recovery path for that case.
            let unbound =
                input.proof.is_none() && input.first.as_ref().is_some_and(|b| b.index != 0);
            if input.kind == Kind::Par2 || (input.first.is_some() && !claims_header && !unbound) {
                continue;
            }
            // A blocked subject may hide wanted media. Preserve transient
            // errors before filtering and leave missing sidecars to layout.
            let result = match layout::recovered(job, input, &par2, omitted).await {
                Ok((volume, head)) => {
                    input.name.clone_from(&volume.name);
                    input.kind = proved_kind(&input.name, &head);
                    input.source = NameSource::Par2;
                    Ok(volume)
                }
                // The header repair can belong to another file. Still place
                // this listing, and require every committed repair below.
                Err(Error::Missing(_)) if unbound => continue,
                Err(error @ Error::Missing(_)) => Err(error),
                Err(error) => return Err(error),
            };
            recovered.insert(i, result);
        }
    }
    let wanted: Vec<usize> = (0..inputs.len())
        .filter(|&i| {
            let input = &inputs[i];
            match input.kind {
                Kind::Par2 => false,
                Kind::Plain => !job.blocks(&input.name),
                _ => true,
            }
        })
        .collect();
    // Without a description nothing can prove a repaired file, or show that it may be left out.
    if let Some(i) =
        (0..inputs.len()).find(|i| repaired[*i].is_some() && inputs[*i].proof.is_none())
    {
        return Err(lacks(&inputs[i].name));
    }
    // The repaired sidecars that no file claims.
    let mut lost = HashSet::new();
    // A prefix can match more than one posting. Do not assign the same
    // committed omission to whichever file happened to be listed first.
    if !repairs.is_empty() {
        let claim = |i: usize| match recovered.get(&i) {
            Some(Ok(volume)) => volume.parts[0].proof.as_ref(),
            _ => inputs[i].proof.as_ref(),
        };
        let mut claimed = HashSet::new();
        for &i in &wanted {
            if let Some(proof) = claim(i)
                && let Some(set) = proof.set_id
            {
                let key = (set, proof.file_id, proof.file_length);
                if repairs.contains_key(&key) && !claimed.insert(key) {
                    return Err(lacks(&inputs[i].name));
                }
                // A prefix match alone cannot account for a missing file.
                if matches!(recovered.get(&i), Some(Ok(_))) {
                    headers.remove(&key);
                }
            }
        }
        // A changed first article hides which file a committed repair belongs to. It can
        // even pass for another protected file. Never let other outputs hide lost media
        // or a volume.
        for key in repairs.keys() {
            // Files that are not wanted count too.
            let mut claims = (0..inputs.len()).filter_map(claim);
            if claims.any(|p| (p.set_id, p.file_id, p.file_length) == (Some(key.0), key.1, key.2)) {
                continue;
            }
            // The file ID binds the name, also when the set is ambiguous or unreadable.
            let mut files = par2.files.iter().map(|(_, _, f)| f);
            let file = files.find(|f| (f.id, f.length) == (key.1, key.2));
            let name = file.map(|f| f.name.as_str());
            if name.is_some_and(|name| match names::classify(name) {
                Kind::Par2 => true,
                Kind::Plain => media::kind(name).is_none() || job.blocks(name),
                _ => false,
            }) {
                lost.insert((key.1, key.2));
            } else if !headers.contains_key(key) {
                return Err(lacks(name.unwrap_or("a repaired file")));
            }
        }
    }
    // Later steps read only wanted files again.
    if wanted.len() < inputs.len() {
        let keep: HashSet<&str> = wanted
            .iter()
            .filter_map(|&i| {
                let input = &inputs[i];
                input
                    .first
                    .as_ref()
                    .map(|b| input.listing.ids[b.index].as_str())
            })
            .collect();
        job.bodies()
            .entries
            .retain(|id, _| keep.contains(id.as_str()));
    }
    let wanted_media = wanted
        .iter()
        .filter(|&&i| media::kind(&inputs[i].name).is_some())
        .count()
        .max(1);
    let wanted_segments: usize = wanted.iter().map(|&i| inputs[i].listing.ids.len()).sum();
    let downstream = checks(wanted_segments, wanted_media, percent);
    let displaced = |i: usize| inputs[i].first.as_ref().is_some_and(|b| b.index != 0);
    job.step(
        Step::Layouts,
        wanted
            .iter()
            .map(|&i| layout_requests(i, displaced(i)))
            .sum::<usize>()
            + downstream,
    );
    // A later pass must not trust the listed order even if another provider
    // now serves a fitting copy at the first ID.
    let remeasure = {
        let mut bodies = job.bodies();
        bodies
            .remeasure
            .extend(wanted.iter().copied().filter(|&i| displaced(i)));
        bodies.remeasure.clone()
    };
    let layouts = join_all(wanted.iter().map(|&i| {
        let job = Arc::clone(job);
        let input = &inputs[i];
        let listing = Arc::clone(&input.listing);
        let (name, first, proof) = (input.name.clone(), input.first.clone(), input.proof.clone());
        let gap = nzb.files[i].gap;
        let probes = layout::Probes {
            file: i,
            pairs: if job.verify_article_offsets {
                Vec::new()
            } else {
                layout::suspects(&nzb.files[i].segments)
            },
            disputed: std::mem::take(&mut disputed[i]),
        };
        let conflict = par2.nonuniform.contains(&i) || remeasure.contains(&i);
        // RAR headers say how much of each volume the members use, so a volume cut short
        // fails when its sets are read.
        let archive = matches!(input.kind, Kind::Rar { .. });
        let repairs = proof
            .as_ref()
            .and_then(|p| repairs.remove(&(p.set_id?, p.file_id, p.file_length)))
            .unwrap_or_default();
        // This is a lost sidecar, or can be one under another name, with its gap unseen.
        // ponytail: one that now starts like another protected file keeps that file's
        // proof unchecked. Hash files of about its length if that is ever seen.
        let lost = lost.iter().any(|&(file, length)| match (&proof, &first) {
            (Some(proof), _) => (proof.file_id, proof.file_length) == (file, length),
            (None, first) => first.as_ref().is_some_and(|b| b.file_size == length),
        });
        let recovered = recovered.remove(&i);
        let misplaced = misplaced[i];
        let prove = repaired[i].is_some() || !repairs.is_empty();
        async move {
            if let Some(result) = recovered {
                return result.map(|volume| (volume, None));
            }
            let Some(first) = first else {
                return Err(if misplaced {
                    lacks(&name)
                } else {
                    missing(&name)
                });
            };
            if lost {
                return Err(lacks(&name));
            }
            // The original listing can still have a plausible count and both ends.
            if prove {
                let (volume, head) =
                    layout::repaired(&job, name, &listing, proof, &repairs).await?;
                return Ok((volume, Some(head)));
            }
            let volume = layout(
                &job, name, &listing, &probes, first, proof, gap, conflict, archive,
            );
            volume.await.map(|volume| (volume, None))
        }
    }))
    .await;
    let layouts_at = started.elapsed();
    // A replacement header can change the format, PAR2 identity and archive set.
    // Reclassify before dropping a sidecar or publishing any of the old layout.
    let retry_header = job.bodies().header_lengths.len() > lengths.len();
    let mut volumes: BTreeMap<usize, Volume> = BTreeMap::new();
    let mut dropped_missing = None;
    for (&i, layout) in wanted.iter().zip(layouts) {
        let sizeless = inputs[i].first.as_ref().is_some_and(|b| b.file_size == 0);
        let layout = match layout {
            Ok((volume, head)) if sizeless => layout::check_length(job, &volume, &par2)
                .await
                .map(|()| (volume, head)),
            layout => layout,
        };
        match layout {
            Ok((volume, head)) => {
                // The first read can have had another signature than the proved bytes.
                if let Some(head) = head {
                    inputs[i].kind = proved_kind(&inputs[i].name, &head);
                }
                volumes.insert(i, volume);
            }
            // A sidecar may go missing; media files and archive volumes fail the release.
            Err(error @ Error::Missing(_))
                if !retry_header
                    && inputs[i].kind == Kind::Plain
                    && media::kind(&inputs[i].name).is_none() =>
            {
                tracing::warn!(file = %inputs[i].name, reason = %error, "dropping file");
                // Keep the cause for repair and for an inner NZB whose
                // earlier read exposed a misplaced article.
                if job.repair || remeasure.contains(&i) {
                    dropped_missing.get_or_insert(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
    // An obfuscated subject can look like a disposable sidecar until its
    // header verifies. Never let another output hide lost media or a volume.
    if !headers.is_empty() {
        for (set, _, file) in &par2.files {
            let Some(key) = set.and_then(|set| headers.remove(&(set, file.id, file.length))) else {
                continue;
            };
            match names::classify(&file.name) {
                Kind::Par2 => continue,
                // Even the protected name may hide an archive. A vanished
                // patch cannot establish that this was a disposable sidecar.
                Kind::Plain if media::kind(&file.name).is_none() || job.blocks(&file.name) => {
                    let head = layout::patch(job, &file.name, key).await?;
                    // A small patch can end inside the signature.
                    if ![
                        rar::RAR4_SIGNATURE,
                        rar::RAR5_SIGNATURE,
                        sevenzip::SIGNATURE,
                    ]
                    .iter()
                    .any(|sig| head.starts_with(sig) || sig.starts_with(&head))
                    {
                        continue;
                    }
                }
                _ => {}
            }
            return Err(lacks(&file.name));
        }
        if !headers.is_empty() {
            return Err(Error::Missing(
                "PAR2 cannot identify a repaired first article.".into(),
            ));
        }
    }
    // Set only now: a layout that failed above fails this step.
    at.layouts = Some(layouts_at);

    // Archive and split sets, keyed by kind and set name, volumes in name order.
    let mut sets: BTreeMap<(u8, String), Vec<(u32, usize)>> = BTreeMap::new();
    let mut outputs = Vec::new();
    for &i in &wanted {
        match &inputs[i].kind {
            Kind::Rar { set, volume } => {
                sets.entry((0, set.clone())).or_default().push((*volume, i));
            }
            Kind::SevenZip { set, volume } => {
                sets.entry((1, set.clone())).or_default().push((*volume, i));
            }
            Kind::Split { set, volume } => {
                sets.entry((2, set.clone())).or_default().push((*volume, i));
            }
            Kind::Par2 => {}
            Kind::Plain => {
                let origin = Origin {
                    source: inputs[i].source,
                    set: None,
                };
                outputs.extend(volumes.remove(&i).and_then(|v| plain(v, origin)));
            }
        }
    }
    // Releases first bodies no later step reads (PAR2, skipped files) before the
    // archive reads; wanted files keep theirs in `job.bodies`.
    let sources: Vec<NameSource> = inputs.iter().map(|input| input.source).collect();
    drop(inputs);
    job.step(Step::Archives, sets.len() + downstream);
    for ((kind, name), mut members) in sets {
        members.sort_unstable();
        let vols: Vec<Volume> = members
            .iter()
            .filter_map(|(_, i)| volumes.remove(i))
            .collect();
        let numbers: Vec<u32> = members.iter().map(|(n, _)| *n).collect();
        let archive = match kind {
            0 => ArchiveType::Rar5,
            1 => ArchiveType::SevenZip,
            _ => ArchiveType::Split,
        };
        let set = job.open_set(archive, 0, &[])?;
        let found = match kind {
            0 => rar_set(job, vols, set, !name.is_empty()).await?,
            1 => sevenzip_set(job, vols, &numbers, set).await?,
            _ => {
                let origin = Origin {
                    source: sources[members[0].1],
                    set,
                };
                split_set(vols, origin).into_iter().collect()
            }
        };
        outputs.extend(expand(job, found, 1).await?);
    }
    at.archives = Some(started.elapsed());
    if outputs.is_empty()
        && !job.inspected()
        && let Some(error) = dropped_missing
    {
        return Err(error);
    }
    Ok((outputs, dropped_missing))
}

/// Imports `nzb` into `category`. Non-media files with missing articles are left out;
/// missing media data, broken archives and media of the wrong kind fail the import.
/// Obfuscated names are replaced using `release`. Encrypted archives open with
/// `password`. Every provider request is counted in `progress`. At a 100 % sample,
/// `verifier` runs each output's first health check, returned by output index.
/// A job holding only an NZB file returns that file instead, as SABnzbd queues it.
#[allow(
    clippy::too_many_arguments,
    reason = "one caller; each is a separate input of the attempt"
)]
pub async fn import(
    client: &Arc<Client>,
    nzb: &Nzb,
    release: &str,
    category: &str,
    rules: &Rules,
    password: Option<&str>,
    progress: Arc<Progress>,
    verifier: Option<&dyn Verifier>,
    source: Option<(BlobId, i64)>,
    repair: bool,
    committed: &Committed,
) -> Result<Imported, Error> {
    let job = &job(client, rules, password, progress, None, source, repair);
    // A read after layout can disprove the listed order even with unique
    // IDs and consecutive numbers. Rebuild any archive members cut from
    // the old layout. Each file can trigger one measurement and one
    // exact header retry, even when several files share a message ID.
    // ponytail: finding one reordered file per pass can make traffic quadratic.
    // Cache measured layouts across passes if such jobs become common.
    let mut corrected = 0;
    loop {
        let result = attempt(job, nzb, release, category, rules, verifier, committed).await;
        let mut bodies = job.bodies();
        let new_header = bodies.header_lengths.len() > corrected;
        corrected = bodies.header_lengths.len();
        if !new_header && bodies.misplaced.is_empty() {
            return result;
        }
        if let Err(error) = &result
            && (bodies.other_failure || !matches!(error, Error::Missing(_)))
        {
            return result;
        }
        if !bodies.replan(nzb, new_header) {
            return result.and_then(|_| Err(misplaced(release)));
        }
    }
}

async fn attempt(
    job: &Arc<Job>,
    nzb: &Nzb,
    release: &str,
    category: &str,
    rules: &Rules,
    verifier: Option<&dyn Verifier>,
    committed: &Committed,
) -> Result<Imported, Error> {
    let started = Instant::now();
    let mut at = Timings::default();
    let (outputs, dropped_missing) =
        plan(job, nzb, rules.check_percent, started, &mut at, committed).await?;
    let [firsts_at, par2_at, layouts_at, sets_at] =
        [at.headers, at.par2, at.layouts, at.archives].map(Option::unwrap_or_default);

    if let Some(inner) = inner_nzb(job, &outputs).await? {
        return Ok(Imported::Nzb(inner));
    }
    let outputs = filter(outputs, job);
    let required = rules.owners.get(&category.to_lowercase());
    require(
        &outputs,
        required.map_or(&[], Vec::as_slice),
        dropped_missing,
    )?;
    let outputs = name(outputs, release, usize::MAX).await;
    let outputs = check_articles(job, outputs, rules.check_percent).await?;
    let check_at = started.elapsed();
    // Every article answered STAT just now; only the health check's reads remain.
    let verifier = verifier.filter(|_| rules.check_percent >= 100);
    let first_checks = verifier.map_or(0, |_| {
        let checkable = outputs
            .iter()
            .filter(|o| o.path.last().is_some_and(|n| media::is_checkable(n)))
            .count();
        FIRST_CHECK_REQUESTS * checkable
    });
    job.step(Step::Verifying, 2 * media_outputs(&outputs) + first_checks);
    ready(job, &outputs).await?;
    let ready_at = started.elapsed();
    let first_checks = match verifier {
        Some(verifier) => {
            let posted = nzb
                .files
                .iter()
                .filter_map(|f| f.date)
                .min()
                .map(|s| s.saturating_mul(1000));
            verify(job, &outputs, verifier, posted).await?
        }
        None => Vec::new(),
    };
    let ms = |from: Duration, to: Duration| {
        u64::try_from(to.saturating_sub(from).as_millis()).unwrap_or(u64::MAX)
    };
    let waits = *job.waits.lock().unwrap_or_else(PoisonError::into_inner);
    let wait_ms = |ns: u64| ns / 1_000_000;
    tracing::debug!(
        files = nzb.files.len(),
        firsts_ms = ms(Duration::ZERO, firsts_at),
        par2_ms = ms(firsts_at, par2_at),
        layouts_ms = ms(par2_at, layouts_at),
        sets_ms = ms(layouts_at, sets_at),
        check_ms = ms(sets_at, check_at),
        ready_ms = ms(check_at, ready_at),
        verify_ms = ms(ready_at, started.elapsed()),
        requests = job.progress.issued.load(Ordering::Relaxed),
        slot_ms = wait_ms(waits.budget),
        permit_ms = wait_ms(waits.permit),
        connection_ms = wait_ms(waits.connection),
        pipeline_ms = wait_ms(waits.pipeline),
        reply_ms = wait_ms(waits.latency),
        transfer_ms = wait_ms(waits.transfer),
        decode_ms = wait_ms(waits.decode),
        "import steps"
    );
    Ok(Imported::Files {
        outputs,
        checks: first_checks,
    })
}

/// The NZB file a job holds in place of a release: every file that is not blocked is an
/// NZB. `None` when the job holds anything else
/// (`infinidysk-lab:docs/import-policy.md` §5.2.1).
async fn inner_nzb(job: &Job, outputs: &[Output]) -> Result<Option<Vec<u8>>, Error> {
    let is_nzb = |name: &str| {
        name.rsplit_once('.')
            .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("nzb"))
    };
    let mut nzbs = Vec::new();
    for output in outputs {
        let Some(name) = output.path.last() else {
            continue;
        };
        if job.blocks(name) {
            continue;
        }
        if !is_nzb(name) {
            return Ok(None);
        }
        nzbs.push((name, &output.meta));
    }
    let (name, meta) = match nzbs[..] {
        [] => return Ok(None),
        [one] => one,
        _ => {
            return Err(Error::Unrepairable(
                "The download contains several NZB files; only one is supported.".to_owned(),
            ));
        }
    };
    if meta.size() > nzb::MAX_NZB {
        return Err(Error::Unrepairable(format!(
            "{name}: {}",
            nzb::Error::TooLarge
        )));
    }
    let data = Volume::of(name.clone(), meta)
        .read(job, 0, meta.size())
        .await?;
    Ok(Some(data))
}

fn path_of(name: &str) -> Vec<String> {
    name.split(['/', '\\'])
        .filter_map(names::sanitize)
        .collect()
}

/// A posted file whole; its volume has a single part.
fn plain(v: Volume, origin: Origin) -> Option<Output> {
    let path = path_of(&v.name);
    let part = v.parts.into_iter().next()?;
    (!path.is_empty()).then_some(Output {
        path,
        meta: FileMeta::Nzb(NzbFile {
            segments: part.segments,
            proof: part.proof,
        }),
        origin,
    })
}

fn split_set(vols: Vec<Volume>, origin: Origin) -> Option<Output> {
    let name = vols.first()?.name.clone();
    let (stem, _) = name.rsplit_once('.')?;
    let path = path_of(stem);
    let count = vols.len();
    let mut parts = Vec::with_capacity(count);
    for (i, v) in vols.into_iter().enumerate() {
        // Whole volumes always lie inside their own segments.
        parts.extend(v.part(0..v.size(), i + 1 < count).unwrap_or_default());
    }
    (!path.is_empty()).then_some(Output {
        path,
        meta: FileMeta::Multipart(MultipartFile { parts, crypt: None }),
        origin,
    })
}

#[cfg(test)]
mod tests;
