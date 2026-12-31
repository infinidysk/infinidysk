//! How a finished job reaches the Arr that wants it: a folder in `/completed-symlinks`, or
//! files written outside the tree (`infinidysk-lab:docs/strm-support-proposal.md` §4.2).
//!
//! A handoff has two parts. The plan names every output and holds its content, and writes
//! nothing. Writing it is the second part. A torrent job stores what it planned in between,
//! so a restart can finish or undo it.

use std::pin::Pin;

use infinidysk_core::{BlobId, FileMeta, ItemId, JobId, media};
use infinidysk_db::Handoff;
use sha2::{Digest as _, Sha256};

/// The largest release subtitle a handoff copies.
pub const MAX_SUBTITLE_BYTES: u64 = 10_000_000;

/// Release subtitles written beside the STRMs; Arrs import them with the video.
const SUBTITLES: [&str; 7] = ["srt", "ass", "ssa", "vtt", "sub", "idx", "sup"];

pub fn is_subtitle(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, e)| SUBTITLES.iter().any(|s| e.eq_ignore_ascii_case(s)))
}

/// What a [`HandoffWriter`] returns.
pub type Answer<'a, T, E = String> = Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>;

/// Prepares and writes what an Arr imports a finished job from.
pub trait HandoffWriter: Send + Sync {
    /// Whether `<category>/<folder>` is already in use where jobs are handed off; an error
    /// keeps the job queued.
    fn taken<'a>(&'a self, category: &'a str, folder: &'a str) -> Answer<'a, bool>;
    /// Whether the handoff of a job whose Arrs import `kinds` holds a copy of the file
    /// `name`, so that [`plan`](Self::plan) needs its bytes.
    fn copies(&self, kinds: &[media::Kind], name: &str) -> bool;
    /// Works out the handoff of a job about to complete, with the settings as they are now.
    /// Writes nothing; an error keeps the job queued.
    fn plan<'a>(&'a self, job: HandoffJob<'a>) -> Answer<'a, HandoffPlan>;
    /// Writes a planned handoff; an error keeps the job queued.
    fn write(&self, plan: HandoffPlan, existing: Existing) -> Answer<'_, Written, HandoffError>;
    /// Removes what [`write`](Self::write) wrote for a job that did not complete.
    fn discard(&self, written: &Written);
    /// Removes those of `outputs` below `root` that still hold what was written there, and
    /// the folders this empties. An error leaves the rest in place for another try.
    fn withdraw(&self, root: String, outputs: Vec<Placed>) -> Answer<'_, ()>;
}

/// A job to hand off, in `/content/<category>/<folder>`.
pub struct HandoffJob<'a> {
    pub job: JobId,
    /// The exact NZB and generation used to read committed omissions during import.
    pub repair_source: Option<(BlobId, i64)>,
    pub category: &'a str,
    pub folder: &'a str,
    /// Media kinds the Arrs owning the category import.
    pub kinds: &'a [media::Kind],
    pub files: Vec<HandoffFile<'a>>,
}

pub struct HandoffFile<'a> {
    pub item: ItemId,
    /// Path components below the job folder.
    pub path: &'a [String],
    pub content: HandoffContent<'a>,
}

/// Where the bytes of a file come from.
#[derive(Clone, Copy)]
pub enum HandoffContent<'a> {
    Usenet(&'a FileMeta),
    /// A file a debrid account serves, with its bytes if the handoff
    /// [`copies`](HandoffWriter::copies) it. Without them it is left out.
    Hosted(Option<&'a [u8]>),
}

/// What a handoff consists of, before anything is written.
#[derive(Debug, Default)]
pub struct HandoffPlan {
    pub storage: String,
    /// The folder `files` go below; empty when nothing is written.
    pub root: String,
    pub files: Vec<PlannedFile>,
}

pub struct PlannedFile {
    pub handoff: Handoff,
    pub bytes: Vec<u8>,
}

/// Leaves out the bytes: a STRM holds a signed address.
impl std::fmt::Debug for PlannedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlannedFile")
            .field("handoff", &self.handoff)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

/// An output and the fingerprint of its content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    pub path: String,
    /// SHA-256.
    pub print: [u8; 32],
}

impl PlannedFile {
    #[must_use]
    pub fn placed(&self) -> Placed {
        Placed {
            path: self.handoff.path.clone(),
            print: fingerprint(&self.bytes),
        }
    }
}

/// The fingerprint of an output's content.
#[must_use]
pub fn fingerprint(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// What to do about a file that is already at an output's path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Existing {
    Replace,
    /// Never touch it. One with the same content counts as written, and what was written
    /// before an error stays: the job has a record of every output.
    Keep,
}

#[derive(Debug, thiserror::Error)]
pub enum HandoffError {
    /// Another file is at this path.
    #[error("{0} already exists with other content")]
    Occupied(String),
    #[error("{0}")]
    Failed(String),
}

/// A job's handoff: the SAB `storage` path, and the files written for it.
#[derive(Debug, Default)]
pub struct Written {
    pub storage: String,
    /// The folder `files` were written below, kept for removing them later.
    pub root: String,
    pub files: Vec<Handoff>,
}
