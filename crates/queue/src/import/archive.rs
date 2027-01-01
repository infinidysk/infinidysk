//! Archive sets: stored RAR and 7z members mapped onto their volumes' segments, nested
//! archives included.

use std::collections::{BTreeMap, HashMap, HashSet};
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
    ArchiveSet, ArchiveType, DERIVATIONS, Encrypted, Error, HEAD, Job, NameSource, Origin, Output,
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

struct Member {
    name: String,
    size: Option<u64>,
    stored: bool,
    encrypted: bool,
    /// From the first volume: the whole member is one CBC chain.
    crypt: Option<Encryption>,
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
    if scans.iter().all(|(_, v, ..)| v.number.is_some()) {
        scans.sort_by_key(|(_, v, ..)| v.number);
    } else if named {
        // The set lists `.part00` and `.part01` as one volume, in either order.
        scans.sort_by_cached_key(|(vol, ..)| part_place(&vol.name));
    }

    let chains = match rar_members(job, &scans, named) {
        // A volume that the NZB lists twice makes its members ambiguous. Keep that error if
        // the join still fails: a repair cannot tell the volumes apart.
        Err(error @ Error::Unrepairable(_)) if drop_copies(job, &mut scans) => {
            rar_members(job, &scans, named).or(Err(error))?
        }
        chains => chains?,
    };
    let mut members = Vec::new();
    for chain in chains {
        let mut member: Option<Member> = None;
        for (index, entry) in chain {
            let (vol, _, entries, _) = &scans[index];
            let e = &entries[entry];
            // An encrypted volume's offsets are plaintext; its chunk becomes a slice.
            let (part, chunk) = if vol.crypt.is_some() {
                let chunk = (e.data.start < e.data.end).then(|| (index, e.data.clone()));
                (Vec::new(), chunk)
            } else {
                (vol.part(e.data.clone(), e.split_after)?, None)
            };
            let member = member.get_or_insert_with(|| Member {
                name: e.name.clone(),
                size: e.size,
                stored: true,
                encrypted: false,
                crypt: e.crypt.clone(),
                parts: Vec::new(),
                chunks: Vec::new(),
            });
            member.parts.extend(part);
            member.chunks.extend(chunk);
            member.stored &= e.stored;
            member.encrypted |= e.encrypted;
            member.size = e.size.or(member.size);
        }
        members.extend(member);
    }

