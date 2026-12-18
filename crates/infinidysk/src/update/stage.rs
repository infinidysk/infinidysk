//! Gets a release ready beside the running binary: download, signature, files and a first
//! run of the new binary. Only `<install>/.update/` changes, and nothing that serves stops.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use flate2::read::GzDecoder;
use minisign_verify::{Error as SignatureError, PublicKey, Signature, StreamVerifier};
use reqwest::header::RETRY_AFTER;
use reqwest::{Response, StatusCode};
use semver::Version;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::task::JoinHandle;

use super::{COMMIT, Failure, VERSION};

/// The release assets users download by hand; an update downloads the same files.
const DOWNLOADS: &str = "https://github.com/infinidysk/infinidysk/releases/download";
/// Every `release-keys/*.pub` file of the repository, by file name. `build.rs` lists them.
const RELEASE_KEYS: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/release_keys.rs"));
/// The folder in the install folder that holds a release until it is swapped in.
pub const STAGING: &str = ".update";
pub const BINARY: &str = "infinidysk";
/// The files of a release archive, all in its one top folder.
pub const FILES: [&str; 4] = [BINARY, "LICENSE", "version.txt", "commit.txt"];
const MAX_SIGNATURE: u64 = 4_000;
/// Entries in a release archive, its top folder included. A release has five; the rest
/// leaves room for files a later release adds.
const MAX_ENTRIES: usize = 64;
/// Bytes after the last entry of an archive: the end blocks and record padding of tar.
const MAX_TAIL: u64 = 1_000_000;
/// Bytes of `version.txt`. It holds one version.
const MAX_VERSION_TXT: u64 = 128;
/// Bytes the first run may write to stdout, and to stderr. `version` writes one line.
const MAX_OUTPUT: u64 = 64_000;
/// Characters of stderr that go into the error of a failed first run.
const MAX_SAID: usize = 200;
const CONNECT: Duration = Duration::from_secs(10);
/// Another process may still hold the new binary open for writing for a moment (a child
/// between `fork` and `exec` holds every open file of its parent).
const BUSY_TRIES: u32 = 10;
const BUSY_WAIT: Duration = Duration::from_millis(100);

/// The keys this binary trusts for its own updates. A build that trusts none cannot check
/// a release, so it does not update itself.
pub fn release_keys() -> Vec<PublicKey> {
    RELEASE_KEYS
        .iter()
        .filter_map(|(_, text)| PublicKey::decode(text).ok())
        .collect()
}

/// Where releases come from, which keys sign them, and how much is too much.
pub struct Source {
    /// A release asset is `<downloads>/<tag>/<asset>`.
    downloads: String,
    keys: Vec<PublicKey>,
    limits: Limits,
}

struct Limits {
    /// Bytes of the archive as downloaded.
    archive: u64,
    /// Bytes of the files in the archive.
    expanded: u64,
    /// Covers one whole download.
    download: Duration,
    /// Covers the first run of the new binary.
    first_run: Duration,
}

impl Source {
    /// The project's releases, signed with the keys built into this binary.
    pub fn release() -> Self {
        let (downloads, keys) = (DOWNLOADS.to_owned(), release_keys());
        #[cfg(debug_assertions)]
        let (downloads, keys) = match super::hooks::update() {
            Some(hook) => (
                hook.downloads.clone(),
                PublicKey::from_base64(&hook.key).into_iter().collect(),
            ),
            None => (downloads, keys),
        };
        Self {
            downloads,
            keys,
            limits: Limits {
                archive: 256_000_000,
                expanded: 512_000_000,
                download: Duration::from_mins(10),
                first_run: Duration::from_secs(10),
            },
        }
    }

    /// The verifier of the key that made `signature`.
    fn verifier<'a>(&'a self, signature: &'a Signature) -> Result<StreamVerifier<'a>, Error> {
        for key in &self.keys {
            match key.verify_stream(signature) {
                Ok(verifier) => return Ok(verifier),
                Err(SignatureError::UnexpectedKeyId) => {}
                // A signature over the whole file instead of its hash: minisign before 0.10.
                Err(_) => return Err(Error::BadSignature("the signature has an old format")),
            }
        }
        Err(Error::UnknownKey)
    }
}

