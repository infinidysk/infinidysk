//! Turns a parsed NZB into importable files: names from PAR2, segment layouts from yEnc
//! headers, archive members mapped onto volume segments, then filtering, a STAT sample
//! and media checks that fail releases the Arr should replace.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{StreamExt as _, stream};
use infinidysk_archive::crypt::{Derived, Encryption, Kdf};
use infinidysk_archive::{Format, rar, sevenzip};
use infinidysk_core::crypt::{BLOCK, Cipher, Crypt};
use infinidysk_core::trace::{self, Causes, Probe, Trace};
use infinidysk_core::{
    BlobId, ByteRange, FileMeta, FilePart, MultipartFile, NzbFile, Par2Proof, Segment, Segments,
    Slice, SlicedFile, media, name::fold, repair::Omitted,
};
use infinidysk_db::FirstCheck;
use infinidysk_nntp::{ArticleFuture, Articles, Body, Client, Expect, Workload};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::names::{self, Kind};
use crate::nzb::{self, Nzb};

mod inspect;

pub use inspect::{
    Access, ArchiveSet, ArchiveType, Encrypted, Failure, FailureKind, Inspected, Inspection,
    Inspector, Level, Timings,
};

/// Requests in flight per import, across all its steps.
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
/// Time left is not guessed before this share is done and this much time has passed.
const ETA_MIN_PERCENT: u8 = 3;
const ETA_MIN_ELAPSED: Duration = Duration::from_secs(5);
const ETA_MAX: Duration = Duration::from_hours(24);

/// What an import attempt is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Starting,
    Headers,
    Par2,
    Layouts,
    Archives,
    Checking,
    Verifying,
    Saving,
}

impl Step {
    const ALL: [Self; 8] = [
        Self::Starting,
        Self::Headers,
        Self::Par2,
        Self::Layouts,
        Self::Archives,
        Self::Checking,
        Self::Verifying,
        Self::Saving,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Starting => "Starting",
            Self::Headers => "Reading file headers",
            Self::Par2 => "Reading PAR2",
            Self::Layouts => "Measuring files",
            Self::Archives => "Reading archives",
            Self::Checking => "Checking articles",
            Self::Verifying => "Verifying media",
            Self::Saving => "Saving",
        }
    }
}

/// How far one import attempt got: provider requests answered against an estimate that
/// each step revises once it knows its own work.
#[derive(Debug)]
pub struct Progress {
    started: Instant,
    answered: AtomicU64,
    issued: AtomicU64,
    /// Global download slots this attempt's requests hold right now.
    held: Arc<AtomicUsize>,
    expected: AtomicU64,
    step: AtomicU8,
    /// Highest percent reported, so the shown value never goes back.
    shown: AtomicU8,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            answered: AtomicU64::new(0),
            issued: AtomicU64::new(0),
            held: Arc::default(),
            expected: AtomicU64::new(0),
            step: AtomicU8::new(Step::Starting as u8),
            shown: AtomicU8::new(0),
        }
    }
}

/// A point-in-time view of [`Progress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    /// 0 to 99; 100 is only reached by finishing.
    pub percent: u8,
    pub step: Step,
    /// Time left, once there is enough to go on.
    pub eta: Option<Duration>,
}

impl Progress {
    /// Provider requests answered so far.
    pub fn answered(&self) -> u64 {
        self.answered.load(Ordering::Relaxed)
    }

    /// Global download slots held by requests in flight; a request still waiting for a
    /// slot holds none.
    pub fn held(&self) -> usize {
        self.held.load(Ordering::Relaxed)
    }

    fn request(&self) {
        let issued = self.issued.fetch_add(1, Ordering::Relaxed) + 1;
        self.expected.fetch_max(issued, Ordering::Relaxed);
    }

    fn answer(&self) {
        self.answered.fetch_add(1, Ordering::Relaxed);
    }