    let mut out = Vec::new();
    for m in members {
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
            // A size too large to pad matches no posted length.
            Some(_) => size
                .checked_next_multiple_of(BLOCK as u64)
                .unwrap_or(u64::MAX),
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

/// Keeps one of the volumes with the same file name, size, headers and first 16 KB,
/// and returns whether any went. Some indexers list each file several times, also as
/// separate uploads.
fn drop_copies(
    job: &Job,
    scans: &mut Vec<(Volume, rar::Volume, Vec<rar::Entry>, Option<Format>)>,
) -> bool {
    let (mut kept, mut copies) = (HashMap::new(), HashSet::new());
    for (i, (vol, header, entries, _)) in scans.iter().enumerate() {
        // Compare only volumes that start with their first article, by what the job holds.
        let [part] = &vol.parts[..] else { continue };
        let (0, Some(first)) = (part.data.start, part.segments.items.first()) else {
            continue;
        };
        let head = job.held(&first.id, 0, 0..vol.size().min(HEAD as u64));
        let Some((head, _)) = head.filter(|&(_, len)| len == u64::from(first.size)) else {
            continue;
        };
        let volume = (&vol.name, vol.size(), header.number, head);
        let alike: &mut Vec<usize> = kept.entry(volume).or_default();
        match alike.iter_mut().find(|other| scans[**other].2 == *entries) {
            // The kept entry can mix the articles of two uploads.
            Some(other) if scans[*other].0.disputed => {
                copies.insert(std::mem::replace(other, i));
            }
            Some(_) => {
                copies.insert(i);
            }
            None => alike.push(i),
        }
    }
    let mut at = 0..scans.len();
    scans.retain(|_| at.next().is_some_and(|i| !copies.contains(&i)));
    !copies.is_empty()
}

/// The entries of each member to import as `(scan, entry)` pairs, in the order the
/// members start. Blocked members are left out.
fn rar_members(
    job: &Job,
    scans: &[(Volume, rar::Volume, Vec<rar::Entry>, Option<Format>)],
    named: bool,
) -> Result<Vec<Vec<(usize, usize)>>, Error> {
    let (mut parts, mut members) = (Vec::new(), Vec::new());
    for (vol, (volume, header, entries, format)) in scans.iter().enumerate() {
        let place = match names::classify(&volume.name) {
            Kind::Rar { volume: v, .. } if named => {
                Some(part_place(&volume.name).unwrap_or_else(|| v.into()))
            }
            _ => None,
        };
        for (entry, e) in entries.iter().enumerate() {
            let blocked = blocked(job, &e.name);
            if e.split_before || e.split_after {
                let num = header.number.map(u64::from);
                parts.push(Part {
                    vol,
                    entry,
                    e,
                    num,
                    place,
                    format: *format,
                    blocked,
                });
            } else if !blocked {
                members.push(vec![(vol, entry)]);
            }
        }
    }
    let split = if in_order(&parts) {
        joined(&parts)?
    } else {
        by_name(&parts, named)?
    };
    let at = |i: usize| (parts[i].vol, parts[i].entry);
    members.extend(split.into_iter().map(|c| c.into_iter().map(at).collect()));
    members.sort_unstable_by_key(|m| m[0]);
    Ok(members)
}

/// Whether the blocklist drops the member `name`. Patterns match the file name, not its
/// folder.
fn blocked(job: &Job, name: &str) -> bool {
    let leaf = name.rsplit(['/', '\\']).find_map(names::sanitize);
    leaf.is_some_and(|leaf| job.blocks(&leaf))
}

/// Whether an incomplete member is left out like a missing sidecar: plain, not media.
fn optional(name: &str) -> bool {
    let leaf = name.rsplit(['/', '\\']).next().unwrap_or(name);
    names::classify(leaf) == Kind::Plain && media::kind(leaf).is_none()
}

fn warn_incomplete(name: &str) {
    tracing::warn!(target: "infinidysk_queue::import", member = %name, reason = "RAR volumes are missing", "leaving out incomplete archive member");
}

fn missing(name: &str, inconsistent: bool) -> Error {
    let or = if inconsistent { " or inconsistent" } else { "" };
    Error::Missing(format!("{name}: RAR volumes are missing{or}"))
}

/// Interleaved sets that a guess could mix: a repair cannot tell them apart either.
fn ambiguous(name: &str) -> Error {
    Error::Unrepairable(format!(
        "{name}: RAR continuation is ambiguous across volumes"
    ))
}

/// An entry that continues from an earlier volume or into a later one.
#[derive(Clone, Copy)]
struct Part<'a> {
    vol: usize,
    entry: usize,
    e: &'a rar::Entry,
    /// The volume number in the RAR headers.
    num: Option<u64>,
    /// The volume number in the file name, in a named set; see [`part_place`].
    place: Option<u64>,
    format: Option<Format>,
    blocked: bool,
}

impl<'a> Part<'a> {
    fn name(&self) -> &'a str {
        &self.e.name
    }

    fn head(&self) -> bool {
        !self.e.split_before
    }

    fn len(&self) -> u64 {
        self.e.data.end - self.e.data.start
    }
}

/// What the parts of a member so far say about the next one.
#[derive(Clone, Copy)]
struct Chain {
    /// The header number of the first part.
    base: Option<u64>,
    size: Option<u64>,
    len: u64,
    /// The highest file number of all parts, and of those without a header number.
    place: Option<u64>,
    loose: Option<u64>,
    format: Option<Format>,
    stored: bool,
    encrypted: bool,
}

impl Chain {
    fn new(head: &Part<'_>) -> Self {
        Self {
            base: head.num,
            size: head.e.size,
            len: head.len(),
            place: head.place,
            loose: head.place.filter(|_| head.num.is_none()),
            format: head.format,
            stored: head.e.stored,
            encrypted: head.e.encrypted,
        }
    }

    /// The chain with `p` as its part `pos`, if the headers allow it: header numbers count
    /// up from the first part, a part never comes from an earlier file than one whose
    /// place only the file names tell, and RAR4 and RAR5 or encrypted and plain parts never
    /// mix. `sized` also asks the sizes to agree, a
    /// middle part to leave bytes for the last one and the last one to fill the size.
    fn step(self, pos: u64, p: &Part<'_>, sized: bool) -> Option<Self> {
        let base = match (self.base, p.num) {
            (Some(b), Some(n)) if b.checked_add(pos) != Some(n) => return None,
            (None, Some(n)) => Some(n.checked_sub(pos)?),
            (b, _) => b,
        };
        let after = if p.num.is_some() {
            self.loose
        } else {
            self.place
        };
        let back = after.zip(p.place).is_some_and(|(a, b)| a > b);
        let mixed = p.format != self.format || p.e.encrypted != self.encrypted;
        if back || mixed || sized && !sizes_agree(self.size, p.e.size) {
            return None;
        }
        let next = Self {
            base,
            size: self.size.or(p.e.size),
            len: self.len.saturating_add(p.len()),
            place: self.place.max(p.place),
            loose: self.loose.max(p.place.filter(|_| p.num.is_none())),
            stored: self.stored && p.e.stored,
            ..self
        };
        let fits = |full| {
            if p.e.split_after {
                next.len < full
            } else {
                next.len == full
            }
        };
        (!sized || next.full().is_none_or(fits)).then_some(next)
    }