/// One release, as this install fetches it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Release {
    /// `v2.1.0`
    tag: String,
    /// `2.1.0`
    version: String,
    /// `infinidysk-v2.1.0-linux-x64`: the archive without `.tar.gz`, and its top folder.
    name: String,
}

impl Release {
    /// `tag` goes into a URL and a folder name, so only a version tag passes.
    fn new(tag: &str) -> Result<Self, Error> {
        let version = tag
            .strip_prefix('v')
            .filter(|version| Version::parse(version).is_ok())
            .ok_or_else(|| Error::NotPublished(format!("{tag:?} is not a release tag")))?;
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            other => {
                return Err(Error::NotPublished(format!(
                    "releases have no archive for {other}"
                )));
            }
        };
        Ok(Self {
            tag: tag.to_owned(),
            version: version.to_owned(),
            name: format!("infinidysk-{tag}-linux-{arch}"),
        })
    }
}

/// What a binary says about itself: the answer of `infinidysk version`. A newer binary may
/// say more; a reader takes the fields it knows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct About {
    pub version: String,
    pub commit: Option<String>,
    pub schema: Schema,
}

/// The newest migration a binary applies to each database. Another number means that
/// binary changes the database, and an older binary can then no longer open it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schema {
    pub sqlite: i64,
    pub postgres: i64,
    /// The metrics store, a SQLite file of its own.
    pub metrics: i64,
}

impl About {
    /// This binary.
    pub fn own() -> Self {
        let schema = Schema {
            sqlite: infinidysk_db::latest_sqlite_schema(),
            postgres: infinidysk_db::latest_postgres_schema(),
            metrics: infinidysk_db::latest_metrics_schema(),
        };
        #[cfg(debug_assertions)]
        let schema = Schema {
            sqlite: schema.sqlite + super::hooks::schema_change(),
            postgres: schema.postgres + super::hooks::schema_change(),
            metrics: schema.metrics + super::hooks::schema_change(),
        };
        Self {
            version: super::running().to_owned(),
            commit: COMMIT.map(str::to_owned),
            schema,
        }
    }
}

/// A release that passed every check and waits to be swapped in.
#[derive(Debug)]
pub struct Staged {
    /// `<install>/.update/<version>/`, holding [`FILES`].
    pub dir: PathBuf,
    /// What the new binary says about itself.
    pub about: About,
}

/// How far [`stage`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// `total` is absent when the download host does not tell.
    Downloading {
        done: u64,
        total: Option<u64>,
    },
    Verifying,
    /// The first run of the new binary.
    Checking,
}

/// Why a release could not be made ready. The message is one line for the admin.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    NoNetwork(String),
    #[error("{0}")]
    NotPublished(String),
    #[error("the download host refused the request{}", retry_after.map_or_else(String::new, |s| format!("; try again in {s} seconds")))]
    RateLimited { retry_after: Option<u64> },
    #[error("{what} is larger than {}", size(*limit))]
    TooLarge { what: &'static str, limit: u64 },
    #[error("{0}")]
    BadSignature(&'static str),
    #[error("the release is signed with a key this version does not know")]
    UnknownKey,
    #[error("the signature is for {signed:?}, not for {expected:?}")]
    WrongRelease { signed: String, expected: String },
    #[error("{0}")]
    BadArchive(String),
    #[error("the new version does not run on this system: {0}")]
    DoesNotRun(String),
    #[error("cannot write to {}: {source}", dir.display())]
    NotWritable { dir: PathBuf, source: io::Error },
    #[error("no room left in {}", dir.display())]
    NoSpace { dir: PathBuf },
}

impl Error {
    /// The word the log and the API use for this error.
    pub const fn failure(&self) -> Failure {
        match self {
            Self::NoNetwork(_) => Failure::NoNetwork,
            Self::NotPublished(_) => Failure::NotPublished,
            Self::RateLimited { .. } => Failure::RateLimited,
            Self::TooLarge { .. } => Failure::TooLarge,
            Self::BadSignature(_) => Failure::BadSignature,
            Self::UnknownKey => Failure::UnknownKey,
            Self::WrongRelease { .. } => Failure::WrongRelease,
            Self::BadArchive(_) => Failure::BadArchive,
            Self::DoesNotRun(_) => Failure::DoesNotRun,
            Self::NotWritable { .. } => Failure::NotWritable,
            Self::NoSpace { .. } => Failure::NoSpace,
        }
    }
}

/// `128 bytes`, `4 KB`, `256 MB`: decimal, as everywhere a user reads a size.
fn size(bytes: u64) -> String {
    if bytes < 1000 {
        format!("{bytes} bytes")
    } else if bytes < 1_000_000 {
        format!("{} KB", bytes / 1000)
    } else {
        format!("{} MB", bytes / 1_000_000)
    }
}

/// An error of the disk under `dir`.
fn disk(dir: &Path) -> impl Fn(io::Error) -> Error {
    move |source| match source.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Error::NoSpace {
            dir: dir.to_owned(),
        },
        _ => Error::NotWritable {
            dir: dir.to_owned(),
            source,
        },
    }
}