    /// Enters `step`, expecting `remaining` more requests after those already sent.
    pub fn plan(&self, step: Step, remaining: usize) {
        self.step.store(step as u8, Ordering::Relaxed);
        let issued = self.issued.load(Ordering::Relaxed);
        self.expected
            .store(issued + remaining as u64, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> Snapshot {
        let step = Step::ALL[usize::from(self.step.load(Ordering::Relaxed))];
        let expected = self.expected.load(Ordering::Relaxed).max(1);
        let answered = self.answered().min(expected);
        let now = u8::try_from(answered * 100 / expected).map_or(99, |p| p.min(99));
        let percent = self.shown.fetch_max(now, Ordering::Relaxed).max(now);
        let elapsed = self.started.elapsed();
        let eta = (percent >= ETA_MIN_PERCENT && elapsed >= ETA_MIN_ELAPSED).then(|| {
            elapsed
                .mul_f64(f64::from(100 - percent) / f64::from(percent))
                .min(ETA_MAX)
        });
        Snapshot { percent, step, eta }
    }
}

/// Requests the article sample and the media checks take.
fn checks(segments: usize, media: usize, percent: u8) -> usize {
    media::sample(segments, percent).len() + 2 * media
}

/// What an import checks beyond the fixed policy.
#[derive(Debug, Clone)]
pub struct Rules {
    /// Share of segments the existence sample probes.
    pub check_percent: u8,
    /// Extra filename globs to drop.
    pub blocklist: Vec<String>,
    /// Media kinds the Arrs owning each lowercased category import.
    pub owners: HashMap<String, Vec<media::Kind>>,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            check_percent: media::SAMPLE_PERCENT,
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
    ids: Vec<String>,
    first: Option<First>,
    proof: Option<Par2Proof>,
}

/// What a job keeps of an article body: all of it, or its first bytes and its last ones,
/// where archive headers and the edges of members lie.
struct Held {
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
    fn whole(data: Bytes) -> Self {
        Self::cut(data, 0, 0)
    }

    /// `data`, of which later steps read only the first `head` bytes and those from
    /// `tail` on.
    fn cut(data: Bytes, head: usize, tail: usize) -> Self {
        let mut held = Self {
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

/// A file's first article: where yEnc places it. The job keeps its bytes.
#[derive(Clone)]
struct First {
    offset: u64,
    file_size: u64,
    total: Option<u32>,
    len: u64,
    /// For a RAR volume, where its scan reads next past this article; `None` keeps the
    /// file's last article whole.
    resume: Option<u64>,
}

impl First {
    /// Hands article `id`, the first of `segments`, to the job: whole, or for a later RAR
    /// volume posted in several articles only the bytes later steps read, its headers. A
    /// volume posted in one keeps it whole: its end is read too.
    fn keep(job: &Job, id: String, body: Body, segments: usize) -> Self {
        let len = body.data.len();
        let scan = scan(&body.data);
        let held = match &scan {
            Some(s) if s.later && segments > 1 => {
                let head = usize::try_from(s.read).map_or(len, |read| read.max(HEAD));
                Held::cut(body.data, head, len)
            }
            _ => Held::whole(body.data),
        };
        job.hold(id, held);
        Self {
            offset: body.offset,
            file_size: body.file_size,
            total: body.total,
            len: len as u64,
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
    next_sweep: usize,
}

impl Default for Bodies {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            next_sweep: SWEEP_EVERY,
        }
    }
}

impl Bodies {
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
    /// ([`Job::head`], [`Job::held`]) and by the next sweep ([`Job::step`], [`Job::hold`]).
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

    /// What the job keeps of the start of article `id`: at least [`HEAD`] bytes, or all.
    fn head(&self, id: &str) -> Bytes {
        self.bodies()
            .entries
            .get_mut(id)
            .map_or_else(Bytes::new, |held| {
                held.settle();
                held.head.clone()
            })
    }

    /// Bytes `range` of article `id` and its decoded length, when the job keeps them and
    /// no repair may replace the article.
    fn held(&self, id: &str, range: Range<u64>) -> Option<(Vec<u8>, u64)> {
        if self
            .client
            .may_repair(infinidysk_nntp::RepairKey::Article(id))
        {
            return None;
        }
        self.bodies().entries.get_mut(id).and_then(|held| {
            // Read first: a body still whole serves any range.
            let read = held.get(range).map(<[u8]>::to_vec);
            held.settle();
            Some((read?, held.len))
        })
    }

    /// Takes a request slot, traced from now until [`Job::done`].
    async fn slot(&self) -> (Option<tokio::sync::SemaphorePermit<'_>>, Probe) {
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
        Box::pin(async move {
            let cached = self.bodies().entries.get(id).and_then(Held::data).cloned();
            if let Some(data) = &cached
                && !self
                    .client
                    .may_repair(infinidysk_nntp::RepairKey::Article(id))
            {
                return Ok(data.clone());
            }
            let (_slot, probe) = self.slot().await;
            self.progress.request();
            let body = async {
                if let Some(body) = self.client.repaired(id, expect).await? {
                    return Ok(body.data);
                }
                if let Some(data) = cached {
                    return Ok(data);
                }
                let body = if self.inspected() {
                    self.client
                        .body_unremembered(id, Workload::Queue, Some(&probe), expect)
                        .await?
                } else {
                    self.client
                        .provider_body_with(id, Workload::Queue, Some(&probe), None, expect)
                        .await?
                };
                Ok(body.data)
            }
            .await;
            self.progress.answer();
            self.done(&probe);
            body
        })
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
            body?
                .map(|body| body.data)
                .ok_or(infinidysk_nntp::Error::NotFound)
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

/// The files of `nzb` before filtering and naming: first articles, PAR2 names, segment
/// layouts, then archive members, with the missing-data error of any dropped sidecar.
/// `at` gets the time each step ended; `percent` only sizes the progress estimate.
async fn plan(
    job: &Arc<Job>,
    nzb: &Nzb,
    percent: u8,
    started: Instant,
    at: &mut Timings,
) -> Result<(Vec<Output>, Option<Error>), Error> {
    let data: Vec<_> = nzb
        .files
        .iter()
        .filter(|f| names::classify(f.name()) != Kind::Par2)
        .collect();
    let rest = data.iter().filter(|f| f.segments.len() > 1).count()
        + checks(
            data.iter().map(|f| f.segments.len()).sum(),
            data.iter()
                .filter(|f| media::kind(f.name()).is_some())
                .count()
                .max(1),
            percent,
        );
    job.step(Step::Headers, nzb.files.len() + rest);
    let firsts = join_all(nzb.files.iter().map(|f| {
        let (job, id, n) = (Arc::clone(job), f.segments[0].id.clone(), f.segments.len());
        async move {
            let body = fetch(&job, &id, Some(0)).await?;
            Ok::<_, Error>(body.map(|body| First::keep(&job, id, body, n)))
        }
    }))
    .await
    .into_iter()
    .collect::<Result<Vec<_>, _>>()?;
    at.headers = Some(started.elapsed());

    job.step(Step::Par2, rest);
    let par2 = read_par2(job, nzb, &firsts).await?;
    at.par2 = Some(started.elapsed());
    let inputs: Vec<Input> = nzb
        .files
        .iter()
        .zip(firsts)
        .map(|(file, first)| {
            let matched = first.as_ref().and_then(|b| {
                let bytes = file.bytes();
                let whole_16k = b.len >= 16 << 10 || b.len == b.file_size;
                if b.offset != 0 || !whole_16k {
                    return None;
                }
                let hash = infinidysk_par2::hash_16k(&job.head(&file.segments[0].id));
                let mut matches = par2.iter().filter(|(_, _, f)| {
                    f.hash_16k == hash && f.length <= bytes && f.length * 100 >= bytes * 95
                });
                let first = matches.next()?;
                let others: Vec<_> = matches.collect();
                // Disagreeing candidates still name the file. A proof binds only when every
                // candidate carries the same one, and
                // prefix matching cannot choose between recovery sets.
                let agreed = others
                    .iter()
                    .all(|other| (other.1, &other.2) == (first.1, &first.2));
                let set = first
                    .0
                    .filter(|_| others.iter().all(|other| *other == first));
                Some((set, first.1, &first.2, agreed))
            });
            let name =
                matched.map_or_else(|| file.name().to_owned(), |(_, _, f, _)| f.name.clone());
            let kind = match (names::classify(&name), first.as_ref()) {
                (Kind::Par2, _) => Kind::Par2,
                (kind, None) => kind,
                (kind, Some(_)) => match (
                    kind,
                    infinidysk_archive::detect(&job.head(&file.segments[0].id)),
                ) {
                    (kind @ Kind::Rar { .. }, Some(Format::Rar4 | Format::Rar5)) => kind,
                    (Kind::Rar { .. }, _) => Kind::Plain,
                    (Kind::Plain, Some(Format::Rar4 | Format::Rar5)) => Kind::Rar {
                        set: String::new(),
                        volume: u32::MAX,
                    },
                    (kind, _) => kind,
                },
            };
            Input {
                name,
                source: if matched.is_some() {
                    NameSource::Par2
                } else {
                    NameSource::Subject
                },
                kind,
                ids: file.segments.iter().map(|s| s.id.clone()).collect(),
                first,
                proof: matched.and_then(|(set_id, slice_size, f, agreed)| {
                    agreed.then(|| proof(set_id, slice_size, f)).flatten()
                }),
            }
        })
        .collect();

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
    // Later steps read only wanted files again.
    if wanted.len() < inputs.len() {
        let keep: HashSet<&str> = wanted.iter().map(|&i| inputs[i].ids[0].as_str()).collect();
        job.bodies()
            .entries
            .retain(|id, _| keep.contains(id.as_str()));
    }
    let wanted_media = wanted
        .iter()
        .filter(|&&i| media::kind(&inputs[i].name).is_some())
        .count()
        .max(1);
    let wanted_segments: usize = wanted.iter().map(|&i| inputs[i].ids.len()).sum();
    let downstream = checks(wanted_segments, wanted_media, percent);
    job.step(
        Step::Layouts,
        wanted.iter().filter(|&&i| inputs[i].ids.len() > 1).count() + downstream,
    );
    let layouts = join_all(wanted.iter().map(|&i| {
        let job = Arc::clone(job);
        let input = &inputs[i];
        let (name, ids, first, proof) = (
            input.name.clone(),
            input.ids.clone(),
            input.first.clone(),
            input.proof.clone(),
        );
        let gap = nzb.files[i].gap;
        // RAR headers say how much of each volume the members use, so a volume cut short
        // fails when its sets are read.
        let archive = matches!(input.kind, Kind::Rar { .. });
        async move {
            let Some(first) = first else {
                // The first listed segment may be a later part: the NZB, not the
                // providers, lacks the start of the file.
                return Err(match fetch(&job, &ids[0], None).await? {
                    Some(b) if b.offset != 0 => lacks(&name),
                    _ => missing(&name),
                });
            };
            layout(&job, name, ids, first, proof, gap, archive).await
        }
    }))
    .await;
    let layouts_at = started.elapsed();
    let mut volumes: BTreeMap<usize, Volume> = BTreeMap::new();
    let mut dropped_missing = None;
    for (&i, layout) in wanted.iter().zip(layouts) {
        match layout {
            Ok(volume) => {
                volumes.insert(i, volume);
            }
            // A sidecar may go missing; media files and archive volumes fail the release.
            Err(error @ Error::Missing(_))
                if inputs[i].kind == Kind::Plain && media::kind(&inputs[i].name).is_none() =>
            {
                tracing::warn!(file = %inputs[i].name, reason = %error, "dropping file");
                // Only PAR2 routing needs its reason; without it SAB history is unchanged.
                if job.repair {
                    dropped_missing.get_or_insert(error);
                }
            }
            Err(error) => return Err(error),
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
    for ((kind, _), mut members) in sets {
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
            0 => rar_set(job, vols, set).await?,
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
) -> Result<Imported, Error> {
    let started = Instant::now();
    let job = &job(client, rules, password, progress, None, source, repair);
    let mut at = Timings::default();
    let (outputs, dropped_missing) = plan(job, nzb, rules.check_percent, started, &mut at).await?;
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

/// Runs `futures` concurrently, returning results in input order. Requests are bounded by
/// the job's budget in [`fetch`] and [`stat`], so nested calls do not multiply it.
/// At most [`WINDOW`] of them run at once.
async fn join_all<'a, T, F, I>(futures: I) -> Vec<T>
where
    I: IntoIterator<Item = F>,
    I::IntoIter: Send + 'a,
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    // Erased: a caller's borrowing closure held across `.await` defeats the `Send` proof.
    let mut pending: Box<dyn Iterator<Item = (usize, F)> + Send + 'a> =
        Box::new(futures.into_iter().enumerate());
    let mut set = JoinSet::new();
    let mut out: Vec<Option<T>> = Vec::new();
    loop {
        while set.len() < WINDOW {
            let Some((index, future)) = pending.next() else {
                break;
            };
            out.push(None);
            set.spawn(async move { (index, future.await) });
        }
        let Some(joined) = set.join_next().await else {
            break;
        };
        match joined {
            Ok((index, value)) => out[index] = Some(value),
            Err(error) => {
                if let Ok(panic) = error.try_into_panic() {
                    std::panic::resume_unwind(panic);
                }
            }
        }
    }
    out.into_iter()
        .map(|v| v.expect("tasks are never aborted and panics were re-raised"))
        .collect()
}

/// A body, or `None` when every provider lacks it or holds it corrupt. With `begin`, an
/// article for another part of the posted file counts as corrupt.
async fn fetch(job: &Job, id: &str, begin: Option<u64>) -> Result<Option<Body>, Error> {
    use infinidysk_nntp::Error as E;
    let expect = begin.map(Expect::at);
    let (_slot, probe) = job.slot().await;
    // After the slot: only the requests in flight can pass the budget.
    job.charge()?;
    job.progress.request();
    let body = if job.inspected() {
        job.client
            .body_unremembered(id, Workload::Queue, Some(&probe), expect)
            .await
    } else {
        job.client
            .body_with(id, Workload::Queue, Some(&probe), None, expect)
            .await
    };
    job.progress.answer();
    job.done(&probe);
    match body {
        Ok(body) => {
            job.received(body.data.len())?;
            Ok(Some(body))
        }
        Err(E::NotFound) => {
            job.missed(id);
            Ok(None)
        }
        Err(
            E::CrcMismatch { .. }
            | E::Yenc(_)
            | E::TooLarge
            | E::InvalidArgument(_)
            | E::Placement(_),
        ) => Ok(None),
        Err(error) => Err(Error::Retry(error)),
    }
}

/// Whether any provider has the article; inconclusive answers are retried.
async fn stat(job: &Job, id: &str) -> Result<bool, Error> {
    use infinidysk_nntp::Error as E;
    let (_slot, probe) = job.slot().await;
    let mut attempt = 0;
    let found = loop {
        job.progress.request();
        let found = job.client.stat(id, Workload::Queue, Some(&probe)).await;
        job.progress.answer();
        match found {
            Ok(()) => break Ok(true),
            Err(E::NotFound | E::InvalidArgument(_)) => break Ok(false),
            Err(error) => {
                attempt += 1;
                if attempt == STAT_ATTEMPTS {
                    break Err(Error::Retry(error));
                }
            }
        }
    };
    job.done(&probe);
    found
}

/// Files described by every PAR2 index file of the release, with their set's slice size;
/// the smallest recovery volume stands in when no index file describes any.
async fn read_par2(
    job: &Job,
    nzb: &Nzb,
    firsts: &[Option<First>],
) -> Result<Vec<(Option<infinidysk_par2::Id>, u64, infinidysk_par2::File)>, Error> {
    // PAR2 bodies are held whole.
    let par2 = |i: usize| {
        firsts[i].as_ref()?;
        job.bodies()
            .entries
            .get(&nzb.files[i].segments[0].id)
            .and_then(Held::data)
            .filter(|data| data.starts_with(PAR2_MAGIC))
            .cloned()
    };
    let mut candidates: Vec<usize> = (0..firsts.len()).filter(|&i| par2(i).is_some()).collect();
    candidates.sort_by_key(|&i| {
        let file = &nzb.files[i];
        (
            file.name().to_ascii_lowercase().contains(".vol"),
            file.segments.len(),
        )
    });
    let mut files: Vec<(Option<infinidysk_par2::Id>, u64, infinidysk_par2::File)> = Vec::new();
    let mut seen: HashMap<_, usize> = HashMap::new();
    let (mut articles, mut bytes) = (0, 0);
    let mut skipped = Vec::new();
    for i in candidates {
        let vol = nzb.files[i].name().to_ascii_lowercase().contains(".vol");
        if vol && !files.is_empty() {
            skipped.push(i);
            continue;
        }
        let mut reader = infinidysk_par2::Reader::default();
        let limit = PAR2_MAX_BYTES.min(PAR2_TOTAL_BYTES - bytes);
        if let Some(data) = par2(i)
            && !reader.push_bounded(&data, limit)
        {
            continue;
        }
        for segment in nzb.files[i]
            .segments
            .iter()
            .skip(1)
            .take(PAR2_MAX_ARTICLES - 1)
        {
            if reader.reached_recovery()
                || reader.buffered() >= PAR2_MAX_BYTES
                || articles >= PAR2_TOTAL_ARTICLES
            {
                break;
            }
            let Some(body) = fetch(job, &segment.id, None).await? else {
                break;
            };
            articles += 1;
            if !reader.push_bounded(&body.data, limit) {
                break;
            }
        }
        bytes += reader.buffered();
        let index = reader.index();
        for f in index.files {
            let key = (index.set_id, f.id);
            if let Some(&at) = seen.get(&key) {
                let previous = &mut files[at];
                // A copy without the IFSC or Main packet lacks slices or their size;
                // it does not disagree. The file ID binds the FileDesc name, so names
                // differ only by an optional UniFileN packet.
                let p = &previous.2;
                let compatible =
                    (previous.1 == index.slice_size || previous.1 == 0 || index.slice_size == 0)
                        && (p.hash, p.hash_16k, p.length) == (f.hash, f.hash_16k, f.length)
                        && (f.slices.is_empty() || p.slices.is_empty() || f.slices == p.slices);
                if compatible {
                    previous.1 = previous.1.max(index.slice_size);
                    if previous.2.slices.is_empty() {
                        previous.2.slices = f.slices;
                    }
                } else {
                    previous.0 = None;
                }
            } else {
                seen.insert(key, files.len());
                files.push((index.set_id, index.slice_size, f));
            }
        }
    }
    // A skipped recovery volume of a set no index described may describe a matching
    // file too; its already buffered header shows the set without a download.
    let known: Vec<_> = files.iter().filter_map(|f| f.0).collect();
    let unread = skipped.iter().any(|&i| {
        par2(i).is_some_and(|data| {
            data.get(32..48)
                .is_some_and(|set| !known.iter().any(|known| known[..] == *set))
        })
    });
    if unread {
        for file in &mut files {
            file.0 = None;
        }
    }
    Ok(files)
}

fn proof(
    set_id: Option<infinidysk_par2::Id>,
    slice_size: u64,
    f: &infinidysk_par2::File,
) -> Option<Par2Proof> {
    Some(Par2Proof {
        set_id,
        file_length: f.length,
        slice_size: u32::try_from(slice_size).ok()?,
        slice_md5: f.slices.iter().map(|s| s.md5).collect(),
        slice_crc32: f.slices.iter().map(|s| s.crc32).collect(),
        file_id: f.id,
        file_md5: f.hash,
        md5_16k: f.hash_16k,
    })
}

/// Decoded segment sizes. Posters split files into equal parts, so the first part's size
/// and the file size give every offset; the last segment's yEnc header confirms it. Some
/// posters write a wrong `=ybegin size=` but right offsets: a last segment ending past it
/// counts when the file is a RAR volume or matches its PAR2 length. `gap`: the NZB skips
/// part numbers.
async fn layout(
    job: &Arc<Job>,
    name: String,
    ids: Vec<String>,
    first: First,
    proof: Option<Par2Proof>,
    gap: bool,
    archive: bool,
) -> Result<Volume, Error> {
    let n = ids.len() as u64;
    let part = first.len;
    let total = first.file_size;
    let last = total
        .checked_sub(part * (n - 1))
        .filter(|&last| first.offset == 0 && last > 0 && last <= part);
    let proven = proof.as_ref().map(|p| p.file_length);
    let complete = |end: u64| end == total || proven == Some(end) || (archive && end > total);
    // Known short: measuring it would download every segment only to fail.
    let mut short = gap || first.total.is_some_and(|t| u64::from(t) > n);
    let tail = usize::try_from(n - 1).expect("segment count came from a Vec");
    let uniform = |ids: Vec<String>, last: u64| -> Vec<(String, u64)> {
        ids.into_iter()
            .zip(1..)
            .map(|(id, i)| (id, if i == n { last } else { part }))
            .collect()
    };
    // A RAR volume's last article: the headers closing the volume, from where its scan
    // resumes. Any other file's whole, since media structure reads (an MP4 `moov`) land
    // anywhere in it.
    let last_held = |b: Body| match first.resume {
        Some(resume) if archive => {
            let tail = tail_from(resume, b.offset, b.data.len());
            Held::cut(b.data, HEAD, tail)
        }
        _ => Held::whole(b.data),
    };
    let mut cached = Vec::new();
    let mut trusted = false;
    let sizes: Vec<(String, u64)> = match last {
        Some(last) if n == 1 => {
            trusted = true;
            ids.into_iter().map(|id| (id, last)).collect()
        }
        // No expected offset: a wrong part must reach `measure`, not look missing.
        _ if n > 1 && first.offset == 0 && (last.is_some() || archive || proven.is_some()) => {
            match (last, fetch(job, &ids[tail], None).await?) {
                (Some(last), Some(b))
                    if b.offset == part * (n - 1) && b.data.len() as u64 == last =>
                {
                    cached.push((ids[tail].clone(), last_held(b)));
                    trusted = true;
                    uniform(ids, last)
                }
                // The STAT check confirms the miss and drops the file.
                (Some(last), None) => uniform(ids, last),
                (_, Some(b))
                    if b.offset == part * (n - 1)
                        && (1..=part).contains(&(b.data.len() as u64))
                        && b.offset + b.data.len() as u64 > total
                        && complete(b.offset + b.data.len() as u64) =>
                {
                    tracing::debug!(file = name, claimed = total, "posted size disproved");
                    let last = b.data.len() as u64;
                    cached.push((ids[tail].clone(), last_held(b)));
                    trusted = true;
                    uniform(ids, last)
                }
                (_, b) => {
                    if (archive || proven.is_some())
                        && b.is_some_and(|b| b.offset + b.data.len() as u64 > total)
                    {
                        short = gap;
                    }
                    measure(job, &name, &ids, complete, short).await?
                }
            }
        }
        _ => measure(job, &name, &ids, complete, short).await?,
    };
    for (id, held) in cached {
        job.hold(id, held);
    }
    let end = sizes.iter().map(|&(_, size)| size).sum();
    let segments: Vec<Segment> = sizes
        .into_iter()
        .map(|(id, size)| Segment {
            id,
            size: u32::try_from(size).unwrap_or(u32::MAX),
            fallbacks: Vec::new(),
        })
        .collect();
    Ok(Volume::new(
        name,
        vec![FilePart {
            segments: Segments {
                items: segments,
                sizes_trusted: trusted,
                missing: Vec::new(),
                corrupt: Vec::new(),
            },
            offset: 0,
            data: ByteRange { start: 0, end },
            split_after: false,
            proof,
        }],
    ))
}

/// Sizes of unevenly split files, read from every segment's yEnc header and ordered by the
/// decoded offsets, not by the listing. Entries whose bytes others already hold (reposts,
/// extra entries), found or missing, are dropped: SABnzbd writes articles by offset and
/// ignores them too.
// ponytail: downloads every body of an unevenly split file once at import; read only the
// yEnc headers (or probe lazily while streaming) if such posts turn out to be common.
async fn measure(
    job: &Arc<Job>,
    name: &str,
    ids: &[String],
    complete: impl Fn(u64) -> bool,
    short: bool,
) -> Result<Vec<(String, u64)>, Error> {
    if short {
        return Err(lacks(name));
    }
    // Where each entry's article decodes to; `None` when no provider has a usable one.
    let bodies = join_all(ids.iter().map(|id| {
        let (job, id) = (Arc::clone(job), id.clone());
        async move {
            fetch(&job, &id, None)
                .await
                .map(|b| b.map(|b| (b.offset, b.data.len() as u64)))
        }
    }))
    .await
    .into_iter()
    .collect::<Result<Vec<_>, _>>()?;
    // The unused entries by decoded offset.
    let mut unused: HashMap<u64, BTreeSet<usize>> = HashMap::new();
    for (i, body) in bodies.iter().enumerate() {
        if let Some((offset, _)) = *body {
            unused.entry(offset).or_default().insert(i);
        }
    }
    // Whether an unused entry reaches past `end`: bytes before it are lacking.
    let beyond = |unused: &HashMap<u64, BTreeSet<usize>>, end: u64| {
        unused.iter().any(|(&offset, at)| {
            at.iter()
                .any(|&i| bodies[i].is_some_and(|(_, len)| offset + len > end))
        })
    };
    let mut sizes = Vec::with_capacity(ids.len());
    let (mut end, mut next) = (0, 0);
    loop {
        // Unused entries from the one listed after the last used, wrapping around.
        let listed = || {
            (next..ids.len()).chain(0..next).filter_map(|i| {
                let (offset, len) = bodies[i]?;
                unused[&offset].contains(&i).then_some((i, offset, len))
            })
        };
        // The only entry claiming a later place: most likely right where it is.
        let alone = |offset: u64| offset >= end && unused[&offset].len() == 1;
        // An entry that holds these bytes, preferring the one listed next.
        let mut found = unused
            .get(&end)
            .and_then(|at| at.range(next..).next().or_else(|| at.first()))
            .and_then(|&i| bodies[i].map(|(_, len)| (i, len)));
        // Else a provider served another part under some id; the others may hold the
        // right one. Asked in listed order: every entry whose place is in doubt, and of
        // those claiming a later place alone, only the first. A miss rules an entry out
        // at this place only; it may still hold the bytes of a later one. At the file's
        // end nothing is asked unless an unused entry reaches past it.
        if found.is_none() && (!complete(end) || beyond(&unused, end)) {
            let mut spare = true;
            for (i, offset, _) in listed() {
                if alone(offset) && !std::mem::take(&mut spare) {
                    continue;
                }
                if let Some(len) = copy_at(job, &ids[i], end).await? {
                    found = Some((i, len));
                    break;
                }
            }
        }
        let Some((i, len)) = found else {
            break;
        };
        if let Some(at) = bodies[i].and_then(|(offset, _)| unused.get_mut(&offset)) {
            at.remove(&i);
        }
        end += len;
        next = i + 1;
        sizes.push((ids[i].clone(), len));
    }
    if beyond(&unused, end) || !complete(end) {
        let lost = bodies.iter().any(Option::is_none);
        return Err(if lost { missing(name) } else { lacks(name) });
    }
    let repeats: usize = unused.values().map(BTreeSet::len).sum();
    if repeats > 0 {
        tracing::debug!(
            file = name,
            segments = repeats,
            "dropped segments that repeat other bytes"
        );
    }
    Ok(sizes)
}

/// The length of a copy of article `id` posted at `offset`, from any provider.
async fn copy_at(job: &Job, id: &str, offset: u64) -> Result<Option<u64>, Error> {
    Ok(fetch(job, id, Some(offset))
        .await?
        .filter(|b| b.offset == offset)
        .map(|b| b.data.len() as u64))
}

impl Volume {
    fn new(name: String, parts: Vec<FilePart>) -> Self {
        let starts = parts
            .iter()
            .scan(0, |start, p| {
                let at = *start;
                *start += p.data.end - p.data.start;
                Some(at)
            })
            .collect();
        Self {
            name,
            parts,
            starts,
            crypt: None,
            slices: Vec::new(),
        }
    }

    /// The file `meta` describes, read as `name`.
    fn of(name: String, meta: &FileMeta) -> Self {
        let (parts, crypt) = match meta {
            FileMeta::Nzb(f) => (
                vec![FilePart {
                    segments: f.segments.clone(),
                    offset: 0,
                    data: ByteRange {
                        start: 0,
                        end: f.segments.size(),
                    },
                    split_after: false,
                    proof: f.proof.clone(),
                }],
                None,
            ),
            FileMeta::Multipart(m) => (m.parts.clone(), m.crypt.clone()),
            FileMeta::Sliced(f) => return Self::sliced(name, f),
        };
        Self {
            crypt,
            ..Self::new(name, parts)
        }
    }

    /// The sliced file `f`, read as `name`.
    fn sliced(name: String, f: &SlicedFile) -> Self {
        let (mut slices, mut start, mut at) = (Vec::new(), 0, 0);
        for s in &f.slices {
            slices.push(Chain {
                start,
                at,
                crypt: s.crypt.clone(),
                skip: u64::from(s.skip),
            });
            start += s.size();
            at += s.posted();
        }
        let parts = f.slices.iter().flat_map(|s| s.parts.clone()).collect();
        Self {
            slices,
            ..Self::new(name, parts)
        }
    }

    /// Posted bytes, ciphertext when encrypted.
    fn size(&self) -> u64 {
        self.parts.iter().map(|p| p.data.end - p.data.start).sum()
    }

    /// Bytes [`Self::read`] returns.
    fn plain_size(&self) -> u64 {
        if let Some(last) = self.slices.last() {
            return last.start + last.crypt.size - last.skip;
        }
        self.crypt.as_ref().map_or_else(|| self.size(), |c| c.size)
    }

    /// For each part overlapping volume bytes `range`: the part and the overlap in the
    /// coordinates of its segments.
    fn overlaps(&self, range: Range<u64>) -> impl Iterator<Item = (&FilePart, Range<u64>)> {
        self.parts
            .iter()
            .zip(&self.starts)
            .filter_map(move |(p, &start)| {
                let end = start + (p.data.end - p.data.start);
                let (lo, hi) = (range.start.max(start), range.end.min(end));
                (lo < hi).then(|| (p, p.data.start + lo - start..p.data.start + hi - start))
            })
    }

    /// Bytes `offset..offset + len`, cut at the end of the file; decrypted when encrypted.
    async fn read(&self, job: &Job, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        if !self.slices.is_empty() {
            let end = offset.saturating_add(len).min(self.plain_size());
            let mut out = Vec::new();
            for (i, s) in self.slices.iter().enumerate() {
                let next = self
                    .slices
                    .get(i + 1)
                    .map_or_else(|| self.plain_size(), |n| n.start);
                let (lo, hi) = (offset.max(s.start), end.min(next));
                if lo < hi {
                    let from = lo - s.start + s.skip;
                    out.extend(self.read_chain(job, s.at, &s.crypt, from, hi - lo).await?);
                }
            }
            return Ok(out);
        }
        let Some(crypt) = &self.crypt else {
            return self.read_raw(job, offset, len).await;
        };
        self.read_chain(job, 0, crypt, offset, len).await
    }

    /// Plaintext `offset..offset + len` of the CBC chain whose ciphertext starts at
    /// posted offset `at`, cut at the chain's end.
    async fn read_chain(
        &self,
        job: &Job,
        at: u64,
        crypt: &Crypt,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, Error> {
        let end = offset.saturating_add(len).min(crypt.size);
        if offset >= end {
            return Ok(Vec::new());
        }
        // CBC: the block before the first one wanted is its IV.
        let block = offset - offset % BLOCK as u64;
        let from = block.saturating_sub(BLOCK as u64);
        let to = end.next_multiple_of(BLOCK as u64);
        let mut data = self.read_raw(job, at + from, to - from).await?;
        if (data.len() as u64) < to - from {
            return Err(Error::Missing(format!(
                "{}: archive volumes end before the encrypted file",
                self.name
            )));
        }
        let mut iv = crypt.iv;
        if block > 0 {
            iv.copy_from_slice(&data[..BLOCK]);
            data.drain(..BLOCK);
        }
        Cipher::new(&crypt.key).decrypt(&mut iv, &mut data);
        let within = usize::try_from(offset - block).expect("less than a block");
        let n = usize::try_from(end - offset).expect("read into memory");
        data.truncate(within + n);
        data.drain(..within);
        Ok(data)
    }

    /// Posted bytes `offset..offset + len`, cut at the end of the volume.
    async fn read_raw(&self, job: &Job, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        let end = offset.saturating_add(len).min(self.size());
        let mut out = Vec::new();
        for (part, range) in self.overlaps(offset..end) {
            let mut at = part.offset;
            for segment in &part.segments.items {
                let next = at
                    .checked_add(u64::from(segment.size))
                    .ok_or_else(|| failed("segment range overflow"))?;
                if next > range.start && at < range.end {
                    let from = range.start.max(at) - at;
                    let to = range.end.min(next) - at;
                    let begin = part.segments.sizes_trusted.then_some(at);
                    out.extend(
                        self.segment(job, segment, begin, part.proof.as_ref(), from..to)
                            .await?,
                    );
                }
                if next >= range.end {
                    break;
                }
                at = next;
            }
        }
        Ok(out)
    }

    /// Bytes `range` of one segment's body, fetched once per job.
    async fn segment(
        &self,
        job: &Job,
        segment: &Segment,
        begin: Option<u64>,
        proof: Option<&Par2Proof>,
        range: Range<u64>,
    ) -> Result<Vec<u8>, Error> {
        let slice = |data: &[u8]| {
            let r = usize::try_from(range.start).expect("within a segment in memory")
                ..usize::try_from(range.end).expect("within a segment in memory");
            data[r].to_vec()
        };
        if !segment.id.is_empty()
            && let Some((part, len)) = job.held(&segment.id, range.clone())
        {
            if len != u64::from(segment.size) {
                return Err(failed(format!(
                    "{}: segment sizes disagree with the yEnc headers",
                    self.name
                )));
            }
            return Ok(part);
        }
        let cached = !segment.id.is_empty()
            && job
                .bodies()
                .entries
                .get(&segment.id)
                .is_some_and(|held| held.data().is_some());
        let data = if job.inspected() && !cached && !segment.id.is_empty() {
            fetch(job, &segment.id, begin)
                .await?
                .ok_or_else(|| missing(&self.name))?
                .data
        } else {
            job.read(segment, begin.map(Expect::at), proof)
                .await
                .map_err(|error| match error {
                    infinidysk_nntp::Error::NotFound => {
                        job.missed(&segment.id);
                        missing(&self.name)
                    }
                    infinidysk_nntp::Error::CrcMismatch { .. }
                    | infinidysk_nntp::Error::Yenc(_)
                    | infinidysk_nntp::Error::TooLarge
                    | infinidysk_nntp::Error::InvalidArgument(_)
                    | infinidysk_nntp::Error::Placement(_) => missing(&self.name),
                    error => Error::Retry(error),
                })?
        };
        if data.len() as u64 != u64::from(segment.size) {
            return Err(failed(format!(
                "{}: segment sizes disagree with the yEnc headers",
                self.name
            )));
        }
        let out = slice(&data);
        if !segment.id.is_empty() {
            // A read between the kept ends of a cut article keeps it cut.
            let cut = job
                .bodies()
                .entries
                .get(&segment.id)
                .map_or(0..0, Held::dropped);
            job.hold(segment.id.clone(), Held::cut(data, cut.start, cut.end));
        }
        Ok(out)
    }

    /// Plaintext `range` of this encrypted volume as a slice: its ciphertext from the
    /// block holding `range.start`, seeded by the block before it. `None` when empty.
    async fn slice(&self, job: &Job, range: Range<u64>) -> Result<Option<Slice>, Error> {
        let Some(crypt) = &self.crypt else {
            return Err(failed(format!(
                "{}: the volume is not encrypted",
                self.name
            )));
        };
        if range.start >= range.end {
            return Ok(None);
        }
        if range.end > crypt.size {
            return Err(Error::Missing(format!(
                "{}: archive headers point past the end of the volume",
                self.name
            )));
        }
        let block = BLOCK as u64;
        let start = range.start - range.start % block;
        let iv = if start == 0 {
            crypt.iv
        } else {
            let seed = self.read_raw(job, start - block, block).await?;
            seed.try_into().map_err(|_| {
                Error::Missing(format!(
                    "{}: archive volumes end before the encrypted file",
                    self.name
                ))
            })?
        };
        let parts = self.part(start..range.end.next_multiple_of(block), false)?;
        Ok(Some(Slice {
            parts,
            crypt: Crypt {
                key: crypt.key.clone(),
                iv,
                size: range.end - start,
            },
            skip: u8::try_from(range.start - start).expect("less than one block"),
        }))
    }

    /// The parts covering volume bytes `range`, each cut to the segments it needs.
    fn part(&self, range: Range<u64>, split_after: bool) -> Result<Vec<FilePart>, Error> {
        if range.end > self.size() {
            return Err(Error::Missing(format!(
                "{}: archive headers point past the end of the volume",
                self.name
            )));
        }
        let pieces: Vec<_> = self.overlaps(range).collect();
        let count = pieces.len();
        Ok(pieces
            .into_iter()
            .enumerate()
            .map(|(i, (part, range))| {
                let mut at = part.offset;
                let (mut first, mut offset, mut last) = (None, 0, 0);
                for (s, segment) in part.segments.items.iter().enumerate() {
                    let next = at + u64::from(segment.size);
                    if first.is_none() && next > range.start {
                        (first, offset) = (Some(s), at);
                    }
                    last = s;
                    if next >= range.end {
                        break;
                    }
                    at = next;
                }
                FilePart {
                    segments: Segments {
                        items: part.segments.items[first.unwrap_or(last)..=last].to_vec(),
                        sizes_trusted: part.segments.sizes_trusted,
                        missing: Vec::new(),
                        corrupt: Vec::new(),
                    },
                    offset,
                    data: ByteRange {
                        start: range.start,
                        end: range.end,
                    },
                    split_after: split_after || i + 1 < count,
                    proof: part.proof.clone(),
                }
            })
            .collect())
    }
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

/// Checks a member's flags before it is imported. `encrypted` means with a scheme we
/// cannot decrypt.
fn streamable(name: &str, kind: &str, stored: bool, encrypted: bool) -> Result<(), Error> {
    if !stored {
        return Err(Error::Unsupported(format!(
            "{name}: compressed {kind} archives cannot be streamed; \
             only stored (uncompressed) archive contents are supported."
        )));
    }
    if encrypted {
        return Err(Error::Unsupported(format!(
            "{name}: {kind} encryption older than AES is not supported."
        )));
    }
    Ok(())
}

/// The key for `kdf` from the job's password, derived once per job off the runtime.
async fn key(job: &Job, name: &str, kdf: &Kdf) -> Result<Derived, Error> {
    let Some(password) = &job.password else {
        return Err(Error::Password(format!(
            "{name}: the archive is encrypted and the NZB has no password. \
             Add it to the NZB name as {{{{password}}}}."
        )));
    };
    let cell = Arc::clone(
        job.keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(kdf.clone())
            .or_default(),
    );
    let derived = cell
        .get_or_try_init(|| {
            let (kdf, password) = (kdf.clone(), password.clone());
            async move {
                let permit = DERIVATIONS
                    .acquire()
                    .await
                    .expect("DERIVATIONS is a static semaphore that is never closed");
                // A blocking task outlives a dropped caller (an inspection deadline, a
                // client that went away); this stops its rounds so it frees the slot.
                let stop = StopOnDrop::default();
                let flag = Arc::clone(&stop.0);
                match tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    kdf.derive_until(&password, &flag)
                })
                .await
                {
                    Ok(derived) => derived.map_err(|e| archive_error(name, &e)),
                    Err(e) => Err(failed(format!("{name}: key derivation failed: {e}"))),
                }
            }
        })
        .await?;
    Ok(derived.clone())
}

/// Sets its flag when dropped, which tells a key derivation to stop.
#[derive(Default)]
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// How to decrypt a member of plaintext `size` encrypted with `enc`.
async fn member_crypt(job: &Job, name: &str, enc: &Encryption, size: u64) -> Result<Crypt, Error> {
    let derived = key(job, name, &enc.kdf).await?;
    Ok(Crypt {
        key: derived.key.clone(),
        iv: enc.iv(&derived),
        size,
    })
}

struct Member {
    name: String,
    size: Option<u64>,
    stored: bool,
    encrypted: bool,
    /// From the first volume: the whole member is one CBC chain.
    crypt: Option<Encryption>,
    open: bool,
    parts: Vec<FilePart>,
    /// Non-empty chunks read from encrypted volumes: the scan they come from and their
    /// plaintext range there. They become slices only once the member is imported, so
    /// a member left out never reads the ciphertext that seeds a slice.
    chunks: Vec<(usize, Range<u64>)>,
}

async fn rar_set(
    job: &Arc<Job>,
    vols: Vec<Volume>,
    set: Option<usize>,
) -> Result<Vec<Output>, Error> {
    let scans = join_all(vols.into_iter().map(|vol| {
        let job = Arc::clone(job);
        // A wrong password fails the key (RAR5) or the header decode (RAR4).
        async move {
            scan_rar(&job, vol, set)
                .await
                .inspect_err(|error| job.lock(set, error))
        }
    }))
    .await
    .into_iter()
    .collect::<Result<Vec<_>, _>>()?;
    job.note_set(set, ArchiveSet::scanned);
    let mut scans = scans;
    // Repeated numbers are interleaved sets; member names keep them apart.
    if scans.iter().all(|(_, v, _)| v.number.is_some()) {
        scans.sort_by_key(|(_, v, _)| v.number);
    }

    let mut members: Vec<Member> = Vec::new();
    let mut headless = HashSet::new();
    for (index, (vol, _, entries)) in scans.iter().enumerate() {
        for e in entries {
            // An encrypted volume's offsets are plaintext; its chunk becomes a slice.
            let (part, chunk) = if vol.crypt.is_some() {
                let chunk = (e.data.start < e.data.end).then(|| (index, e.data.clone()));
                (Vec::new(), chunk)
            } else {
                (vol.part(e.data.clone(), e.split_after)?, None)
            };
            let opened = members
                .iter()
                .rposition(|m| e.split_before && m.open && m.name == e.name);
            let member = if let Some(i) = opened {
                &mut members[i]
            } else {
                // A continuation of a member no earlier volume opened.
                if e.split_before {
                    headless.insert(members.len());
                }
                members.push(Member {
                    name: e.name.clone(),
                    size: e.size,
                    stored: true,
                    encrypted: false,
                    crypt: e.crypt.clone(),
                    open: false,
                    parts: Vec::new(),
                    chunks: Vec::new(),
                });
                members.last_mut().expect("pushed above")
            };
            member.parts.extend(part);
            member.chunks.extend(chunk);
            member.stored &= e.stored;
            member.encrypted |= e.encrypted;
            member.open = e.split_after;
            member.size = e.size.or(member.size);
        }
    }

    let mut out = Vec::new();
    for (i, m) in members.into_iter().enumerate() {
        // A member never imported needs no streamable flags.
        if job.blocks(&m.name) {
            continue;
        }
        if m.open || headless.contains(&i) {
            // Like a missing sidecar: an incomplete plain non-media member is left out.
            let leaf = m.name.rsplit(['/', '\\']).next().unwrap_or(&m.name);
            if names::classify(leaf) == Kind::Plain && media::kind(leaf).is_none() {
                tracing::warn!(member = %m.name, reason = "RAR volumes are missing", "leaving out incomplete archive member");
                continue;
            }
            return Err(Error::Missing(format!(
                "{}: RAR volumes are missing",
                m.name
            )));
        }
        if m.encrypted {
            job.note_set(set, |s| s.seen(Encrypted::Data));
        }
        if let Err(error) = streamable(&m.name, "RAR", m.stored, m.encrypted && m.crypt.is_none()) {
            job.unreadable(set, error, &m.name, m.size)?;
            continue;
        }
        if !m.chunks.is_empty() {
            match sliced(&m) {
                Ok(()) => {
                    let mut slices = Vec::with_capacity(m.chunks.len());
                    for (index, range) in m.chunks {
                        slices.extend(scans[index].0.slice(job, range).await?);
                    }
                    let meta = FileMeta::Sliced(SlicedFile { slices });
                    let path = path_of(&m.name);
                    if !path.is_empty() {
                        out.push(Output {
                            path,
                            meta,
                            origin: Origin {
                                source: NameSource::ArchiveHeader,
                                set,
                            },
                        });
                    }
                }
                Err(Error::Unsupported(reason)) => {
                    job.unreadable(set, Error::Unsupported(reason), &m.name, m.size)?;
                }
                Err(error) => return Err(error),
            }
            continue;
        }
        let len: u64 = m.parts.iter().map(|p| p.data.len()).sum();
        let crypt = match (&m.crypt, m.size) {
            (Some(enc), Some(size)) if m.encrypted => {
                match member_crypt(job, &m.name, enc, size).await {
                    Ok(crypt) => {
                        job.unlocked(set, &enc.kdf);
                        Some(crypt)
                    }
                    Err(error) => {
                        job.unreadable(set, error, &m.name, m.size)?;
                        continue;
                    }
                }
            }
            _ => None,
        };
        // Encrypted data is padded to whole blocks.
        let posted = |size: u64| match &crypt {
            Some(_) => size.next_multiple_of(BLOCK as u64),
            None => size,
        };
        if (m.encrypted && crypt.is_none()) || m.size.is_some_and(|size| posted(size) != len) {
            return Err(Error::Missing(format!(
                "{}: RAR volumes are missing or inconsistent",
                m.name
            )));
        }
        let meta = MultipartFile {
            parts: m.parts,
            crypt,
        };
        let path = path_of(&m.name);
        if !path.is_empty() {
            out.push(Output {
                path,
                meta: FileMeta::Multipart(meta),
                origin: Origin {
                    source: NameSource::ArchiveHeader,
                    set,
                },
            });
        }
    }
    job.note_set(set, ArchiveSet::checked);
    Ok(out)
}

/// Checks that the member `m`, read from encrypted volumes, can be one slice per chunk.
/// Its RAR size is plaintext, so it is checked against the chunks' plaintext, not the
/// ciphertext that will back them.
fn sliced(m: &Member) -> Result<(), Error> {
    if m.encrypted {
        return Err(Error::Unsupported(format!(
            "{}: an encrypted RAR inside an encrypted archive is not supported; \
             only one layer of encryption can be streamed.",
            m.name
        )));
    }
    if !m.parts.is_empty() {
        return Err(Error::Unsupported(format!(
            "{}: the RAR volumes mix encrypted and plain archive members, which \
             cannot be streamed.",
            m.name
        )));
    }
    let size: u64 = m.chunks.iter().map(|(_, r)| r.end - r.start).sum();
    if m.size.is_some_and(|expected| expected != size) {
        return Err(Error::Missing(format!(
            "{}: RAR volumes are missing or inconsistent",
            m.name
        )));
    }
    Ok(())
}

async fn scan_rar(
    job: &Job,
    vol: Volume,
    set: Option<usize>,
) -> Result<(Volume, rar::Volume, Vec<rar::Entry>), Error> {
    let mut scanner = rar::Scanner::new();
    let mut entries = Vec::new();
    let (mut at, mut buf) = (0, Vec::new());
    loop {
        match scanner
            .next(at, &buf)
            .map_err(|e| archive_error(&vol.name, &e))?
        {
            rar::Step::Need { offset, len } => {
                // Volumes may end without an end-of-archive header.
                if offset >= vol.plain_size() {
                    break;
                }
                let have = buf.len() as u64;
                if offset == at && (have >= len || at + have >= vol.plain_size()) {
                    return Err(Error::Missing(format!(
                        "{}: RAR headers run past the end of the volume",
                        vol.name
                    )));
                }
                buf = vol.read(job, offset, len).await?;
                at = offset;
            }
            rar::Step::Entry(entry) => entries.push(entry),
            rar::Step::Key(kdf) => {
                job.note_set(set, |s| {
                    s.rar(scanner.format());
                    s.seen(Encrypted::Headers);
                });
                let derived = key(job, &vol.name, &kdf).await?;
                scanner.add_key(kdf, derived);
            }
            rar::Step::End { .. } => break,
        }
    }
    job.note_set(set, |s| s.rar(scanner.format()));
    let header = scanner.volume().clone();
    Ok((vol, header, entries))
}

fn archive_error(name: &str, error: &infinidysk_archive::Error) -> Error {
    match error {
        infinidysk_archive::Error::WrongPassword => {
            Error::Password(format!("{name}: wrong archive password."))
        }
        other => failed(format!("{name}: {other}")),
    }
}

async fn sevenzip_set(
    job: &Job,
    vols: Vec<Volume>,
    numbers: &[u32],
    set: Option<usize>,
) -> Result<Vec<Output>, Error> {
    let name = vols.first().map_or_default(|v| v.name.clone());
    if numbers.iter().enumerate().any(|(i, n)| *n as usize != i) {
        return Err(Error::Missing(format!("{name}: 7z volumes are missing")));
    }
    let starts: Vec<u64> = vols
        .iter()
        .scan(0, |start, v| {
            let s = *start;
            *start += v.size();
            Some(s)
        })
        .collect();
    let total = starts
        .last()
        .zip(vols.last())
        .map_or(0, |(s, v)| s + v.size());

    let mut reader = sevenzip::Reader::new();
    let (mut at, mut buf) = (0, Vec::new());
    let entries = loop {
        // A wrong password fails the header decode; 7z keys take any password.
        match reader
            .next(at, &buf)
            .map_err(|e| archive_error(&name, &e))
            .inspect_err(|error| job.lock(set, error))?
        {
            sevenzip::Step::Need { offset, len } => {
                if offset.saturating_add(len) > total || (offset == at && buf.len() as u64 >= len) {
                    return Err(Error::Missing(format!(
                        "{name}: 7z headers point past the end of the archive"
                    )));
                }
                buf.clear();
                for (v, &start) in vols.iter().zip(&starts) {
                    let end = start + v.size();
                    if end <= offset || start >= offset + len {
                        continue;
                    }
                    let from = offset.max(start) - start;
                    let to = (offset + len).min(end) - start;
                    buf.extend(v.read(job, from, to - from).await?);
                }
                at = offset;
            }
            sevenzip::Step::Key(kdf) => {
                job.note_set(set, |s| s.seen(Encrypted::Headers));
                let derived = key(job, &name, &kdf)
                    .await
                    .inspect_err(|error| job.lock(set, error))?;
                reader.add_key(kdf, derived);
            }
            sevenzip::Step::Done(entries) => break entries,
        }
    };
    job.note_set(set, ArchiveSet::scanned);

    let mut out = Vec::new();
    for e in entries {
        // Mapping an entry rescans every volume's segments and may not await, so a large
        // archive would otherwise run past the inspection deadline without a cancel point.
        tokio::task::consume_budget().await;
        if job.blocks(&e.name) {
            continue;
        }
        if e.encrypted {
            job.note_set(set, |s| s.seen(Encrypted::Data));
        }
        let parts = match e.data {
            Some(range) => {
                let mut parts = Vec::new();
                for (v, &start) in vols.iter().zip(&starts) {
                    let end = start + v.size();
                    if end <= range.start || start >= range.end {
                        continue;
                    }
                    let local = range.start.max(start) - start..range.end.min(end) - start;
                    parts.extend(v.part(local, range.end > end)?);
                }
                parts
            }
            None if e.size == 0 => Vec::new(),
            None => {
                if let Err(error) = streamable(&e.name, "7z", false, e.encrypted) {
                    job.unreadable(set, error, &e.name, Some(e.size))?;
                }
                continue;
            }
        };
        let crypt = match &e.crypt {
            Some(enc) => match member_crypt(job, &e.name, enc, e.size).await {
                Ok(crypt) => Some(crypt),
                Err(error) => {
                    job.unreadable(set, error, &e.name, Some(e.size))?;
                    continue;
                }
            },
            None => None,
        };
        let path = path_of(&e.name);
        if !path.is_empty() {
            out.push(Output {
                path,
                meta: FileMeta::Multipart(MultipartFile { parts, crypt }),
                origin: Origin {
                    source: NameSource::ArchiveHeader,
                    set,
                },
            });
        }
    }
    job.note_set(set, ArchiveSet::checked);
    Ok(out)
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

/// Archive levels inside the posted archives that are opened; deeper ones stay files.
const NESTED_DEPTH: usize = 3;

type Outputs<'a> = Pin<Box<dyn Future<Output = Result<Vec<Output>, Error>> + Send + 'a>>;

/// Archive sets keyed by kind, directory and set name, with numbered volumes.
type Sets = BTreeMap<(u8, Vec<String>, String), Vec<(u32, Volume)>>;

/// Replaces stored RAR and 7z archives among `outputs`, found at nesting `level`, with
/// their members, down to [`NESTED_DEPTH`].
fn expand(job: &Arc<Job>, outputs: Vec<Output>, level: usize) -> Outputs<'_> {
    Box::pin(async move {
        if level > NESTED_DEPTH {
            job.opaque(&outputs);
            return Ok(outputs);
        }
        let mut sets = Sets::new();
        let mut out = Vec::new();
        for o in outputs {
            let Some((leaf, dir)) = o.path.split_last() else {
                continue;
            };
            let encrypted = match &o.meta {
                FileMeta::Multipart(m) => m.crypt.is_some(),
                FileMeta::Sliced(_) => true,
                FileMeta::Nzb(_) => false,
            };
            let key = match names::classify(leaf) {
                Kind::Rar { set, volume } => Some((0, set, volume)),
                Kind::SevenZip { set, volume } => Some((1, set, volume)),
                _ => None,
            };
            // ponytail: of the archives inside encrypted members, only RAR volumes that
            // are each one CBC chain open (their members become slices); 7z sets and
            // archives inside sliced files stay files.
            if encrypted
                && (matches!(&o.meta, FileMeta::Sliced(_)) || !matches!(key, Some((0, ..))))
            {
                job.opaque(std::slice::from_ref(&o));
                out.push(o);
                continue;
            }
            let volume = Volume::of(o.path.join("/"), &o.meta);
            // A RAR volume must carry the signature; 7z continuation volumes have none.
            let key = match key {
                Some((0, set, n)) => {
                    let head = volume.read(job, 0, 8).await?;
                    matches!(
                        infinidysk_archive::detect(&head),
                        Some(Format::Rar4 | Format::Rar5)
                    )
                    .then_some((0, set, n))
                }
                key => key,
            };
            if let Some((kind, set, n)) = key {
                sets.entry((kind, dir.to_vec(), set))
                    .or_default()
                    .push((n, volume));
            } else {
                // An encrypted RAR name without the signature, e.g. a wrong password.
                if encrypted {
                    job.opaque(std::slice::from_ref(&o));
                }
                out.push(o);
            }
        }
        for ((kind, dir, _), mut members) in sets {
            members.sort_unstable_by_key(|(n, _)| *n);
            let numbers: Vec<u32> = members.iter().map(|(n, _)| *n).collect();
            let vols = members.into_iter().map(|(_, v)| v).collect();
            let archive = if kind == 0 {
                ArchiveType::Rar5
            } else {
                ArchiveType::SevenZip
            };
            let set = job.open_set(archive, level, &dir)?;
            let mut found = match kind {
                0 => rar_set(job, vols, set).await?,
                _ => sevenzip_set(job, vols, &numbers, set).await?,
            };
            for o in &mut found {
                o.path.splice(0..0, dir.iter().cloned());
            }
            out.extend(expand(job, found, level + 1).await?);
        }
        Ok(out)
    })
}

/// STATs a sample of the outputs' segments; after a confirmed miss outside media, samples
/// every output as well. An output with a miss is dropped, or fails the import when it is
/// media; the first miss in media ends the check.
async fn check_articles(
    job: &Arc<Job>,
    outputs: Vec<Output>,
    percent: u8,
) -> Result<Vec<Output>, Error> {
    // Each distinct segment once; archive members can share a volume's segments.
    let keys = outputs
        .iter()
        .map(|o| segment_keys(&o.meta, job.source))
        .collect::<Result<Vec<_>, _>>()?;
    let total = keys.iter().map(Vec::len).sum();
    let mut ids = Vec::with_capacity(total);
    let mut index = HashMap::with_capacity(total);
    let uses: Vec<Vec<usize>> = keys
        .into_iter()
        .map(|keys| {
            let mut used: Vec<usize> = keys
                .into_iter()
                .map(|id| {
                    *index.entry(id.clone()).or_insert_with(|| {
                        ids.push(id);
                        ids.len() - 1
                    })
                })
                .collect();
            used.dedup();
            used
        })
        .collect();
    drop(index);
    // Indexed by key: a set of every media segment cost more than the STATs.
    let mut fatal = vec![false; ids.len()];
    for (_, used) in outputs
        .iter()
        .zip(&uses)
        .filter(|(o, _)| o.path.last().and_then(|n| media::kind(n)).is_some())
    {
        for &k in used {
            fatal[k] = true;
        }
    }
    let mut first = media::sample(ids.len(), percent);
    first.extend(ids.iter().enumerate().filter_map(|(i, key)| {
        (match key {
            Checked::Omitted(_) => true,
            Checked::Named(id) => id.is_empty(),
        })
        .then_some(i)
    }));
    first.sort_unstable();
    first.dedup();
    job.step(Step::Checking, first.len() + 2 * media_outputs(&outputs));
    let mut missed = stat_all(job, &ids, &first, &fatal).await?;
    if !missed.is_empty() && !missed.iter().any(|&k| fatal[k]) {
        let probed: HashSet<usize> = first.into_iter().collect();
        let more: Vec<usize> = uses
            .iter()
            .flat_map(|u| {
                let n = u.len();
                media::spread(n, 1, 1, 2 + n / 100)
                    .into_iter()
                    .map(|s| u[s])
            })
            .filter(|k| !probed.contains(k))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        missed.extend(stat_all(job, &ids, &more, &fatal).await?);
    }
    let mut kept = Vec::with_capacity(outputs.len());
    let mut dropped = None;
    for (output, used) in outputs.into_iter().zip(&uses) {
        if !used.iter().any(|k| missed.contains(k)) {
            kept.push(output);
            continue;
        }
        let name = output.path.join("/");
        if output.path.last().and_then(|n| media::kind(n)).is_some() {
            return Err(missing(&name));
        }
        tracing::warn!(file = %name, reason = "articles missing on every provider", "dropping file");
        dropped.get_or_insert_with(|| missing(&name));
    }
    match dropped {
        Some(error) if kept.is_empty() => Err(error),
        _ => Ok(kept),
    }
}

/// A segment as the check names it, borrowed from the outputs: a release can list tens of
/// thousands of segments, and owning each id cost more than the few STATs it samples.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Checked<'a> {
    Named(&'a str),
    /// Boxed: omitted articles are rare, and a small key keeps the index small.
    Omitted(Box<Omitted>),
}

fn segment_keys(meta: &FileMeta, source: Option<(BlobId, i64)>) -> Result<Vec<Checked<'_>>, Error> {
    let spans: Vec<_> = meta
        .runs()
        .into_iter()
        .map(|r| (r.segments, r.offset, r.proof))
        .collect();
    let mut keys = Vec::with_capacity(spans.iter().map(|(s, _, _)| s.items.len()).sum());
    for (segments, mut at, proof) in spans {
        for segment in &segments.items {
            let key =
                Omitted::for_segment(source, segment, segments.sizes_trusted.then_some(at), proof)
                    .map_err(|_| {
                        Error::Retry(infinidysk_nntp::Error::Repair(
                            "invalid omitted article layout",
                        ))
                    })?;
            keys.push(key.map_or_else(
                || Checked::Named(&segment.id),
                |key| Checked::Omitted(Box::new(key)),
            ));
            at = at
                .checked_add(u64::from(segment.size))
                .ok_or_else(|| failed("segment range overflow"))?;
        }
    }
    Ok(keys)
}

/// Which of `probes`, indices into `ids`, are missing on every provider. Returns at the
/// first miss in `fatal`, which fails the import whatever the other probes find.
async fn stat_all(
    job: &Arc<Job>,
    ids: &[Checked<'_>],
    probes: &[usize],
    fatal: &[bool],
) -> Result<HashSet<usize>, Error> {
    // Owned indices: a closure over `&usize` makes the spawned import future fail `Send`.
    let mut pending = stream::iter(probes.iter().copied().enumerate().map(
        |(position, index)| async move {
            let found = match &ids[index] {
                Checked::Named(id) => stat(job, id).await,
                Checked::Omitted(key) => match job.omitted(key).await {
                    Ok(_) => Ok(true),
                    Err(infinidysk_nntp::Error::NotFound) => Ok(false),
                    Err(error) => Err(Error::Retry(error)),
                },
            };
            (position, index, found)
        },
    ))
    .buffer_unordered(CONCURRENCY);
    let mut missed = HashSet::new();
    let mut inconclusive: Option<(usize, Error)> = None;
    while let Some((position, index, found)) = pending.next().await {
        match found {
            Ok(true) => {}
            Ok(false) => {
                missed.insert(index);
                if fatal[index] {
                    return Ok(missed);
                }
            }
            Err(error) => {
                if inconclusive
                    .as_ref()
                    .is_none_or(|(first, _)| position < *first)
                {
                    inconclusive = Some((position, error));
                }
            }
        }
    }
    if let Some((_, error)) = inconclusive {
        return Err(error);
    }
    Ok(missed)
}

fn media_outputs(outputs: &[Output]) -> usize {
    outputs.iter().filter(|o| is_media(o)).count()
}

fn is_media(output: &Output) -> bool {
    output.path.last().and_then(|n| media::kind(n)).is_some()
}

/// Each output's first health check, by output index. Damage fails the import only for
/// media; another damaged file just gets no check.
async fn verify(
    job: &Job,
    outputs: &[Output],
    verifier: &dyn Verifier,
    posted: Option<i64>,
) -> Result<Vec<Option<FirstCheck>>, Error> {
    futures_util::future::try_join_all(outputs.iter().map(|output| async move {
        match verifier.verify(job, output, posted).await {
            Err(Error::Missing(_) | Error::Failed(_)) if !is_media(output) => Ok(None),
            result => result,
        }
    }))
    .await
}

/// Checks each media file's last segment and the container signature at its start.
async fn ready(job: &Arc<Job>, outputs: &[Output]) -> Result<(), Error> {
    let checks = join_all(
        outputs
            .iter()
            .filter(|o| o.path.last().and_then(|n| media::kind(n)).is_some())
            .map(|o| {
                let job = Arc::clone(job);
                let file = Volume::of(o.path.join("/"), &o.meta);
                async move { check_ready(&job, &file).await }
            }),
    )
    .await;
    checks.into_iter().collect()
}

async fn check_ready(job: &Job, file: &Volume) -> Result<(), Error> {
    let name = &file.name;
    if let Some((need, valid)) = signature(name)
        && !valid(&file.read(job, 0, need).await?)
    {
        let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
        if file.crypt.is_some() {
            return Err(failed(format!(
                "Not a valid {ext} file after decryption; the archive password is likely \
                 wrong: {name}"
            )));
        }
        return Err(failed(format!("Not a valid {ext} file: {name}")));
    }
    let size = file.plain_size();
    if size > 0 {
        file.read(job, size - 1, 1).await?;
    }
    Ok(())
}

/// How many leading bytes show a container's signature, and the check on them.
fn signature(name: &str) -> Option<(u64, Signature)> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "mkv" | "mk3d" | "mka" | "webm" => (4, |b| b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3])),
        "mp4" | "m4v" | "mov" | "m4a" | "m4b" => (8, |b| {
            b.len() == 8 && {
                let size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
                (size >= 8 || size <= 1) && b[4..].iter().all(|c| (0x20..=0x7E).contains(c))
            }
        }),
        "ts" => (189, |b| b.len() == 189 && b[0] == 0x47 && b[188] == 0x47),
        "m2ts" | "mts" => (197, |b| b.len() == 197 && b[4] == 0x47 && b[196] == 0x47),
        _ => return None,
    })
}

type Signature = fn(&[u8]) -> bool;

/// Drops blocked files and video samples.
fn filter(outputs: Vec<Output>, job: &Job) -> Vec<Output> {
    let video_size = |o: &Output| {
        o.path
            .last()
            .filter(|n| names::is_video(n))
            .map(|_| o.meta.size())
    };
    let largest = outputs.iter().filter_map(video_size).max().unwrap_or(0);
    outputs
        .into_iter()
        .filter(|output| {
            let (file, dirs) = output.path.split_last().expect("paths are never empty");
            if job.blocks(file) {
                return false;
            }
            let Some(size) = video_size(output) else {
                return true;
            };
            let in_sample_dir = dirs
                .iter()
                .any(|d| d.eq_ignore_ascii_case("sample") || d.eq_ignore_ascii_case("samples"));
            let stem = file.rsplit_once('.').map_or(file.as_str(), |(s, _)| s);
            let small = size.saturating_mul(SAMPLE_FRACTION) < largest;
            !(in_sample_dir || (names::is_sample(stem) && small))
        })
        .collect()
}

/// Fails unless some file is of a kind the category's Arr imports; no kinds means any.
/// Video Arrs cannot import full Blu-ray or DVD discs: they pick a stream, often an extra.
/// Otherwise a `dropped` missing file stands in for the failure: it may have been the
/// wanted media under an obfuscated name.
fn require(outputs: &[Output], kinds: &[media::Kind], dropped: Option<Error>) -> Result<(), Error> {
    let disc = |o: &Output| {
        o.path.split_last().is_some_and(|(_, dirs)| {
            dirs.iter()
                .any(|d| d.eq_ignore_ascii_case("BDMV") || d.eq_ignore_ascii_case("VIDEO_TS"))
        })
    };
    if kinds.contains(&media::Kind::Video) && outputs.iter().any(disc) {
        return Err(Error::Unrepairable(
            "Full disc releases are not supported.".to_owned(),
        ));
    }
    if outputs.is_empty() {
        return Err(
            dropped.unwrap_or_else(|| Error::Unrepairable("No importable files found.".to_owned()))
        );
    }
    if kinds.is_empty()
        || outputs
            .iter()
            .filter_map(|o| o.path.last())
            .any(|n| kinds.iter().any(|&k| media::fits(n, k)))
    {
        return Ok(());
    }
    if let Some(error) = dropped {
        return Err(error);
    }
    let wanted: Vec<&str> = [
        (media::Kind::Video, "video"),
        (media::Kind::Audio, "audio"),
        (media::Kind::Book, "book"),
    ]
    .into_iter()
    .filter(|(k, _)| kinds.contains(k))
    .map(|(_, word)| word)
    .collect();
    let message = format!("No {} files found.", wanted.join(" or "));
    // A name PAR2 could not resolve may hide the wanted media; damage that kept PAR2 from
    // naming it stays eligible for repair.
    let unresolved = outputs
        .iter()
        .filter_map(|o| o.path.last())
        .any(|n| names::is_obfuscated(n.rsplit_once('.').map_or(n.as_str(), |(stem, _)| stem)));
    Err(if unresolved {
        Error::Failed(message)
    } else {
        Error::Unrepairable(message)
    })
}

/// Renames obfuscated videos and gives duplicate paths a ` (n)` suffix. Deobfuscates the
/// whole list before limiting the output, yielding so inspections can time out.
async fn name(outputs: Vec<Output>, release: &str, limit: usize) -> Vec<Output> {
    let mut kept = outputs;
    deobfuscate(&mut kept, release).await;
    let mut taken = HashSet::new();
    let mut out = Vec::new();
    for mut output in kept.into_iter().take(limit) {
        tokio::task::consume_budget().await;
        let base = output.path.last().cloned().unwrap_or_default();
        let mut n = 1;
        // Case-insensitive, as Windows clients see the tree.
        while !taken.insert(fold(&output.path.join("/"))) {
            tokio::task::consume_budget().await;
            n += 1;
            let renamed = match base.rsplit_once('.') {
                Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
                _ => format!("{base} ({n})"),
            };
            if let Some(file) = output.path.last_mut() {
                *file = renamed;
            }
        }
        out.push(output);
    }
    out
}

/// Names obfuscated videos, and files sharing their stem such as subtitles, after the
/// nearest folder with a readable name, or the release.
async fn deobfuscate(outputs: &mut [Output], release: &str) {
    let mut renames: Vec<(Vec<String>, String, String)> = Vec::new();
    for output in outputs.iter() {
        tokio::task::consume_budget().await;
        let (file, dirs) = output.path.split_last().expect("paths are never empty");
        let Some((stem, _)) = file.rsplit_once('.') else {
            continue;
        };
        if names::is_video(file) && names::is_obfuscated(stem) {
            let name = dirs
                .iter()
                .rev()
                .find(|d| !names::is_obfuscated(d))
                .map_or(release, String::as_str);
            renames.push((dirs.to_vec(), format!("{stem}."), name.to_owned()));
        }
    }
    for output in outputs {
        tokio::task::consume_budget().await;
        let (file, dirs) = output.path.split_last_mut().expect("paths are never empty");
        for (dir, prefix, name) in &renames {
            tokio::task::consume_budget().await;
            if dir == dirs && file.starts_with(prefix.as_str()) {
                *file = format!("{name}.{}", &file[prefix.len()..]);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const POSTED: Origin = Origin {
        source: NameSource::Subject,
        set: None,
    };

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/../archive/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn held_bodies_serve_only_the_bytes_they_keep() {
        let data: Bytes = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let tail = 100_000 - TAIL;
        let held = Held::cut(Bytes::copy_from_slice(&data), HEAD, tail);
        assert_eq!(held.len, 100_000);
        assert_eq!(held.head.len() + held.tail.len(), HEAD + TAIL);
        assert!(held.data().is_none());
        assert_eq!(held.get(0..8), Some(&data[..8]));
        let tail = tail as u64;
        assert_eq!(
            held.get(tail..tail + 14),
            Some(&data[100_000 - TAIL..][..14])
        );
        assert_eq!(held.get(99_986..100_000), Some(&data[99_986..]));
        let edge = HEAD as u64;
        assert_eq!(held.get(edge - 1..edge + 1), None);
        assert_eq!(held.get(tail - 1..tail + 1), None);
        let head_only = Held::cut(Bytes::copy_from_slice(&data), HEAD, 100_000);
        assert_eq!(head_only.get(99_999..100_000), None);
        assert!(head_only.data().is_none());
        // Nothing between the ends: the body stays whole.
        let short = Held::cut(Bytes::copy_from_slice(&data), HEAD, HEAD);
        assert_eq!(short.data(), Some(&data));
    }

    #[test]
    fn a_body_the_cache_also_holds_is_cut_only_once_the_cache_lets_go() {
        let data: Bytes = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        // A whole body as the network decodes it, and the cache's handle to it.
        let body = Bytes::from(data.to_vec());
        let cached = body.clone();
        let mut held = Held::cut(body, HEAD, 100_000 - TAIL);
        held.settle();
        assert_eq!(held.data(), Some(&data), "kept whole, no copy of its ends");
        assert_eq!(held.head.as_ptr(), cached.as_ptr());
        assert_eq!(held.get(50_000..50_010), Some(&data[50_000..50_010]));
        drop(cached);
        held.settle();
        assert!(held.data().is_none());
        assert_eq!(held.head.len() + held.tail.len(), HEAD + TAIL);
        assert_eq!(held.get(99_990..100_000), Some(&data[99_990..]));
    }

    #[test]
    fn only_later_volumes_keep_just_their_ends() {
        for (name, later) in [
            ("Rar4.multi.part01.rar", false),
            ("Rar4.multi.part02.rar", true),
            ("Rar5.multi.none.part01.rar", false),
            ("Rar5.multi.none.part03.rar", true),
        ] {
            let data = fixture(name);
            // The headers decide; an obfuscated name says nothing. The first article of a
            // volume posted in several.
            let head = &data[..4_000];
            assert_eq!(later_volume(head), later, "{name}");
        }
        // Only RAR volumes are cut: other sets are read as on main.
        assert!(scan(&[0; 64]).is_none());
        // Nor volumes whose member is itself an archive volume.
        let same = rar5_member_renamed(&fixture("Rar5.multi.none.part03.rar"), "plain1.bin");
        assert!(
            later_volume(&same[..4_000]),
            "the renamed header still scans"
        );
        for inner in ["inner1.rar", "dd/in1.rar", "abc.7z.001", "inner1.r00"] {
            let data = rar5_member_renamed(&fixture("Rar5.multi.none.part03.rar"), inner);
            assert!(scan(&data[..4_000]).is_none(), "{inner}");
        }
        assert!(scan(PAR2_MAGIC).is_none());
    }

    /// `data`, a RAR5 volume whose member `stored.bin` is renamed to `name` of the same
    /// length, with its header CRC fixed.
    fn rar5_member_renamed(data: &[u8], name: &str) -> Vec<u8> {
        const OLD: &[u8] = b"stored.bin";
        assert_eq!(name.len(), OLD.len());
        let mut data = data.to_vec();
        let at_name = data.windows(OLD.len()).position(|w| w == OLD).unwrap();
        // The header holding the name: its CRC covers its size field and the header.
        let covered = |data: &[u8], at: usize| {
            let (mut size, mut n) = (0, 0);
            while data[at + 4 + n] & 0x80 != 0 {
                size |= usize::from(data[at + 4 + n] & 0x7f) << (7 * n);
                n += 1;
            }
            size |= usize::from(data[at + 4 + n]) << (7 * n);
            at + 4..at + 5 + n + size
        };
        let at = (8..at_name)
            .find(|&at| {
                let r = covered(&data, at);
                r.end > at_name
                    && r.end <= data.len()
                    && infinidysk_yenc::crc32(0, &data[r])
                        == u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
            })
            .unwrap();
        data[at_name..at_name + OLD.len()].copy_from_slice(name.as_bytes());
        let crc = infinidysk_yenc::crc32(0, &data[covered(&data, at)]);
        data[at..at + 4].copy_from_slice(&crc.to_le_bytes());
        data
    }

    fn later_volume(head: &[u8]) -> bool {
        scan(head).is_some_and(|s| s.later)
    }

    #[test]
    fn the_scan_of_a_later_volume_resumes_where_its_member_chunk_ends() {
        for name in ["Rar4.multi.part02.rar", "Rar5.multi.none.part03.rar"] {
            let data = fixture(name);
            let s = scan(&data[..4_000]).unwrap();
            let rar::Step::Entry(e) = rar::Scanner::new().next(0, &data).unwrap() else {
                panic!("{name} opens with a member")
            };
            assert!(s.later);
            assert_eq!(s.resume, e.data.end, "{name}");
            assert!(s.read <= e.data.start + 64, "{name}: {} read", s.read);
        }
    }

    /// Clears `clear` in the flags of the RAR4 block at `at` and fixes its header CRC.
    fn rar4_clear_flags(data: &mut [u8], at: usize, clear: u16) {
        let flags = u16::from_le_bytes([data[at + 3], data[at + 4]]) & !clear;
        data[at + 3..at + 5].copy_from_slice(&flags.to_le_bytes());
        let size = usize::from(u16::from_le_bytes([data[at + 5], data[at + 6]]));
        let crc = (infinidysk_yenc::crc32(0, &data[at + 2..at + size]) & 0xffff) as u16;
        data[at..at + 2].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn a_rar_volume_is_later_only_when_its_first_member_continues_into_the_next_article() {
        // RAR 2.x never sets the main header's first-volume flag (0x0100): the first
        // volume is still not later.
        let mut first = fixture("Rar4.multi.part01.rar");
        rar4_clear_flags(&mut first, 7, 0x0100);
        let mut scanner = rar::Scanner::new();
        assert!(matches!(
            scanner.next(0, &first[..4_000]),
            Ok(rar::Step::Entry(_))
        ));
        assert!(!scanner.volume().first, "the fixture now reads as RAR 2.x");
        assert!(!later_volume(&first[..4_000]));

        // A later volume opening with a new member, not the rest of one: its header is
        // read again for the member's first health check.
        let mut later = fixture("Rar4.multi.part02.rar");
        let main = usize::from(u16::from_le_bytes([later[12], later[13]]));
        rar4_clear_flags(&mut later, 7 + main, 0x0001);
        assert!(!later_volume(&later[..4_000]));

        // The continued member ends inside this article: the next member's header follows
        // within it, past what a cut article would keep.
        let whole = fixture("Rar4.multi.part02.rar");
        assert!(later_volume(&whole[..4_000]));
        assert!(!later_volume(&whole));
    }

    /// Plans `files` posted in `article`-byte articles from a loopback server.
    async fn plan_posted(
        files: &[(String, Vec<u8>)],
        article: usize,
    ) -> (
        infinidysk_testkit::LoopbackServer,
        Arc<Job>,
        Nzb,
        Vec<Output>,
    ) {
        plan_cached(files, article, None).await
    }

    /// [`plan_posted`] with every body a provider serves also held in `cache`, as the
    /// segment cache does.
    async fn plan_cached(
        files: &[(String, Vec<u8>)],
        article: usize,
        cache: Option<Arc<Mutex<Vec<Bytes>>>>,
    ) -> (
        infinidysk_testkit::LoopbackServer,
        Arc<Job>,
        Nzb,
        Vec<Output>,
    ) {
        use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use infinidysk_testkit::{LoopbackServer, post};

        let mut articles = Vec::new();
        let mut nzb = Nzb::default();
        for (i, (name, data)) in files.iter().enumerate() {
            let posted = post(&format!("v{i}"), name, data, article);
            nzb.files.push(nzb::File {
                subject: name.clone(),
                date: None,
                segments: posted
                    .iter()
                    .zip(1..)
                    .map(|(a, number)| nzb::Segment {
                        id: a.message_id.clone(),
                        bytes: u32::try_from(article).unwrap(),
                        number,
                    })
                    .collect(),
                gap: false,
            });
            articles.extend(posted);
        }
        let server = LoopbackServer::start(articles).await.unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let client = Arc::new(Client::new([Provider {
            pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
            key: "test".to_owned(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]));
        if let Some(cache) = cache {
            client.set_sink(Box::new(move |_, _, body, _| {
                cache.lock().unwrap().push(body.data.clone());
            }));
        }
        let job = job(
            &client,
            &Rules::default(),
            None,
            Arc::default(),
            None,
            None,
            false,
        );
        let (outputs, _) = plan(&job, &nzb, 0, Instant::now(), &mut Timings::default())
            .await
            .unwrap();
        (server, job, nzb, outputs)
    }

    /// Bytes the job holds now.
    fn held_bytes(job: &Job) -> usize {
        job.bodies()
            .entries
            .values()
            .map(|held| held.head.len() + held.tail.len())
            .sum()
    }

    /// Bytes the job holds after a sweep.
    fn kept(job: &Job) -> usize {
        job.sweep();
        held_bytes(job)
    }

    fn ranges(output: &Output) -> Vec<(u64, u64)> {
        let FileMeta::Multipart(m) = &output.meta else {
            panic!("a set member is multipart")
        };
        m.parts.iter().map(|p| (p.data.start, p.data.end)).collect()
    }

    #[tokio::test]
    async fn a_rar_set_keeps_only_the_ends_of_articles_read_for_headers() {
        // Two articles per volume; the first longer than its kept start.
        const ARTICLE: usize = 60_000;
        let vols: Vec<_> = (1..=3)
            .map(|i| {
                (
                    format!("q7x2m9p4{i}"),
                    fixture(&format!("Rar5.multi.none.part0{i}.rar")),
                )
            })
            .collect();
        let (server, job, nzb, outputs) = plan_posted(&vols, ARTICLE).await;

        let [output] = &outputs[..] else {
            panic!("one member")
        };
        assert_eq!(
            ranges(output),
            [(44, 100_044), (45, 100_045), (49, 100_049)]
        );
        // Each volume's first and last article, once.
        assert_eq!(server.body_commands(), 6);
        // The member starts in the first volume's first article, kept whole; later
        // volumes keep the start of theirs. Last articles shorter than both ends stay whole.
        let lasts: usize = vols.iter().map(|(_, v)| v.len() - ARTICLE).sum();
        assert_eq!(kept(&job), ARTICLE + 2 * HEAD + lasts);

        // A reader of whole bodies gets the whole article, read again.
        let id = &nzb.files[1].segments[0].id;
        let body = job.body(id, None).await.unwrap();
        assert_eq!(body.as_ref(), &vols[1].1[..ARTICLE]);
        assert_eq!(server.body_commands(), 7);
    }

    #[tokio::test]
    async fn a_read_between_the_kept_ends_leaves_the_article_cut() {
        const ARTICLE: usize = 60_000;
        let vols: Vec<_> = (1..=3)
            .map(|i| {
                (
                    format!("q7x2m9p4{i}"),
                    fixture(&format!("Rar5.multi.none.part0{i}.rar")),
                )
            })
            .collect();
        let (server, job, _, outputs) = plan_posted(&vols, ARTICLE).await;
        let kept_before = kept(&job);
        let member = Volume::of(outputs[0].path.join("/"), &outputs[0].meta);
        // Member byte 130,000 is volume 2's byte 30,045: inside its first article, past
        // the kept start.
        let read = member.read(&job, 130_000, 10).await.unwrap();
        assert_eq!(read, vols[1].1[30_045..30_055]);
        assert_eq!(server.body_commands(), 7);
        assert_eq!(
            kept(&job),
            kept_before,
            "the refetched article is cut again"
        );
    }

    #[tokio::test]
    async fn a_later_volume_posted_in_one_article_stays_whole() {
        // One article per volume; the last volume ends with its member chunk, no
        // end-of-archive block.
        let mut vols: Vec<_> = (1..=3)
            .map(|i| {
                (
                    format!("q7x2m9p4{i}"),
                    fixture(&format!("Rar5.multi.none.part0{i}.rar")),
                )
            })
            .collect();
        let last = &mut vols[2].1;
        let rar::Step::Entry(e) = rar::Scanner::new().next(0, last).unwrap() else {
            panic!("the volume opens with a member")
        };
        last.truncate(usize::try_from(e.data.end).unwrap());
        let (server, job, _, outputs) = plan_posted(&vols, 200_000).await;
        assert_eq!(server.body_commands(), 3);
        let member = Volume::of(outputs[0].path.join("/"), &outputs[0].meta);
        check_ready(&job, &member).await.unwrap();
        assert_eq!(
            server.body_commands(),
            3,
            "the last byte is read from the kept article"
        );
    }

    #[tokio::test]
    async fn articles_the_segment_cache_holds_are_not_copied_until_it_lets_go() {
        const ARTICLE: usize = 60_000;
        let vols: Vec<_> = (1..=3)
            .map(|i| {
                (
                    format!("q7x2m9p4{i}"),
                    fixture(&format!("Rar5.multi.none.part0{i}.rar")),
                )
            })
            .collect();
        let cache = Arc::new(Mutex::new(Vec::new()));
        let (server, job, nzb, outputs) =
            plan_cached(&vols, ARTICLE, Some(Arc::clone(&cache))).await;
        assert_eq!(outputs.len(), 1);
        assert_eq!(server.body_commands(), 6);
        // Every body is the cache's allocation: the job adds no bytes of its own.
        let whole: usize = vols.iter().map(|(_, v)| v.len()).sum();
        assert_eq!(kept(&job), whole);
        {
            let cached = cache.lock().unwrap();
            assert!(job.bodies().entries.values().all(|held| {
                held.data()
                    .is_some_and(|data| cached.iter().any(|c| c.as_ptr() == data.as_ptr()))
            }));
        }
        // The cache lets go. A reader of whole bodies still gets one the job holds whole.
        cache.lock().unwrap().clear();
        let later = &nzb.files[1].segments[0].id;
        let body = job.body(later, None).await.unwrap();
        assert_eq!(body.as_ref(), &vols[1].1[..ARTICLE]);
        drop(body);
        assert_eq!(server.body_commands(), 6);
        // A read of one article cuts that one only.
        assert_eq!(
            job.held(later, 0..8).unwrap().0,
            vols[1].1[..8],
            "served from the kept start"
        );
        assert_eq!(held_bytes(&job), whole - (ARTICLE - HEAD));
        // The next sweep cuts the rest: the job keeps only what later steps read, as
        // without a cache.
        let lasts: usize = vols.iter().map(|(_, v)| v.len() - ARTICLE).sum();
        assert_eq!(kept(&job), ARTICLE + 2 * HEAD + lasts);
    }

    #[tokio::test]
    async fn bodies_the_cache_lets_go_of_are_cut_as_the_job_grows() {
        let job = job(
            &Arc::new(Client::new([])),
            &Rules::default(),
            None,
            Arc::default(),
            None,
            None,
            false,
        );
        let body = || Bytes::from(vec![7; 100_000]);
        let cut = |data: Bytes| Held::cut(data, HEAD, 100_000 - TAIL);
        // The cache holds every body while the job takes it.
        let mut cache = Vec::new();
        for i in 1..SWEEP_EVERY {
            let data = body();
            cache.push(data.clone());
            job.hold(format!("{i}@loopback"), cut(data));
        }
        cache.clear();
        // Nothing reads them again; one that replaces a body does not count as growth.
        job.hold("1@loopback".into(), Held::whole(body()));
        assert_eq!(held_bytes(&job), (SWEEP_EVERY - 1) * 100_000);
        job.hold("more@loopback".into(), Held::whole(body()));
        assert_eq!(
            held_bytes(&job),
            2 * 100_000 + (SWEEP_EVERY - 2) * (HEAD + TAIL)
        );
    }

    #[tokio::test]
    async fn growth_sweeps_visit_a_linear_number_of_entries() {
        let job = job(
            &Arc::new(Client::new([])),
            &Rules::default(),
            None,
            Arc::default(),
            None,
            None,
            false,
        );
        let mut next = SWEEP_EVERY;
        let mut visits = 0;
        for len in 1..=100_000 {
            job.hold(len.to_string(), Held::whole(Bytes::new()));
            let scheduled = job.bodies().next_sweep;
            if scheduled != next {
                assert_eq!(len, next);
                visits += len;
                next = scheduled;
            }
        }
        assert!(visits > 100_000 && visits < 70 * 100_000);
    }

    #[tokio::test]
    async fn blocked_file_sharing_a_first_article_preserves_the_wanted_body() {
        let (server, job, mut nzb, _) = plan_posted(&[("a.mkv".into(), vec![7; 500])], 1_000).await;
        let mut blocked = nzb.files[0].clone();
        blocked.subject = "a.nfo".into();
        nzb.files.push(blocked);
        let (outputs, _) = plan(&job, &nzb, 0, Instant::now(), &mut Timings::default())
            .await
            .unwrap();
        let [output] = &outputs[..] else {
            panic!("only the wanted file is imported")
        };
        let before = server.body_commands();
        let volume = Volume::of(output.path.join("/"), &output.meta);
        assert_eq!(volume.read(&job, 0, 1).await.unwrap(), [7]);
        assert_eq!(server.body_commands(), before);
    }

    #[tokio::test]
    async fn split_sets_and_plain_files_keep_their_articles_whole() {
        // Three articles per volume, each longer than both ends together.
        const ARTICLE: usize = 100_000;
        let data: Vec<u8> = (0..600_000u32).map(|i| (i % 251) as u8).collect();
        let vols: Vec<_> = data
            .chunks(300_000)
            .zip(1..)
            .map(|(v, i)| (format!("a.mkv.{i:03}"), v.to_vec()))
            .collect();
        let (server, job, _, outputs) = plan_posted(&vols, ARTICLE).await;
        let [output] = &outputs[..] else {
            panic!("one joined file")
        };
        assert_eq!(ranges(output), [(0, 300_000), (0, 300_000)]);
        assert_eq!(server.body_commands(), 4);
        // Each volume's first and last article, whole: media structure reads land there.
        assert_eq!(kept(&job), 4 * ARTICLE);

        // A plain MP4 keeps its last article whole: its `moov` may start anywhere in it.
        let mut mp4 = data[..300_000].to_vec();
        mp4[4..8].copy_from_slice(b"ftyp");
        let (server, job, _, _) = plan_posted(&[("a.mp4".to_owned(), mp4)], ARTICLE).await;
        assert_eq!(server.body_commands(), 2);
        assert_eq!(kept(&job), 2 * ARTICLE);
    }

    #[tokio::test]
    async fn omitted_import_checks_and_member_reads_keep_distinct_posted_identities() {
        use infinidysk_nntp::RepairKey;
        let nzb = BlobId::new();
        let corrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fault = Arc::clone(&corrupt);
        let client = Arc::new(Client::new([]));
        client.set_repairs(Box::new(move |key| {
            let (data, offset, file_size) = match key {
                RepairKey::Omitted(key)
                    if key.nzb == nzb
                        && key.generation == 0
                        && key.set == [7; 16]
                        && key.range
                            == (ByteRange {
                                start: 128,
                                end: 131,
                            }) =>
                {
                    let data = if key.file == [1; 16] {
                        b"abc"
                    } else if key.file == [2; 16] {
                        b"xyz"
                    } else {
                        return None;
                    };
                    (data.as_slice(), 128, 200)
                }
                RepairKey::Article("named@loopback") => (&b"new"[..], 0, 3),
                _ => return None,
            };
            let corrupt = fault.load(Ordering::Relaxed);
            Some(Box::pin(async move {
                if corrupt {
                    return Err(infinidysk_nntp::Error::Repair("stored article is corrupt"));
                }
                Ok(Some(Body {
                    announced: data.len() as u64,
                    data: Bytes::from_static(data),
                    offset,
                    file_size,
                    part: None,
                    total: None,
                }))
            }))
        }));
        let mut job = Arc::new(Job {
            client,
            source: Some((nzb, 0)),
            repair: true,
            inspection: None,
            requests: Semaphore::new(CONCURRENCY),
            progress: Arc::new(Progress::default()),
            blocklist: vec![],
            bodies: Mutex::default(),
            password: None,
            keys: Mutex::default(),
            waits: Mutex::default(),
        });
        job.bodies()
            .entries
            .insert(String::new(), Held::whole(Bytes::from_static(b"bad")));
        job.bodies().entries.insert(
            "named@loopback".into(),
            Held::whole(Bytes::from_static(b"old")),
        );
        let output = |file: u8| Output {
            path: vec![format!("source-{file}.bin")],
            origin: POSTED,
            meta: FileMeta::Multipart(MultipartFile {
                parts: vec![FilePart {
                    segments: Segments {
                        items: vec![Segment {
                            id: String::new(),
                            size: 3,
                            fallbacks: vec![],
                        }],
                        sizes_trusted: true,
                        ..Segments::default()
                    },
                    offset: 128,
                    data: ByteRange {
                        start: 128,
                        end: 131,
                    },
                    split_after: false,
                    proof: Some(Par2Proof {
                        set_id: Some([7; 16]),
                        file_id: [file; 16],
                        file_length: 200,
                        slice_size: 4,
                        slice_md5: vec![],
                        slice_crc32: vec![],
                        file_md5: [3; 16],
                        md5_16k: [4; 16],
                    }),
                }],
                crypt: None,
            }),
        };
        let outputs = check_articles(&job, vec![output(1), output(2)], 1)
            .await
            .unwrap();
        assert_eq!(outputs.len(), 2);
        for (output, expected) in outputs.iter().zip([b"abc", b"xyz"]) {
            assert_eq!(
                Volume::of(output.path.join("/"), &output.meta)
                    .read(&job, 0, 3)
                    .await
                    .unwrap(),
                expected
            );
        }
        assert_eq!(
            job.body("named@loopback", Some(Expect::at(0)))
                .await
                .unwrap()
                .as_ref(),
            b"new"
        );
        assert_eq!(
            job.bodies()
                .entries
                .get("")
                .unwrap()
                .data()
                .unwrap()
                .as_ref(),
            b"bad"
        );
        corrupt.store(true, Ordering::Relaxed);
        assert!(matches!(
            check_articles(&job, vec![output(1)], 100).await,
            Err(Error::Retry(_))
        ));
        corrupt.store(false, Ordering::Relaxed);
        let mut invalid = output(1);
        let FileMeta::Multipart(file) = &mut invalid.meta else {
            unreachable!()
        };
        file.parts[0].offset = u64::MAX - 1;
        file.parts[0].data = ByteRange {
            start: u64::MAX - 1,
            end: u64::MAX,
        };
        assert!(matches!(
            check_articles(&job, vec![invalid.clone()], 100).await,
            Err(Error::Retry(_))
        ));
        assert!(
            Volume::of("source.bin".into(), &invalid.meta)
                .read(&job, 0, 3)
                .await
                .is_err()
        );
        Arc::get_mut(&mut job).unwrap().source = None;
        assert!(matches!(
            check_articles(&job, vec![output(1)], 100).await,
            Err(Error::Missing(_))
        ));
        assert!(matches!(
            Volume::of("source.bin".into(), &output(1).meta)
                .read(&job, 0, 3)
                .await,
            Err(Error::Missing(_))
        ));
    }

    #[tokio::test]
    async fn a_full_check_fails_at_the_first_missing_video_segment() {
        use infinidysk_nntp::{Downloads, Endpoint, Pool, PoolConfig, Provider, TlsMode};
        use infinidysk_testkit::LoopbackServer;

        let server = LoopbackServer::start(Vec::new()).await.unwrap();
        let endpoint = Endpoint::new(
            "127.0.0.1",
            server.addr().port(),
            TlsMode::Plain,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        let config = PoolConfig {
            max_connections: 4,
            pipeline_depth: 4,
            idle_timeout: Duration::from_secs(5),
            min_connections: 0,
        };
        let client = Client::new([Provider {
            pool: Pool::new(endpoint, config, Downloads::new(32)).unwrap(),
            key: "test".to_owned(),
            name: String::new(),
            priority: 0,
            backbone: None,
        }]);
        let job = Arc::new(Job {
            client: Arc::new(client),
            source: None,
            repair: false,
            requests: Semaphore::new(CONCURRENCY),
            progress: Arc::new(Progress::default()),
            blocklist: Vec::new(),
            bodies: Mutex::default(),
            password: None,
            keys: Mutex::default(),
            waits: Mutex::default(),
            inspection: None,
        });
        let output = Output {
            path: vec!["media.mkv".to_owned()],
            meta: FileMeta::Nzb(NzbFile {
                segments: Segments {
                    items: (0..200)
                        .map(|index| Segment {
                            id: format!("missing-{index}@loopback"),
                            size: 1000,
                            ..Segment::default()
                        })
                        .collect(),
                    sizes_trusted: true,
                    ..Segments::default()
                },
                proof: None,
            }),
            origin: POSTED,
        };

        let error = check_articles(&job, vec![output], 100).await.unwrap_err();
        assert!(matches!(&error, Error::Missing(_)), "{error}");
        assert_eq!(error.to_string(), missing("media.mkv").to_string());
        let issued = job.progress.issued.load(Ordering::Relaxed);
        assert!(issued > 0 && issued <= CONCURRENCY as u64, "{issued}");
    }

    #[tokio::test]
    async fn key_derivations_wait_for_a_free_slot() {
        let job = Arc::new(Job {
            client: Arc::new(Client::new([])),
            source: None,
            repair: false,
            requests: Semaphore::new(CONCURRENCY),
            progress: Arc::new(Progress::default()),
            blocklist: Vec::new(),
            bodies: Mutex::default(),
            password: Some("secret".to_owned()),
            keys: Mutex::default(),
            waits: Mutex::default(),
            inspection: None,
        });
        let kdf = Kdf::SevenZip {
            salt: Vec::new(),
            cycles: 0,
        };
        // Other tests share the static semaphore, so wait for every slot, not just the free ones.
        let held = DERIVATIONS
            .acquire_many(u32::try_from(derivation_slots()).unwrap())
            .await
            .unwrap();

        let mut task = tokio::spawn({
            let job = Arc::clone(&job);
            async move { key(&job, "archive.7z", &kdf).await }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut task)
                .await
                .is_err(),
            "derived while every slot was taken"
        );

        drop(held);
        let derived = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(derived.is_ok());
    }

    #[tokio::test]
    async fn a_dropped_key_derivation_frees_its_slot() {
        let job = Arc::new(Job {
            client: Arc::new(Client::new([])),
            source: None,
            repair: false,
            requests: Semaphore::new(CONCURRENCY),
            progress: Arc::new(Progress::default()),
            blocklist: Vec::new(),
            bodies: Mutex::default(),
            password: Some("p".repeat(4096)),
            keys: Mutex::default(),
            waits: Mutex::default(),
            inspection: None,
        });
        // 2^24 rounds over a long password take minutes when nothing stops them.
        let kdf = Kdf::SevenZip {
            salt: Vec::new(),
            cycles: 24,
        };
        let task = tokio::spawn({
            let job = Arc::clone(&job);
            async move { key(&job, "archive.7z", &kdf).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        task.abort();

        let slots = u32::try_from(derivation_slots()).unwrap();
        let all = tokio::time::timeout(Duration::from_secs(10), DERIVATIONS.acquire_many(slots))
            .await
            .expect("the abandoned derivation kept its slot");
        drop(all);
    }

    #[test]
    fn progress_never_goes_back_and_stops_short_of_done() {
        let p = Progress::default();
        p.plan(Step::Headers, 10);
        for _ in 0..5 {
            p.request();
            p.answer();
        }
        assert_eq!(p.snapshot().percent, 50);
        assert_eq!(p.snapshot().eta, None, "too early to guess");
        p.plan(Step::Checking, 15);
        let later = p.snapshot();
        assert_eq!((later.percent, later.step), (50, Step::Checking));
        p.plan(Step::Saving, 0);
        assert_eq!(p.snapshot().percent, 99);
    }

    #[tokio::test]
    async fn names_obfuscated_videos_after_their_folder_or_release() {
        let out = |path: &str| Output {
            path: path.split('/').map(str::to_owned).collect(),
            meta: FileMeta::Multipart(MultipartFile {
                parts: Vec::new(),
                crypt: None,
            }),
            origin: POSTED,
        };
        let mut outputs = vec![
            out("a1b2c3d4e5f6.mkv"),
            out("a1b2c3d4e5f6.en.srt"),
            out("Episode Folder 01/x9y8z7w6.mkv"),
            out("Readable Name.mkv"),
        ];
        outputs.push(out("READABLE Name.mkv"));
        let outputs = name(outputs, "Release", usize::MAX).await;
        let paths: Vec<String> = outputs.iter().map(|o| o.path.join("/")).collect();
        assert_eq!(
            paths,
            [
                "Release.mkv",
                "Release.en.srt",
                "Episode Folder 01/Episode Folder 01.mkv",
                "Readable Name.mkv",
                "READABLE Name (2).mkv"
            ]
        );
        let capped = name(
            vec![out("a1b2c3d4e5f6.en.srt"), out("a1b2c3d4e5f6.mkv")],
            "Release",
            1,
        )
        .await;
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].path, ["Release.en.srt"]);
    }

    #[test]
    fn fails_full_discs_only_for_video_arrs() {
        let disc = [Output {
            path: ["Release", "BDMV", "STREAM", "00086.m2ts"]
                .map(str::to_owned)
                .to_vec(),
            meta: FileMeta::Multipart(MultipartFile {
                parts: Vec::new(),
                crypt: None,
            }),
            origin: POSTED,
        }];
        assert!(require(&disc, &[media::Kind::Video], None).is_err());
        assert!(
            require(&disc, &[], None).is_ok(),
            "unowned categories keep it"
        );
        let audiobook = [Output {
            path: ["Release", "book.mp4"].map(str::to_owned).to_vec(),
            ..disc[0].clone()
        }];
        assert!(require(&audiobook, &[media::Kind::Audio], None).is_ok());
    }

    #[test]
    fn a_dropped_file_never_overrides_a_full_disc_rejection() {
        let dropped = || Some(Error::Missing("Release.nfo".to_owned()));
        let disc = [Output {
            path: ["Release", "BDMV", "STREAM", "00086.m2ts"]
                .map(str::to_owned)
                .to_vec(),
            meta: FileMeta::Multipart(MultipartFile {
                parts: Vec::new(),
                crypt: None,
            }),
            origin: POSTED,
        }];
        assert!(matches!(
            require(&disc, &[media::Kind::Video], dropped()),
            Err(Error::Unrepairable(_))
        ));
        let sidecar = [Output {
            path: ["Release", "Release.srt"].map(str::to_owned).to_vec(),
            ..disc[0].clone()
        }];
        assert!(
            matches!(
                require(&sidecar, &[media::Kind::Video], dropped()),
                Err(Error::Missing(_))
            ),
            "the dropped file may be the obfuscated media"
        );
        assert!(matches!(
            require(&[], &[], dropped()),
            Err(Error::Missing(_))
        ));
        let obfuscated = [Output {
            path: ["Release", "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4"]
                .map(str::to_owned)
                .to_vec(),
            ..disc[0].clone()
        }];
        assert!(
            matches!(
                require(&obfuscated, &[media::Kind::Video], None),
                Err(Error::Failed(_))
            ),
            "an unresolved obfuscated name stays eligible for repair"
        );
        assert!(matches!(
            require(&sidecar, &[media::Kind::Video], None),
            Err(Error::Unrepairable(_))
        ));
    }

    #[tokio::test]
    async fn join_all_admits_a_bounded_window_and_keeps_order() {
        use std::sync::atomic::AtomicUsize;

        struct Drops(Arc<AtomicUsize>);
        impl Drop for Drops {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        fn gated(
            n: usize,
            started: &Arc<AtomicUsize>,
            dropped: &Arc<AtomicUsize>,
            gate: &Arc<Semaphore>,
        ) -> tokio::task::JoinHandle<Vec<usize>> {
            let futures: Vec<_> = (0..n)
                .map(|i| {
                    let (started, gate) = (Arc::clone(started), Arc::clone(gate));
                    let dropped = Arc::clone(dropped);
                    async move {
                        let _guard = Drops(dropped);
                        started.fetch_add(1, Ordering::SeqCst);
                        let _ = gate.acquire().await;
                        i
                    }
                })
                .collect();
            tokio::spawn(join_all(futures))
        }

        async fn until(what: impl Fn() -> bool) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !what() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("condition reached in time");
        }

        let started = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let task = gated(1000, &started, &dropped, &gate);
        until(|| started.load(Ordering::SeqCst) >= WINDOW).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(started.load(Ordering::SeqCst), WINDOW);
        gate.close();
        assert_eq!(task.await.unwrap(), (0..1000).collect::<Vec<_>>());

        let started = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(Semaphore::new(0));
        let task = gated(1000, &started, &dropped, &gate);
        until(|| started.load(Ordering::SeqCst) >= WINDOW).await;
        task.abort();
        until(|| dropped.load(Ordering::SeqCst) == started.load(Ordering::SeqCst)).await;
    }
}