    /// The posted length of the whole member, if the headers tell it. Encrypted data is
    /// padded to whole blocks; a size too large to pad matches no length.
    fn full(&self) -> Option<u64> {
        let size = self.size.filter(|_| self.stored)?;
        let padded = size.checked_next_multiple_of(BLOCK as u64);
        Some(if self.encrypted {
            padded.unwrap_or(u64::MAX)
        } else {
            size
        })
    }
}

/// Whether file names order the volumes with split parts, so they can be joined the way
/// an unpacker does: the numbers in their names rise from volume to volume, header
/// numbers too where present, and no name starts or ends two members or goes on before
/// it starts.
fn in_order(parts: &[Part<'_>]) -> bool {
    let starts: HashSet<&str> = parts.iter().filter(|p| p.head()).map(Part::name).collect();
    let (mut started, mut ended) = (HashSet::new(), HashSet::new());
    let mut last: Option<(usize, Option<u64>, Option<u64>)> = None;
    parts.iter().all(|p| {
        let num = last.and_then(|(.., num)| num);
        let rises = match last {
            Some((vol, ..)) if vol == p.vol => true,
            Some((_, place, _)) => place < p.place && (p.num.is_none() || num < p.num),
            None => p.place.is_some(),
        };
        last = Some((p.vol, p.place, p.num.or(num)));
        let name = p.name();
        rises
            && if p.head() {
                started.insert(name)
            } else {
                // A member's parts come after its first and before its last part.
                !starts.contains(name)
                    || started.contains(name)
                        && !ended.contains(name)
                        && (p.e.split_after || ended.insert(name))
            }
    })
}

/// Joins the parts of a set that [`in_order`] accepts the way an unpacker does: a
/// continuation joins the open member with its name. Some posts rename the member after
/// the first volume, which unpackers ignore, so a continuation with a name no member
/// starts with joins the only open member, if it fits that member's size.
fn joined(parts: &[Part<'_>]) -> Result<Vec<Vec<usize>>, Error> {
    struct Started<'a> {
        head: Part<'a>,
        chain: Vec<usize>,
        state: Chain,
        open: bool,
        /// No two of its headers gave different sizes.
        sized: bool,
    }
    let starts: HashSet<&str> = parts.iter().filter(|p| p.head()).map(Part::name).collect();
    let (mut members, mut headless) = (Vec::<Started<'_>>::new(), Vec::new());
    for (i, p) in parts.iter().enumerate() {
        if p.head() {
            let (head, chain, state) = (*p, vec![i], Chain::new(p));
            let (open, sized) = (true, true);
            members.push(Started {
                head,
                chain,
                state,
                open,
                sized,
            });
            continue;
        }
        // A part of the same name joins whatever sizes the headers give; the member
        // fails once whole if any two disagree.
        let step = |m: &Started<'_>, p: &Part<'_>, sized| {
            let last = &parts[*m.chain.last()?];
            let pos = m.chain.len() as u64;
            (m.open && last.vol != p.vol && !skips(last, p))
                .then(|| m.state.step(pos, p, sized))
                .flatten()
        };
        let own = members
            .iter()
            .rposition(|m| m.open && m.head.name() == p.name());
        let join = if let Some(j) = own {
            step(&members[j], p, false).map(|state| (j, state))
        } else if starts.contains(p.name()) {
            None
        } else {
            // When the volume after an open member continues nothing, the file names are
            // wrong and do not keep the part from that member. Blocked members that
            // compete only for blocked or sidecar parts concern no output.
            let free = Part { place: None, ..*p };
            let sized = || members.iter().enumerate().filter(|(_, m)| m.sized);
            let astray = |m: &Started<'_>| {
                let next = m.state.place.and_then(|n| n.checked_add(1));
                uncut(parts, next, |e| e.split_before) && step(m, &free, true).is_some()
            };
            let rivals = sized().filter(|(_, m)| astray(m) || step(m, p, true).is_some());
            let rivals: Vec<_> = rivals.map(|(_, m)| &m.head).collect();
            let lost = |q: &Part<'_>| (q.blocked, optional(q.name()));
            if rivals.len() > 1 && (rivals.iter().any(|h| !h.blocked) || lost(p) == (false, false))
            {
                let first = rivals.into_iter().chain([p]).min_by_key(|q| lost(q));
                return Err(ambiguous(first.unwrap_or(p).name()));
            }
            let fit = sized().find_map(|(j, m)| Some((j, step(m, p, true)?)));
            // Blocked members and sidecars whose headers disagree are left out anyway.
            let open = members
                .iter()
                .filter(|m| m.open && !m.head.blocked && (m.sized || !optional(m.head.name())));
            fit.filter(|_| open.count() <= 1)
        };
        let Some((j, state)) = join else {
            headless.push(i);
            continue;
        };
        let m = &mut members[j];
        m.sized &= sizes_agree(m.state.size, p.e.size);
        (m.state, m.open) = (state, p.e.split_after);
        m.chain.push(i);
    }
    let (mut chains, mut error) = (Vec::new(), None);
    let mut dropped = Vec::new();
    for m in members {
        let whole = !m.open && m.state.full().is_none_or(|full| full == m.state.len);
        if whole && m.sized {
            chains.push(m.chain);
            continue;
        }
        dropped.extend(&m.chain[1..]);
        let name = m.head.name();
        // An incomplete blocked member must not hide a renamed part of a required one.
        let lost = m.chain[1..].iter().map(|&i| &parts[i]);
        let mut lost = lost.filter(|p| m.head.blocked && !p.blocked && !optional(p.name()));
        if let Some(p) = lost.next() {
            error.get_or_insert_with(|| missing(p.name(), false));
        } else if !m.head.blocked && !optional(name) {
            error.get_or_insert_with(|| missing(name, !m.open));
        } else if !m.head.blocked {
            warn_incomplete(name);
        }
    }
    for &i in &headless {
        let name = parts[i].name();
        if !parts[i].blocked && !optional(name) {
            error.get_or_insert_with(|| missing(name, false));
        } else if !parts[i].blocked {
            warn_incomplete(name);
        }
    }
    dropped.extend(headless);
    unrivalled(parts, chains, &dropped, true, error)
}

/// The place of a `.partNN.rar` file. [`names::classify`] counts `.part00` and `.part01`
/// as one place, which would hide a missing `.part01`. Bit 32 keeps these places apart
/// from those of `.rar` and `.rNN` names, so the two schemes never look adjacent.
fn part_place(name: &str) -> Option<u64> {
    let lower = name.to_ascii_lowercase();
    let (_, n) = lower.strip_suffix(".rar")?.rsplit_once(".part")?;
    let n: u32 = n
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| n.parse().ok())??;
    Some(u64::from(n) | 1 << 32)
}