/// The whole error chain on one line, without the address: after a redirect it holds a
/// signed query, which must not reach a log.
fn network(error: reqwest::Error) -> Error {
    let error = error.without_url();
    let mut text = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    Error::NoNetwork(text)
}

/// Downloads release `tag` for this CPU into `<install>/.update/<version>/`, checks its
/// signature and its files, and runs the new binary once. A release that fails a check,
/// or a call that is dropped before it ends, leaves nothing behind.
///
/// Every call uses the same `<install>/.update/` and starts by removing it. The caller
/// runs one `stage` per install at a time, and swaps the release in before the next. The
/// file work of a dropped call ends within one read of the archive.
///
/// # Errors
///
/// The first check that fails; see [`Error`].
pub async fn stage(
    source: &Source,
    install: &Path,
    tag: &str,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<Staged, Error> {
    let release = Release::new(tag)?;
    let cleanup = Cleanup::new(install.join(STAGING));
    let staged = stage_in(source, &cleanup, &release, progress).await?;
    cleanup.keep();
    Ok(staged)
}

/// Removes the staging folder on drop: after a failed check, and when the caller drops
/// [`stage`] before it ends.
struct Cleanup {
    root: PathBuf,
    /// Set on drop. File work on the blocking pool goes on after a drop, and reads it.
    dropped: Arc<AtomicBool>,
    keep: bool,
}

impl Cleanup {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            dropped: Arc::new(AtomicBool::new(false)),
            keep: false,
        }
    }

    fn keep(mut self) {
        self.keep = true;
    }

    /// Runs `work` on the blocking pool. Dropping [`stage`] does not stop it, so it may
    /// create a file after the drop removed the staging folder. It then removes the folder
    /// itself when it ends. `work` reads the flag it gets to stop early.
    fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&AtomicBool) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let root = self.root.clone();
        let dropped = Arc::clone(&self.dropped);
        tokio::task::spawn_blocking(move || {
            let result = work(&dropped);
            // The drop sets the flag before it removes the folder. Unset here, that removal
            // comes after every file `work` made; set, it may have come before some.
            if dropped.load(Ordering::SeqCst) {
                let _ = fs::remove_dir_all(&root);
            }
            result
        })
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if !self.keep {
            self.dropped.store(true, Ordering::SeqCst);
            // Blocking, as `Drop` cannot wait: it unlinks a handful of files.
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

async fn stage_in(
    source: &Source,
    cleanup: &Cleanup,
    release: &Release,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<Staged, Error> {
    let root = cleanup.root.as_path();
    let dir = root.join(&release.version);
    fresh(cleanup, &dir).await?;
    let http = reqwest::Client::builder()
        // The S3 client turns on reqwest's HTTP/2; this one stays on HTTP/1.1.
        .http1_only()
        .user_agent(format!("infinidysk/{VERSION}"))
        .connect_timeout(CONNECT)
        .timeout(source.limits.download)
        .build()
        .map_err(network)?;
    let asset = format!("{}.tar.gz", release.name);
    let url = format!("{}/{}/{asset}", source.downloads, release.tag);

    // The signature first: it is small, and it tells whether this binary can check the
    // archive at all. The archive is then hashed while it downloads.
    let signature = fetch(&http, &format!("{url}.minisig"), "signature").await?;
    let signature = small(signature, MAX_SIGNATURE).await?;
    let signature = std::str::from_utf8(&signature)
        .ok()
        .and_then(|text| Signature::decode(text).ok())
        .ok_or(Error::BadSignature(
            "the signature file is not a minisign signature",
        ))?;
    let mut verifier = source.verifier(&signature)?;

    let archive = root.join(&asset);
    let response = fetch(&http, &url, "archive for this system").await?;
    download(
        response,
        cleanup,
        &archive,
        source.limits.archive,
        &mut verifier,
        progress,
    )
    .await?;
    progress(Progress::Verifying);
    verifier
        .finalize()
        .map_err(|_| Error::BadSignature("the signature does not match the archive"))?;
    // The comment is signed too. It ties the archive to its tag and its name, so a signed
    // older release or the archive of another CPU cannot stand in for this one.
    let expected = format!("infinidysk {} {asset}", release.tag);
    if signature.trusted_comment() != expected {
        return Err(Error::WrongRelease {
            signed: signature.trusted_comment().to_owned(),
            expected,
        });
    }

    let (from, into, name, version) = (
        archive.clone(),
        dir.clone(),
        release.name.clone(),
        release.version.clone(),
    );
    let max = source.limits.expanded;
    cleanup
        .blocking(move |dropped| extract(&from, &into, &name, &version, max, dropped))
        .await
        .map_err(|error| Error::BadArchive(format!("reading the archive stopped: {error}")))??;
    tokio::fs::remove_file(&archive).await.map_err(disk(root))?;

    progress(Progress::Checking);
    let about = first_run(&dir.join(BINARY), &release.version, source.limits.first_run).await?;
    Ok(Staged { dir, about })
}

/// An empty `dir` in the staging folder that only this user can enter. An earlier download
/// goes.
async fn fresh(cleanup: &Cleanup, dir: &Path) -> Result<(), Error> {
    let (root, dir) = (cleanup.root.clone(), dir.to_owned());
    cleanup
        .blocking(move |_| {
            match fs::remove_dir_all(&root) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(disk(&root)(error));
                }
                _ => {}
            }
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .map_err(disk(&root))
        })
        .await
        .map_err(|error| disk(&cleanup.root)(io::Error::other(error)))?
}

