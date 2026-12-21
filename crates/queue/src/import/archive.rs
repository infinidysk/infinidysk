//! Archive sets: stored RAR and 7z members mapped onto their volumes' segments, nested
//! archives included.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};

use infinidysk_archive::crypt::{Derived, Encryption, Kdf};
use infinidysk_archive::{Format, rar, sevenzip};
use infinidysk_core::crypt::{BLOCK, Crypt};
use infinidysk_core::{FileMeta, FilePart, MultipartFile, SlicedFile, media};

use super::articles::join_all;
use super::{
    ArchiveSet, ArchiveType, DERIVATIONS, Encrypted, Error, Job, NameSource, Origin, Output,
    Volume, failed, path_of,
};
use crate::names::{self, Kind};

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
pub(super) async fn key(job: &Job, name: &str, kdf: &Kdf) -> Result<Derived, Error> {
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
                    Ok(derived) => derived.map_err(|e| archive_error(job, name, &e)),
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

#[allow(clippy::struct_excessive_bools)] // reason: independent facts gathered from the headers
struct Member {
    name: String,
    size: Option<u64>,
    /// No two of its headers gave different sizes.
    sized: bool,
    /// A continuation with another name joined it.
    renamed: bool,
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

/// Reads `vols` as one group of RAR volumes. `named` says their file names put them in
/// one set; without it the group is every volume known only by its signature, which
/// may hold unrelated archives.
pub(super) async fn rar_set(
    job: &Arc<Job>,
    vols: Vec<Volume>,
    set: Option<usize>,
    named: bool,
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
            let opened = e
                .split_before
                .then(|| continued(&members, e, named))
                .flatten();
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
                    sized: true,
                    renamed: false,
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
            member.sized &= sizes_agree(member.size, e.size);
            member.renamed |= member.name != e.name;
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
                tracing::warn!(target: "infinidysk_queue::import", member = %m.name, reason = "RAR volumes are missing", "leaving out incomplete archive member");
                continue;
            }
            return Err(Error::Missing(format!(
                "{}: RAR volumes are missing",
                m.name
            )));
        }
        // A renamed join rests on the headers' sizes, so a header that disagrees before
        // or after it leaves nothing to check the join against.
        if m.renamed && !m.sized {
            return Err(Error::Missing(format!(
                "{}: RAR volumes are missing or inconsistent",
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

/// The open member that the continuation `e` belongs to.
///
/// Member names keep interleaved sets apart. Some posts rename the member after the
/// first volume, which unpackers ignore: they follow the volume order and keep the
/// first name. So in a `named` set a continuation that matches no name joins the only
/// open member, unless any two headers disagree about the member's size. Volumes
/// grouped by signature alone may be unrelated archives, so there only a name joins.
fn continued(members: &[Member], e: &rar::Entry, named: bool) -> Option<usize> {
    if let Some(i) = members.iter().rposition(|m| m.open && m.name == e.name) {
        return Some(i);
    }
    if !named {
        return None;
    }
    let mut open = members.iter().enumerate().filter(|(_, m)| m.open);
    let (i, m) = open.next()?;
    let same_size = m.sized && sizes_agree(m.size, e.size);
    (open.next().is_none() && same_size).then_some(i)
}

/// Whether two headers can describe one member: a size a header leaves out fits any.
fn sizes_agree(a: Option<u64>, b: Option<u64>) -> bool {
    a.zip(b).is_none_or(|(a, b)| a == b)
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
            .map_err(|e| archive_error(job, &vol.name, &e))?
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
            rar::Step::Entry(entry) => {
                // In RAR5, `volume.number` comes from the main header and no file header
                // can follow a `split_after` entry in the same volume.
                let stop = scanner.format() == Some(Format::Rar5) && entry.split_after;
                entries.push(entry);
                if stop {
                    break;
                }
            }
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

fn archive_error(job: &Job, name: &str, error: &infinidysk_archive::Error) -> Error {
    match error {
        infinidysk_archive::Error::WrongPassword => {
            Error::Password(format!("{name}: wrong archive password."))
        }
        // Only PAR2 can tell a damaged header from a wrong password, so let a repair check
        // the posted bytes when one may follow. An inner NZB has no queued source of its own:
        // its repair would replace the wrapper, and an ambiguous failure cannot justify that.
        infinidysk_archive::Error::EncryptedHeader => {
            let reason =
                format!("{name}: wrong archive password, or the encrypted header is damaged.");
            if job.repair && job.source.is_some() {
                failed(reason)
            } else {
                Error::Password(reason)
            }
        }
        other => failed(format!("{name}: {other}")),
    }
}

pub(super) async fn sevenzip_set(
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
            .map_err(|e| archive_error(job, &name, &e))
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

/// Archive levels inside the posted archives that are opened; deeper ones stay files.
const NESTED_DEPTH: usize = 3;

type Outputs<'a> = Pin<Box<dyn Future<Output = Result<Vec<Output>, Error>> + Send + 'a>>;

/// Archive sets keyed by kind, directory and set name, with numbered volumes.
type Sets = BTreeMap<(u8, Vec<String>, String), Vec<(u32, Volume)>>;

/// Replaces stored RAR and 7z archives among `outputs`, found at nesting `level`, with
/// their members, down to [`NESTED_DEPTH`].
pub(super) fn expand(job: &Arc<Job>, outputs: Vec<Output>, level: usize) -> Outputs<'_> {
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
            let mut volume = Volume::of(o.path.join("/"), &o.meta);
            // The outer archive can retain a whole numbered run even when
            // the inner member would discard the evidence for its offsets.
            volume.can_crop = !volume.parts.iter().any(|p| {
                p.segments
                    .items
                    .first()
                    .is_some_and(|s| job.bodies().keep_whole.contains(&s.id))
            });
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
        for ((kind, dir, name), mut members) in sets {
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
                0 => rar_set(job, vols, set, !name.is_empty()).await?,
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