/// Whether the volume with this file number has split parts but none that is `cut`, for
/// parts in file order.
fn uncut(parts: &[Part<'_>], place: Option<u64>, cut: fn(&rar::Entry) -> bool) -> bool {
    let from = parts.partition_point(|p| p.place < place);
    let there = || parts[from..].iter().take_while(|p| p.place == place);
    place.is_some() && there().next().is_some() && !there().any(|p| cut(p.e))
}

/// Whether the file names are wrong about a middle part: they put it in the first volume,
/// or next to a volume that has split parts but none to join it with.
fn misplaced(parts: &[Part<'_>], p: &Part<'_>) -> bool {
    let Some(place) = p.place else { return false };
    let before = place.checked_sub(1);
    // `.part00` or, if there is none, `.part01`; `.rar` in the other scheme.
    let first = place & u64::from(u32::MAX) <= place >> 32;
    first && !parts.iter().any(|q| q.place == before)
        || uncut(parts, before, |e| e.split_after)
        || uncut(parts, place.checked_add(1), |e| e.split_before)
}

/// Whether the file names do not show that `p` is in the file after `q`, and a header
/// number that [`Chain::step`] would check is missing. A known size does not settle it:
/// another member may end with as many bytes.
fn skips(q: &Part<'_>, p: &Part<'_>) -> bool {
    let next = q
        .place
        .zip(p.place)
        .is_none_or(|(a, b)| a.checked_add(1) == Some(b));
    !next && (q.num.is_none() || p.num.is_none())
}

/// Joins parts by member name, for volumes their file names do not order. Each start needs
/// exactly one complete chain of parts with its name or, in a named set, one that the
/// headers prove with renamed parts; see [`proven`]. A part that could belong elsewhere
/// fails the set rather than risk a member made of two files' bytes.
fn by_name(parts: &[Part<'_>], named: bool) -> Result<Vec<Vec<usize>>, Error> {
    let mut names: BTreeMap<&str, (Vec<usize>, Vec<usize>)> = BTreeMap::new();
    for (i, p) in parts.iter().enumerate() {
        let (heads, rest) = names.entry(p.name()).or_default();
        if p.head() { heads } else { rest }.push(i);
    }
    // In a named set a spare last part may be the renamed last part of the one incomplete
    // blocked member it completes.
    let absorbed = |i: usize| {
        let p = &parts[i];
        if !named || p.e.split_after {
            return false;
        }
        let closes = |&(h, b): &(usize, &Part<'_>)| {
            b.blocked
                && b.head()
                && b.vol != p.vol
                && b.name() != p.name()
                && !skips(b, p)
                && Chain::new(b).step(1, p, true).is_some()
                && matches!(complete(parts, h, &names[b.name()].1), Found::None)
        };
        let mut heads = parts.iter().enumerate().filter(closes);
        heads.next().is_some() && heads.next().is_none()
    };
    let unplaced: Vec<Part<'_>> = parts.iter().map(|p| Part { place: None, ..*p }).collect();
    let mut owners = vec![0_usize; parts.len()];
    let (mut chains, mut incomplete) = (Vec::new(), Vec::new());
    let mut open_heads = Vec::new();
    for (&name, (heads, rest)) in &names {
        let blocked = heads.iter().chain(rest).any(|&i| parts[i].blocked);
        let loose = heads.iter().chain(rest).any(|&i| parts[i].num.is_none());
        let (mut open, first) = (Vec::new(), chains.len());
        for &h in heads {
            let gap = |c: &[usize]| c.windows(2).any(|w| skips(&parts[w[0]], &parts[w[1]]));
            match complete(parts, h, rest) {
                Found::One(chain) if gap(&chain) => open.push(h),
                Found::One(chain) => {
                    for &i in &chain[1..] {
                        owners[i] += 1;
                    }
                    chains.push(chain);
                }
                Found::None => open.push(h),
                Found::Many if blocked => open.push(h),
                Found::Many => return Err(ambiguous(name)),
            }
        }
        if blocked {
            // A blocked start that shares a part, or that only file names keep from
            // another part, stays open to compete.
            let doubt = |c: &&Vec<usize>| {
                c[1..].iter().any(|&i| owners[i] > 1)
                    || loose && matches!(complete(&unplaced, c[0], rest), Found::Many)
            };
            open.extend(chains[first..].iter().filter(doubt).map(|c| c[0]));
        }
        open_heads.extend(&open);
        if blocked {
            continue;
        }
        let used = |i: &usize| owners[*i] > 0;
        let spare: Vec<usize> = rest.iter().copied().filter(|i| !used(i)).collect();
        // A part two chains use, or a start without a chain or a spare middle part that
        // could lead into a used part, leaves doubt about which member a part is in.
        let middles = spare
            .iter()
            .filter(|&&i| parts[i].e.split_after && parts[i].num != Some(0));
        let starts: Vec<usize> = open.iter().chain(middles).copied().collect();
        let leads_in =
            |ps: &[Part<'_>], a: &usize| rest.iter().any(|b| used(b) && leads(&ps[*a], &ps[*b]));
        if rest.iter().any(|&i| owners[i] > 1) || starts.iter().any(|a| leads_in(parts, a)) {
            return Err(ambiguous(name));
        }
        // File names can be listed in any order, so where header numbers are missing, the
        // order of the files alone must not keep a start or a part from a used chain.
        if loose && (heads.len() > 1 || !(open.is_empty() && spare.is_empty())) {
            let doubt = |h: &usize| match complete(&unplaced, *h, rest) {
                Found::Many => true,
                Found::One(chain) => open.contains(h) && chain[1..].iter().any(used),
                Found::None => false,
            };
            if heads.iter().any(doubt) || starts.iter().any(|a| leads_in(&unplaced, a)) {
                return Err(ambiguous(name));
            }
        }
        let left = spare.iter().copied().filter(|&i| !absorbed(i));
        let left: Vec<usize> = open.iter().copied().chain(left).collect();
        if left.is_empty() {
            continue;
        }
        incomplete.push((name, left));
        if optional(name) {
            continue;
        }
        // A middle part that could follow either of two open starts, or one of two that
        // could follow one start, when a last part could end the member.
        let mut taken = HashSet::new();
        let ends = rest.iter().any(|&i| !parts[i].e.split_after);
        for &h in open.iter().filter(|_| ends) {
            let mut fits = spare.iter().filter(|&&c| {
                let (head, c) = (&parts[h], &parts[c]);
                c.e.split_after && c.vol != head.vol && Chain::new(head).step(1, c, true).is_some()
            });
            let first = fits.next();
            if fits.next().is_some() || first.is_some_and(|c| !taken.insert(*c)) {
                return Err(ambiguous(name));
            }
        }
    }
    let spare: Vec<usize> = (0..parts.len())
        .filter(|&i| !parts[i].head() && owners[i] == 0)
        .collect();
    // Only a named set renames parts.
    let renamed = if named { &spare[..] } else { &[] };
    // A start that spare parts could finish in two ways, or with a part another open start
    // could use, is in doubt; the listing order settles neither. A blocked start only
    // competes, and a doubt names a required member first.
    let mut taken: HashMap<usize, usize> = HashMap::new();
    let mut kept = HashSet::new();
    open_heads.sort_by_cached_key(|&h: &usize| (parts[h].blocked, optional(parts[h].name())));
    for &h in &open_heads {
        let blocked = parts[h].blocked;
        let chain = match complete(&unplaced, h, renamed) {
            Found::One(chain) => chain,
            Found::Many if !blocked => return Err(ambiguous(parts[h].name())),
            // A blocked start that could go on in several ways competes for every part it
            // could lead into that another start uses or that a required member may need.
            Found::Many => {
                let lost = |&i: &usize| {
                    let owner = taken.get(&i).map(|&o| &parts[o]);
                    let p = owner.unwrap_or(&parts[i]);
                    let needed = owner.is_some() || !p.blocked && !optional(p.name());
                    (needed && leads(&unplaced[h], &unplaced[i])).then(|| p.name())
                };
                if let Some(name) = renamed.iter().filter_map(lost).min() {
                    return Err(ambiguous(name));
                }
                continue;
            }
            Found::None => continue,
        };
        for &i in &chain[1..] {
            if let Some(&owner) = taken.get(&i) {
                return Err(ambiguous(parts[owner].name()));
            }
            // A blocked start claims only a part that a required member may need.
            if !blocked {
                taken.insert(i, h);
            } else if !parts[i].blocked && !optional(parts[i].name()) {
                taken.insert(i, i);
            }
        }
        // As in [`joined`], a part with the name of another start is not a renamed one.
        let own = |&i: &usize| {
            let name = parts[i].name();
            name == parts[h].name() || names[name].0.is_empty()
        };
        if !blocked && chain[1..].iter().all(own) && proven(&unplaced, &chain, &open_heads, &spare)
        {
            kept.extend(chain.iter().copied());
            chains.push(chain);
        }
    }
    let mut error = None;
    for (name, left) in incomplete {
        if left.iter().all(|i| kept.contains(i)) {
            continue;
        }
        if optional(name) {
            warn_incomplete(name);
        } else {
            error.get_or_insert_with(|| missing(name, false));
        }
    }
    unrivalled(&unplaced, chains, &spare, named, error)
}

/// Whether the headers alone prove a complete `chain` with renamed parts: each part has a
/// volume number and the member's size, and no other open start or spare middle part could
/// lead into one of them.
fn proven(parts: &[Part<'_>], chain: &[usize], open_heads: &[usize], spare: &[usize]) -> bool {
    let middles = spare.iter().filter(|&&i| parts[i].e.split_after);
    let members: HashSet<usize> = chain.iter().copied().collect();
    let mut others = open_heads
        .iter()
        .chain(middles)
        .filter(|i| !members.contains(i));
    chain
        .iter()
        .all(|&i| parts[i].num.is_some() && parts[i].e.size.is_some())
        && !others.any(|&o| chain[1..].iter().any(|&i| leads(&parts[o], &parts[i])))
}

/// The complete `chains`, then `error`. A `spare` part that no complete chain uses and
/// that could take the place of a part of a complete member leaves doubt about which bytes
/// are the member's; only in a `named` set may it carry another member's name. A blocked
/// member that such a part could continue settles none of its parts that have no header
/// number or another name, and fails a required member it took a part of.
fn unrivalled(
    parts: &[Part<'_>],
    mut chains: Vec<Vec<usize>>,
    spare: &[usize],
    named: bool,
    error: Option<Error>,
) -> Result<Vec<Vec<usize>>, Error> {
    // Whether one of `rivals` could be part `pos` of `chain` for some `pos`.
    let contested = |chain: &[usize], rivals: &[usize]| {
        let mut state = Chain::new(&parts[chain[0]]);
        let whole = (1..).zip(&chain[1..]).fold(state, |state, (pos, &i)| {
            state.step(pos, &parts[i], false).unwrap_or(state)
        });
        (1..chain.len()).any(|pos| {
            // A rival middle must follow the previous part as surely as a join. The file
            // names do not place a rival last part, nor a middle that they misplace and
            // that could replace the one in the chain.
            let held = &parts[chain[pos]];
            let fits = |&r: &usize| {
                let (q, prev) = (&parts[r], &parts[chain[pos - 1]]);
                let step = |q| state.step(pos as u64, q, true);
                let swaps = |next: Chain| {
                    held.e.split_after
                        && held.len() == q.len()
                        && next.base.zip(whole.base).is_none_or(|(a, b)| a == b)
                        && next.full().is_none_or(|full| full == whole.len)
                        && misplaced(parts, q)
                };
                (named || q.name() == parts[chain[0]].name())
                    && step(&Part { place: None, ..*q }).is_some_and(|next| {
                        !q.e.split_after || step(q).is_some() && !skips(prev, q) || swaps(next)
                    })
                    && !chain.contains(&r)
                    && chain[..pos].iter().all(|&j| parts[j].vol != q.vol)
            };
            let found = rivals.iter().any(fits);
            state = state.step(pos as u64, held, false).unwrap_or(state);
            found
        })
    };
    let mut rivals = spare.to_vec();
    for chain in chains
        .iter()
        .filter(|c| parts[c[0]].blocked && contested(c, spare))
    {
        let name = parts[chain[0]].name();
        let required = |&&i: &&usize| !parts[i].blocked && !optional(parts[i].name());
        if let Some(&i) = chain[1..].iter().find(required) {
            return Err(ambiguous(parts[i].name()));
        }
        let loose = |&&i: &&usize| parts[i].num.is_none() || parts[i].name() != name;
        rivals.extend(chain[1..].iter().filter(loose));
    }
    if let Some(chain) = chains
        .iter()
        .find(|c| !parts[c[0]].blocked && contested(c, &rivals))
    {
        return Err(ambiguous(parts[chain[0]].name()));
    }
    chains.retain(|c| !parts[c[0]].blocked);
    error.map_or(Ok(chains), Err)
}

/// Whether `b` could come after `a` in one member, with or without parts between them.
fn leads(a: &Part<'_>, b: &Part<'_>) -> bool {
    let nums = a.num.zip(b.num);
    let unnumbered = a.num.is_none() && b.num.is_none();
    let back = unnumbered && a.place.zip(b.place).is_some_and(|(x, y)| x > y);
    if a.vol == b.vol
        || a.format != b.format
        || a.e.encrypted != b.e.encrypted
        || !sizes_agree(a.e.size, b.e.size)
        || nums.is_some_and(|(x, y)| y <= x)
        || back
    {
        return false;
    }
    let next = nums.is_some_and(|(x, y)| x.checked_add(1) == Some(y));
    let len = a.len().saturating_add(b.len());
    let both = Chain {
        size: a.e.size.or(b.e.size),
        stored: a.e.stored && b.e.stored,
        ..Chain::new(a)
    };
    // A middle part `a` leaves room for its head. Without both numbers, a last part may
    // follow the head `a` at once or after a gap.
    both.full()
        .is_none_or(|full| match (a.head(), next, b.e.split_after) {
            (true, true, false) => len == full,
            (true, true, true) => len <= full,
            (true, false, false) if nums.is_none() => len <= full,
            _ => len < full,
        })
}

enum Found {
    None,
    One(Vec<usize>),
    Many,
}

/// The complete chains from the start `head` through the continuations in `pool`, up to
/// two. A search that runs too long counts as two. It keeps its own stack, so thousands
/// of volumes cannot overflow the thread's.
fn complete(parts: &[Part<'_>], head: usize, pool: &[usize]) -> Found {
    let first = &parts[head];
    let fits = |p: &Part<'_>| {
        p.vol != first.vol
            && p.format == first.format
            && p.e.encrypted == first.e.encrypted
            && sizes_agree(first.e.size, p.e.size)
    };
    let pool: Vec<usize> = pool.iter().copied().filter(|&i| fits(&parts[i])).collect();
    let (ends, middles): (Vec<&Part<'_>>, Vec<_>) = pool
        .iter()
        .map(|&i| &parts[i])
        .partition(|p| !p.e.split_after);
    // Without a last part, or with too few bytes for the whole size, no chain completes.
    let most = |full: u64| {
        let longest = ends.iter().map(|p| p.len()).max().unwrap_or(0);
        let all = middles
            .iter()
            .fold(first.len(), |n, p| n.saturating_add(p.len()));
        pool.iter().all(|&i| parts[i].e.stored) && all.saturating_add(longest) < full
    };
    if ends.is_empty() || Chain::new(first).full().is_some_and(most) {
        return Found::None;
    }
    let pool = &pool[..];
    let vols = parts.iter().map(|p| p.vol + 1).max().unwrap_or(0);
    let mut by_num: HashMap<Option<u64>, Vec<usize>> = HashMap::new();
    for &i in pool {
        by_num.entry(parts[i].num).or_default().push(i);
    }
    let get = |num| by_num.get(&num).map_or(&[][..], Vec::as_slice);
    // The continuations that may be part `pos` of a chain whose first part is `base`.
    let candidates = |base: Option<u64>, pos: u64| match base {
        Some(b) => [
            b.checked_add(pos).map_or(&[][..], |n| get(Some(n))),
            get(None),
        ],
        None => [pool, &[]],
    };
    // The bytes in parts with each number or a higher one, and in those without a number.
    // A chain that the parts after it cannot fill is given up at once; otherwise a single
    // unnumbered volume in a long set would use up the budget.
    let sum = |ps: &[usize]| {
        ps.iter()
            .map(|&i| parts[i].len())
            .fold(0, u64::saturating_add)
    };
    let mut from: BTreeMap<u64, u64> = BTreeMap::new();
    for (num, ps) in &by_num {
        from.extend(num.map(|n| (n, sum(ps))));
    }
    let mut numbered = 0_u64;
    for bytes in from.values_mut().rev() {
        numbered = numbered.saturating_add(*bytes);
        *bytes = numbered;
    }
    let loose = sum(get(None));
    let fills = |next: &Chain, pos: u64, used: u64| {
        let after = next.base.map_or(numbered, |base| {
            let later = from
                .range(base.saturating_add(pos).saturating_add(1)..)
                .next();
            later.map_or(0, |(_, &bytes)| bytes)
        });
        let left = after.saturating_add(loose.saturating_sub(used));
        next.full()
            .is_none_or(|full| next.len.saturating_add(left) >= full)
    };
    let mut in_chain = vec![false; vols];
    in_chain[parts[head].vol] = true;
    let mut chain = vec![head];
    // One frame per part of `chain`: the chain up to that part, the bytes of its
    // continuations without a number, and candidates tried.
    let mut stack = vec![(Chain::new(&parts[head]), 0_u64, 0_usize)];
    let (mut found, mut budget) = (None, (parts.len() * 8).max(4_096));
    while let Some((state, used, tried)) = stack.last_mut() {
        let (state, used, pos) = (*state, *used, chain.len() as u64);
        let [numbered, unnumbered] = candidates(state.base, pos);
        let next = numbered.get(*tried);
        let next = next.or_else(|| unnumbered.get(*tried - numbered.len()));
        *tried += 1;
        let Some(&i) = next else {
            stack.pop();
            if let Some(j) = chain.pop() {
                in_chain[parts[j].vol] = false;
            }
            continue;
        };
        let p = &parts[i];
        let Some(next) = (!in_chain[p.vol])
            .then(|| state.step(pos, p, true))
            .flatten()
        else {
            continue;
        };
        let used = used.saturating_add(p.num.map_or(p.len(), |_| 0));
        if p.e.split_after && !fills(&next, pos, used) {
            continue;
        }
        if budget == 0 || !p.e.split_after && found.is_some() {
            return Found::Many;
        }
        budget -= 1;
        if p.e.split_after {
            in_chain[p.vol] = true;
            chain.push(i);
            stack.push((next, used, 0));
        } else {
            found = Some([&chain[..], &[i]].concat());
        }
    }
    found.map_or(Found::None, Found::One)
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
) -> Result<(Volume, rar::Volume, Vec<rar::Entry>, Option<Format>), Error> {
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
    Ok((vol, header, entries, scanner.format()))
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