/// Asks for `url`; `what` names the asset when the release does not have it.
async fn fetch(http: &reqwest::Client, url: &str, what: &str) -> Result<Response, Error> {
    let response = http.get(url).send().await.map_err(network)?;
    match response.status() {
        status if status.is_success() => Ok(response),
        StatusCode::NOT_FOUND => Err(Error::NotPublished(format!("the release has no {what}"))),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::FORBIDDEN => Err(Error::RateLimited {
            retry_after: response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok()?.trim().parse().ok()),
        }),
        status => Err(Error::NoNetwork(format!(
            "the download host answered {status}"
        ))),
    }
}

/// The whole body, when it is at most `limit` bytes.
async fn small(mut response: Response, limit: u64) -> Result<Vec<u8>, Error> {
    let too_large = Error::TooLarge {
        what: "the signature file",
        limit,
    };
    if response.content_length().is_some_and(|total| total > limit) {
        return Err(too_large);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        if body.len() as u64 + chunk.len() as u64 > limit {
            return Err(too_large);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Writes the body to `path` and feeds it to `verifier`, up to `limit` bytes.
async fn download(
    mut response: Response,
    cleanup: &Cleanup,
    path: &Path,
    limit: u64,
    verifier: &mut StreamVerifier<'_>,
    progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<(), Error> {
    let too_large = Error::TooLarge {
        what: "the archive",
        limit,
    };
    let total = response.content_length();
    if total.is_some_and(|total| total > limit) {
        return Err(too_large);
    }
    let dir = path.parent().unwrap_or(path);
    let created = path.to_owned();
    let file = cleanup
        .blocking(move |_| File::create(created))
        .await
        .map_err(io::Error::other)
        .flatten()
        .map_err(disk(dir))?;
    let mut file = tokio::fs::File::from_std(file);
    let mut done = 0_u64;
    progress(Progress::Downloading { done, total });
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        done += chunk.len() as u64;
        if done > limit {
            return Err(too_large);
        }
        verifier.update(&chunk);
        file.write_all(&chunk).await.map_err(disk(dir))?;
        progress(Progress::Downloading { done, total });
    }
    // `write_all` hands the last chunk to a blocking task; only `flush` returns its error.
    // `sync_all` waits for that write but drops its error, so a full disk would pass here.
    file.flush().await.map_err(disk(dir))?;
    file.sync_all().await.map_err(disk(dir))
}

/// Writes the four files of the archive into `into`. The archive holds [`FILES`] in its top
/// folder `top`, each once, and may hold an entry for `top` itself, once and empty. Another
/// plain file in `top` is skipped, so a later release may add one without stopping the
/// update of older installs; anything else is refused. No entry decides where a file goes
/// or who owns it. It stops when `dropped` is set.
fn extract(
    archive: &Path,
    into: &Path,
    top: &str,
    version: &str,
    max: u64,
    dropped: &AtomicBool,
) -> Result<(), Error> {
    let unreadable =
        |error: io::Error| Error::BadArchive(format!("the archive cannot be read: {error}"));
    let stopped = || Error::BadArchive("the update was stopped".to_owned());
    let file = File::open(archive).map_err(disk(into))?;
    let mut tar = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
    let mut top_seen = false;
    let mut written = [false; FILES.len()];
    let mut left = max;
    // Raw: a long name or PAX record comes as an entry of its own kind, and is refused below
    // like any other. Not raw, the reader loads such a record into memory whole, however large.
    for (count, entry) in tar.entries().map_err(unreadable)?.raw(true).enumerate() {
        if dropped.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        // Each entry costs a header to unpack, also a skipped empty file.
        if count == MAX_ENTRIES {
            return Err(Error::BadArchive(format!(
                "the archive holds more than {MAX_ENTRIES} entries"
            )));
        }
        let mut entry = entry.map_err(unreadable)?;
        let path = entry.path().map_err(unreadable)?.into_owned();
        let kind = entry.header().entry_type();
        let mut parts = path.components();
        let inside = parts.next() == Some(Component::Normal(OsStr::new(top)));
        let name = match (parts.next(), parts.next()) {
            // Empty: the size check below does not see the body of this entry.
            (None, _) if inside && kind.is_dir() && entry.size() == 0 && !top_seen => {
                top_seen = true;
                continue;
            }
            (Some(Component::Normal(name)), None) if inside && kind.is_file() => name,
            _ => {
                return Err(Error::BadArchive(format!(
                    "the archive holds {}, which no release has",
                    path.display()
                )));
            }
        };
        // Skipped files count too: the reader still unpacks them to get past them.
        left = left.checked_sub(entry.size()).ok_or(Error::TooLarge {
            what: "the content of the archive",
            limit: max,
        })?;
        let Some(file) = FILES.iter().position(|file| name.to_str() == Some(*file)) else {
            continue;
        };
        if std::mem::replace(&mut written[file], true) {
            return Err(Error::BadArchive(format!(
                "the archive holds {} twice",
                FILES[file]
            )));
        }
        let mode = if FILES[file] == BINARY { 0o755 } else { 0o644 };
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(into.join(FILES[file]))
            .map_err(disk(into))?;
        // Not `io::copy`: a read error is a bad archive, a write error is the disk.
        let mut buffer = [0_u8; 16 * 1024];
        loop {
            if dropped.load(Ordering::Relaxed) {
                return Err(stopped());
            }
            let n = match entry.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(unreadable(error)),
            };
            out.write_all(&buffer[..n]).map_err(disk(into))?;
        }
        out.sync_all().map_err(disk(into))?;
    }
    // tar stops at its first end block. The gzip trailer comes after the padding, and the
    // decoder checks its checksum and length only when it reads that far.
    let tail =
        io::copy(&mut tar.into_inner().take(MAX_TAIL + 1), &mut io::sink()).map_err(unreadable)?;
    if tail > MAX_TAIL {
        return Err(Error::BadArchive(
            "the archive goes on after its last entry".to_owned(),
        ));
    }
    if let Some(missing) = written.iter().position(|written| !written) {
        return Err(Error::BadArchive(format!(
            "the archive has no {}",
            FILES[missing]
        )));
    }
    let mut named = Vec::new();
    File::open(into.join("version.txt"))
        .and_then(|file| file.take(MAX_VERSION_TXT + 1).read_to_end(&mut named))
        .map_err(disk(into))?;
    if named.len() as u64 > MAX_VERSION_TXT {
        return Err(Error::BadArchive(format!(
            "the version.txt of the archive is longer than {}",
            size(MAX_VERSION_TXT)
        )));
    }
    let named = String::from_utf8(named)
        .map_err(|_| Error::BadArchive("the version.txt of the archive is not text".to_owned()))?;
    if named.trim() != version {
        return Err(Error::BadArchive(format!(
            "the archive holds version {}, not {version}",
            named.trim()
        )));
    }
    File::open(into)
        .and_then(|dir| dir.sync_all())
        .map_err(disk(into))
}

/// Runs `<binary> version` and returns its answer. This is the first time the new binary
/// runs here: a binary for another CPU, a C library that is too old, a filesystem that
/// forbids programs and a damaged file all stop here, while the old version still serves.
async fn first_run(binary: &Path, version: &str, limit: Duration) -> Result<About, Error> {
    let mut tries = 0;
    let mut child = loop {
        let spawned = tokio::process::Command::new(binary)
            .arg("version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        match spawned {
            Ok(child) => break child,
            Err(error)
                if error.kind() == io::ErrorKind::ExecutableFileBusy && tries < BUSY_TRIES =>
            {
                tries += 1;
                tokio::time::sleep(BUSY_WAIT).await;
            }
            Err(error) => return Err(Error::DoesNotRun(error.to_string())),
        }
    };
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let run = async {
        // Both at once: a child blocked on a full stderr pipe never closes stdout.
        let said = tokio::try_join!(capped(stdout), capped(stderr))?;
        let status = child
            .wait()
            .await
            .map_err(|error| Error::DoesNotRun(error.to_string()))?;
        Ok((status, said))
    };
    let output = tokio::time::timeout(limit, run).await.unwrap_or_else(|_| {
        Err(Error::DoesNotRun(format!(
            "it did not answer in {} seconds",
            limit.as_secs()
        )))
    });
    let (status, (stdout, stderr)) = match output {
        Ok(output) => output,
        Err(error) => {
            // Killed and reaped before the error returns, not left to `kill_on_drop`.
            let _ = child.kill().await;
            return Err(error);
        }
    };
    if !status.success() {
        let said = String::from_utf8_lossy(&stderr);
        let said = said.lines().find(|line| !line.trim().is_empty());
        return Err(Error::DoesNotRun(said.map_or_else(
            || status.to_string(),
            |line| {
                let line: String = line.trim().chars().take(MAX_SAID).collect();
                format!("{status}: {line}")
            },
        )));
    }
    let about: About = serde_json::from_slice(&stdout)
        .map_err(|_| Error::DoesNotRun("it did not say which version it is".to_owned()))?;
    if about.version != version {
        return Err(Error::DoesNotRun(format!(
            "it says it is version {}, not {version}",
            about.version
        )));
    }
    Ok(about)
}

/// What the first run writes to `pipe`, up to [`MAX_OUTPUT`] bytes.
async fn capped(pipe: Option<impl AsyncRead + Unpin>) -> Result<Vec<u8>, Error> {
    let mut said = Vec::new();
    if let Some(pipe) = pipe {
        pipe.take(MAX_OUTPUT + 1)
            .read_to_end(&mut said)
            .await
            .map_err(|error| Error::DoesNotRun(error.to_string()))?;
    }
    if said.len() as u64 > MAX_OUTPUT {
        return Err(Error::DoesNotRun(format!(
            "it wrote more than {}",
            size(MAX_OUTPUT)
        )));
    }
    Ok(said)
}

#[cfg(test)]
mod tests;
