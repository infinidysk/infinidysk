//! Archive sets: stored RAR and 7z members mapped onto their volumes' segments, nested
//! archives included.

use std::collections::{BTreeMap, BTreeSet, HashMap};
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

struct ScannedVolume {
    vol: Volume,
    format: Option<Format>,
    /// Zero-based volume number from the RAR header, or filled from filename numbering
    /// when the named set uses a single consistent scheme that agrees with headers.
    number: Option<u32>,
    entries: Vec<rar::Entry>,
}

#[allow(clippy::struct_excessive_bools)] // reason: independent facts gathered from the headers
struct Member {
    name: String,
    format: Option<Format>,
    size: Option<u64>,
    /// Packed byte length accumulated across the entries joined so far.
    packed_len: u64,
    /// Volume number of the last entry joined, when known or inferred from a consecutive join.
    last_volume: Option<u32>,
    /// Index in `scans` of the last entry joined (a volume cannot continue itself).
    last_scan: usize,
    /// Started with `split_before`: no first part was seen.
    headless: bool,
    /// Disqualified as an ambiguous blocked member or uncompletable plain sidecar.
    dropped: bool,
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

fn leaf_of(name: &str) -> &str {
    name.rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(name)
}

/// Parses filename volume numbering as `(is_part_scheme, raw_number)`: `.partNN.rar`
/// yields `(true, NN)` (keeping `.part00` distinct from `.part01`), while `.rar` yields
/// `(false, 0)` and `.r00`..`.z99` yield `(false, 1..)`.
fn filename_volume_key(name: &str) -> Option<(bool, u32)> {
    let lower = leaf_of(name).to_ascii_lowercase();
    let (stem, ext) = lower.rsplit_once('.')?;
    if ext == "rar" {
        if let Some((_, part)) = stem.rsplit_once(".part")
            && !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = part.parse::<u32>()
        {
            return Some((true, n));
        }
        return Some((false, 0));
    }
    let letter = ext.bytes().next()?;
    if matches!(letter, b'r'..=b'z')
        && ext.len() == 3
        && ext[1..].bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = ext[1..].parse::<u32>()
    {
        return Some((false, u32::from(letter - b'r') * 100 + n + 1));
    }
    None
}

/// Fills missing header volume numbers from filename numbering in a `named` set when
/// filenames carry a uniform scheme with distinct values that agrees with every header
/// number present (allowing one constant offset when leading volumes are missing).
fn apply_filename_numbers(scans: &mut [ScannedVolume], named: bool) {
    if !named || scans.len() < 2 {
        return;
    }
    let Some(keys): Option<Vec<(bool, u32)>> = scans
        .iter()
        .map(|s| filename_volume_key(&s.vol.name))
        .collect()
    else {
        return;
    };
    let is_part = keys[0].0;
    if !keys.iter().all(|&(part, _)| part == is_part) {
        return;
    }
    let nums: Vec<u32> = keys.into_iter().map(|(_, n)| n).collect();
    // A repeated filename number (e.g. two `.part01.rar` from different folders) leaves
    // the order to listing and member headers instead of guessing a duplicate number.
    let mut distinct = nums.clone();
    distinct.sort_unstable();
    distinct.dedup();
    if distinct.len() != nums.len() {
        return;
    }
    let min = distinct[0];
    let positions: Vec<u32> = if is_part {
        nums.into_iter().map(|n| n - min).collect()
    } else {
        // Old-style archivers sometimes start at `.r01` after `.rar` (skipping `.r00`).
        let skip_r00 = min == 0 && !nums.contains(&1);
        nums.into_iter()
            .map(|n| if skip_r00 && n >= 2 { n - 1 } else { n })
            .collect()
    };
    // Every header number present must share one constant offset from `positions`.
    let mut offset: Option<u32> = None;
    for (scan, &pos) in scans.iter().zip(&positions) {
        if let Some(h) = scan.number {
            let Some(diff) = h.checked_sub(pos) else {
                return;
            };
            if offset.is_some_and(|prev| prev != diff) {
                return;
            }
            offset = Some(diff);
        }
    }
    let shift = offset.unwrap_or(0);
    for (scan, pos) in scans.iter_mut().zip(positions) {
        if scan.number.is_none() {
            scan.number = pos.checked_add(shift);
        }
    }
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
    let mut scans = join_all(vols.into_iter().map(|vol| {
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
    apply_filename_numbers(&mut scans, named);
    // Repeated numbers are interleaved sets; member names, formats and sizes keep them apart.
    // Keep listing order when any volume lacks a number so an unnumbered middle part is not
    // pushed past a higher-numbered closing volume.
    let sorted_by_number = scans.iter().all(|s| s.number.is_some());
    if sorted_by_number {
        scans.sort_by_key(|s| s.number);
    }

    let members = RarAssembly::new(job, &scans, named, sorted_by_number).run()?;

    let mut out = Vec::new();
    for m in members {
        let leaf = leaf_of(&m.name);
        // A member never imported needs no streamable flags.
        if job.blocks(leaf) {
            continue;
        }
        if m.dropped || m.open || m.headless {
            // Like a missing sidecar: an incomplete plain non-media member is left out.
            if names::classify(leaf) == Kind::Plain && media::kind(leaf).is_none() {
                tracing::warn!(target: "infinidysk_queue::import", member = %m.name, reason = "RAR volumes are missing", "leaving out incomplete archive member");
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
                        slices.extend(scans[index].vol.slice(job, range).await?);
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

/// Most paths `RarAssembly::has_closing_part` tracks at one volume before it stops
/// narrowing lengths and accepts any closer a path reaches.
const MAX_REACHABLE_LENGTHS: usize = 4096;

/// Candidate parts keyed by volume number, or by scan index for unnumbered volumes.
type PartsBy<'e, K> = BTreeMap<K, Vec<&'e rar::Entry>>;

/// Joins split entries across `scans` into members, failing without repair if multiple
/// open members or remaining continuations plausibly fit a possible output.
struct RarAssembly<'a> {
    job: &'a Job,
    scans: &'a [ScannedVolume],
    named: bool,
    sorted_by_number: bool,
    /// Name -> entry coordinates, built only for unsorted scans so distinct-name lookups
    /// stay linear instead of scanning every volume.
    entries_by_name: HashMap<&'a str, Vec<(usize, usize)>>,
    members: Vec<Member>,
    open_members: Vec<usize>,
    headless_entries: Vec<(usize, usize)>,
    skip_entries: Vec<(usize, usize)>,
}

impl<'a> RarAssembly<'a> {
    fn new(job: &'a Job, scans: &'a [ScannedVolume], named: bool, sorted_by_number: bool) -> Self {
        let mut entries_by_name: HashMap<&'a str, Vec<(usize, usize)>> = HashMap::new();
        if !sorted_by_number {
            for (s_idx, scan) in scans.iter().enumerate() {
                for (e_idx, e) in scan.entries.iter().enumerate() {
                    entries_by_name
                        .entry(e.name.as_str())
                        .or_default()
                        .push((s_idx, e_idx));
                }
            }
        }
        Self {
            job,
            scans,
            named,
            sorted_by_number,
            entries_by_name,
            members: Vec::new(),
            open_members: Vec::new(),
            headless_entries: Vec::new(),
            skip_entries: Vec::new(),
        }
    }

    fn run(mut self) -> Result<Vec<Member>, Error> {
        for (scan_idx, scan) in self.scans.iter().enumerate() {
            if self.sorted_by_number
                && let Some(cur) = scan.number
            {
                // Retire open members whose next consecutive volume has already passed so
                // an abandoned member cannot block a renamed continuation of a later one.
                // `m.open` stays `true` so the abandoned member is still dropped or failed.
                self.open_members.retain(|&i| {
                    self.members[i]
                        .last_volume
                        .is_none_or(|prev| prev.checked_add(1).is_some_and(|want| cur <= want))
                });
            }
            for (entry_idx, e) in scan.entries.iter().enumerate() {
                if self.skip_entries.contains(&(scan_idx, entry_idx)) {
                    continue;
                }
                // An encrypted volume's offsets are plaintext; its chunk becomes a slice.
                let (part, chunk) = if scan.vol.crypt.is_some() {
                    let chunk = (e.data.start < e.data.end).then(|| (scan_idx, e.data.clone()));
                    (Vec::new(), chunk)
                } else {
                    (scan.vol.part(e.data.clone(), e.split_after)?, None)
                };
                let opened = if e.split_before {
                    let matches = self.matching_members((scan_idx, entry_idx));
                    if matches.is_empty() {
                        if let Some(m) = self.ambiguous_renamed_target((scan_idx, entry_idx), e) {
                            return Err(Error::Unrepairable(format!(
                                "{}: RAR continuation is ambiguous across volumes",
                                m.name
                            )));
                        }
                        if !self.sorted_by_number {
                            let later_openers =
                                self.later_competing_openers((scan_idx, entry_idx), e, &[]);
                            if later_openers.len() > 1
                                && let Some(opener) = later_openers.iter().find(|opener| {
                                    self.can_complete_output(
                                        opener,
                                        (scan_idx, entry_idx),
                                        (scan_idx, entry_idx),
                                        e,
                                    )
                                })
                            {
                                return Err(Error::Unrepairable(format!(
                                    "{}: RAR continuation is ambiguous across volumes",
                                    opener.name
                                )));
                            }
                        }
                        None
                    } else {
                        let per_match: Vec<(usize, Vec<(usize, usize)>)> = matches
                            .iter()
                            .copied()
                            .map(|i| {
                                let comps = self.competing_continuations(i, (scan_idx, entry_idx));
                                (i, comps)
                            })
                            .collect();
                        let later_openers = if self.sorted_by_number {
                            Vec::new()
                        } else {
                            self.later_competing_openers((scan_idx, entry_idx), e, &matches)
                        };
                        let ambiguous = matches.len() > 1
                            || !later_openers.is_empty()
                            || per_match.iter().any(|(_, comps)| !comps.is_empty());
                        if ambiguous {
                            let affected_name = per_match
                                .iter()
                                .find_map(|(i, comps)| {
                                    let m = &self.members[*i];
                                    let ok = self.can_complete_output(
                                        m,
                                        (scan_idx, entry_idx),
                                        (scan_idx, entry_idx),
                                        e,
                                    ) || comps.iter().any(|&(cs, ce)| {
                                        self.can_complete_output(
                                            m,
                                            (scan_idx, entry_idx),
                                            (cs, ce),
                                            &self.scans[cs].entries[ce],
                                        )
                                    });
                                    ok.then(|| m.name.clone())
                                })
                                .or_else(|| {
                                    later_openers
                                        .iter()
                                        .find(|opener| {
                                            self.can_complete_output(
                                                opener,
                                                (scan_idx, entry_idx),
                                                (scan_idx, entry_idx),
                                                e,
                                            )
                                        })
                                        .map(|opener| opener.name.clone())
                                });
                            if let Some(name) = affected_name {
                                return Err(Error::Unrepairable(format!(
                                    "{name}: RAR continuation is ambiguous across volumes"
                                )));
                            }
                            // Every matching open member is blocked or an uncompletable plain
                            // sidecar. Close and drop them, skipping only competitors that no
                            // other still-open member fits and no later-opened one owns by name.
                            for &(i, _) in &per_match {
                                self.members[i].open = false;
                                self.members[i].dropped = true;
                                self.open_members.retain(|&idx| idx != i);
                            }
                            for (i, comps) in per_match {
                                let dropped_name = &self.members[i].name;
                                for (cs, ce) in comps {
                                    let other_entry = &self.scans[cs].entries[ce];
                                    let fits_other_open = self.open_members.iter().any(|&oi| {
                                        self.members[oi].name == other_entry.name
                                            && fits(
                                                &self.members[oi],
                                                &self.scans[cs],
                                                cs,
                                                other_entry,
                                            )
                                    }) || (other_entry.name != *dropped_name
                                        && !self
                                            .renamed_candidates((cs, ce), (scan_idx, entry_idx))
                                            .is_empty());
                                    let owned_by_other_opener = other_entry.name != *dropped_name
                                        && self.has_owner_for(
                                            (cs, ce),
                                            (scan_idx, entry_idx),
                                            (scan_idx, entry_idx),
                                        );
                                    if !fits_other_open && !owned_by_other_opener {
                                        self.skip_entries.push((cs, ce));
                                    }
                                }
                            }
                            continue;
                        }
                        Some(matches[0])
                    }
                } else {
                    None
                };
                let entry_len = e.data.end.saturating_sub(e.data.start);
                let member_idx = if let Some(i) = opened {
                    let member = &mut self.members[i];
                    member.packed_len = member.packed_len.saturating_add(entry_len);
                    member.last_volume = scan
                        .number
                        .or_else(|| member.last_volume.and_then(|n| n.checked_add(1)));
                    member.last_scan = scan_idx;
                    member.size = member.size.or(e.size);
                    i
                } else {
                    if e.split_before {
                        self.headless_entries.push((scan_idx, entry_idx));
                    }
                    self.members.push(Member {
                        name: e.name.clone(),
                        format: scan.format,
                        size: e.size,
                        packed_len: entry_len,
                        last_volume: scan.number,
                        last_scan: scan_idx,
                        headless: e.split_before,
                        dropped: false,
                        stored: true,
                        encrypted: false,
                        crypt: e.crypt.clone(),
                        open: false,
                        parts: Vec::new(),
                        chunks: Vec::new(),
                    });
                    self.members.len() - 1
                };
                let member = &mut self.members[member_idx];
                member.parts.extend(part);
                member.chunks.extend(chunk);
                member.stored &= e.stored;
                member.encrypted |= e.encrypted;
                member.open = e.split_after;
                if e.split_after {
                    if !self.open_members.contains(&member_idx) {
                        self.open_members.push(member_idx);
                    }
                } else {
                    self.open_members.retain(|&idx| idx != member_idx);
                }
            }
        }
        Ok(self.members)
    }

    /// Open members that the continuation at `at` plausibly continues.
    fn matching_members(&self, at: (usize, usize)) -> Vec<usize> {
        let scan = &self.scans[at.0];
        let e = &scan.entries[at.1];
        let same: Vec<usize> = self
            .open_members
            .iter()
            .copied()
            .filter(|&i| {
                let m = &self.members[i];
                m.name == e.name && fits(m, scan, at.0, e)
            })
            .collect();
        if !same.is_empty() || !self.named {
            return same;
        }
        self.renamed_target(at).into_iter().collect()
    }

    /// In a named set, the one open member the renamed continuation at `at` joins: no open
    /// member of its name can take it and exactly one open member fits it, so an abandoned
    /// member that cannot take it does not block the one that can.
    fn renamed_target(&self, at: (usize, usize)) -> Option<usize> {
        match self.renamed_candidates(at, at)[..] {
            [i] => Some(i),
            _ => None,
        }
    }

    /// In a named set, every open member the renamed continuation at `coord` fits when
    /// assembly reaches `at`, or none when an open member of its own name can take it.
    fn renamed_candidates(&self, coord: (usize, usize), at: (usize, usize)) -> Vec<usize> {
        if !self.named || self.has_open_owner_for(coord, at, at) {
            return Vec::new();
        }
        let scan = &self.scans[coord.0];
        let e = &scan.entries[coord.1];
        self.open_members
            .iter()
            .copied()
            .filter(|&i| fits(&self.members[i], scan, coord.0, e))
            .collect()
    }

    /// The first member that can still produce an output when the renamed continuation `e`
    /// at `at` fits several open members, so nothing tells which one it continues. A
    /// continuation that an opener still to come can reach by its own name is not renamed.
    fn ambiguous_renamed_target(&self, at: (usize, usize), e: &rar::Entry) -> Option<&Member> {
        let fitting = self.renamed_candidates(at, at);
        if fitting.len() < 2 || self.has_owner_for(at, at, at) {
            return None;
        }
        fitting
            .into_iter()
            .map(|i| &self.members[i])
            .find(|m| self.can_complete_output(m, at, at, e))
    }

    /// Whether the unread continuation at `coord` competes for `self.members[m_idx]` when
    /// assembly reaches `at`: by name, or as a renamed continuation that fits it, unless a
    /// member of its own name can take it. One that fits several open members competes for
    /// each, because closing the others would leave it a single target.
    fn competes_for(&self, m_idx: usize, coord: (usize, usize), at: (usize, usize)) -> bool {
        let m = &self.members[m_idx];
        let scan = &self.scans[coord.0];
        let other = &scan.entries[coord.1];
        if other.name == m.name {
            return fits(m, scan, coord.0, other);
        }
        self.renamed_candidates(coord, at).contains(&m_idx) && !self.has_owner_for(coord, at, at)
    }

    /// Unskipped continuations (after `at`, plus earlier headless entries when scans are
    /// not sorted by volume number) that could also continue `self.members[m_idx]`.
    fn competing_continuations(&self, m_idx: usize, at: (usize, usize)) -> Vec<(usize, usize)> {
        let m = &self.members[m_idx];
        let mut competitors = Vec::new();
        // Without a named set only same-name entries join, so the name index finds them all.
        if !self.sorted_by_number && !self.named {
            if let Some(coords) = self.entries_by_name.get(m.name.as_str()) {
                for &(s_idx, e_idx) in coords {
                    if (s_idx, e_idx) == at || self.skip_entries.contains(&(s_idx, e_idx)) {
                        continue;
                    }
                    if (s_idx, e_idx) < at && !self.headless_entries.contains(&(s_idx, e_idx)) {
                        continue;
                    }
                    let scan = &self.scans[s_idx];
                    let other = &scan.entries[e_idx];
                    if other.split_before && fits(m, scan, s_idx, other) {
                        competitors.push((s_idx, e_idx));
                    }
                }
            }
            return competitors;
        }
        if !self.sorted_by_number {
            for &(s_idx, e_idx) in &self.headless_entries {
                if (s_idx, e_idx) == at || self.skip_entries.contains(&(s_idx, e_idx)) {
                    continue;
                }
                if self.competes_for(m_idx, (s_idx, e_idx), at) {
                    competitors.push((s_idx, e_idx));
                }
            }
        }
        for (s_idx, scan) in self.scans.iter().enumerate().skip(at.0) {
            if self.sorted_by_number
                && let (Some(prev), Some(have)) = (m.last_volume, scan.number)
                && prev.checked_add(1).is_none_or(|want| have > want)
            {
                break;
            }
            let start_entry = if s_idx == at.0 { at.1 + 1 } else { 0 };
            for (e_idx, other) in scan.entries.iter().enumerate().skip(start_entry) {
                if !other.split_before || self.skip_entries.contains(&(s_idx, e_idx)) {
                    continue;
                }
                if self.competes_for(m_idx, (s_idx, e_idx), at) {
                    competitors.push((s_idx, e_idx));
                }
            }
        }
        competitors
    }

    /// Whether a member can take the continuation at `coord` by its own name once assembly
    /// passes `at`: one still open, or one a split opener after `at` starts. A closed,
    /// dropped or retired member cannot. The part at `taken` is joined elsewhere.
    fn has_owner_for(
        &self,
        coord: (usize, usize),
        at: (usize, usize),
        taken: (usize, usize),
    ) -> bool {
        let name = self.scans[coord.0].entries[coord.1].name.as_str();
        self.has_open_owner_for(coord, at, taken)
            || self
                .unread_split_openers(name, at)
                .any(|m| self.can_reach(&m, coord, at, taken))
    }

    /// Whether a member still open can take the continuation at `coord` by its own name, as
    /// in `has_owner_for`. An open member that cannot take it does not reserve it.
    fn has_open_owner_for(
        &self,
        coord: (usize, usize),
        at: (usize, usize),
        taken: (usize, usize),
    ) -> bool {
        let name = self.scans[coord.0].entries[coord.1].name.as_str();
        self.open_members
            .iter()
            .map(|&i| &self.members[i])
            .any(|m| m.name == name && self.can_reach(m, coord, at, taken))
    }

    /// The members that unskipped split openers named `name` after `at` start.
    fn unread_split_openers<'s>(
        &'s self,
        name: &'s str,
        at: (usize, usize),
    ) -> impl Iterator<Item = Member> + 's {
        // The name index exists only for unsorted scans.
        let indexed = self.entries_by_name.get(name).into_iter().flatten();
        let scanned = self.entries_from(at).filter(move |&(s_idx, e_idx)| {
            self.sorted_by_number && self.scans[s_idx].entries[e_idx].name == name
        });
        indexed
            .copied()
            .chain(scanned)
            .filter(move |coord| *coord > at && !self.skip_entries.contains(coord))
            .filter_map(|coord| self.split_opener(coord))
    }

    /// Whether `owner` can take the continuation at `coord`: the headers agree, and when
    /// both volumes are numbered, unconsumed middle parts lead from one to the other.
    // ponytail: without both numbers only the headers are checked, so an owner with no
    // middle part to reach `coord` still counts. Upgrade to the unnumbered search
    // `has_closing_part` does if real sets need it.
    fn can_reach(
        &self,
        owner: &Member,
        coord: (usize, usize),
        at: (usize, usize),
        taken: (usize, usize),
    ) -> bool {
        let scan = &self.scans[coord.0];
        let e = &scan.entries[coord.1];
        if owner.last_scan == coord.0 {
            return false;
        }
        let volumes = owner.last_volume.zip(scan.number);
        if volumes.is_some_and(|(prev, have)| prev >= have) {
            return false;
        }
        let gap = volumes.map(|(prev, have)| have - prev - 1);
        if !headers_agree(owner, scan, e, owner.headless || gap != Some(0)) {
            return false;
        }
        let Some((prev, have)) = volumes.filter(|_| gap != Some(0)) else {
            return true;
        };
        // Volume numbers come from headers, so bound the walk by the volumes there are.
        if gap.is_some_and(|gap| gap as usize > self.scans.len()) {
            return false;
        }

        let (numbered, unnumbered) = self.middles_between(owner, (prev, have), coord, at, taken);
        let plain_stored = owner.stored && !owner.encrypted && !owner.headless;
        // Any unnumbered middle can stand in for a numbered volume, each at most once.
        let start = BTreeSet::from([ClosingPath {
            len: plain_stored.then_some(owner.packed_len),
            size: owner.size,
            loose: 0,
            closer: false,
        }]);
        let mut paths = with_unnumbered(start, &unnumbered);
        for v in prev + 1..have {
            let entries = numbered.get(&v).map_or(&[][..], Vec::as_slice);
            let mut next: BTreeSet<ClosingPath> = paths
                .iter()
                .flat_map(|path| entries.iter().filter_map(|other| path.with(other)))
                .collect();
            next.extend(paths.iter().filter_map(|path| {
                let loose = path.loose.checked_sub(1)?;
                Some(ClosingPath { loose, ..*path })
            }));
            if next.is_empty() {
                return false;
            }
            cap_lengths(&mut next);
            paths = next;
        }
        // Every chosen unnumbered part must have taken a volume.
        paths
            .iter()
            .filter(|path| path.loose == 0)
            .filter_map(|path| path.with(e))
            .any(|path| e.split_after || path.closes())
    }

    /// The unconsumed middle parts `owner` can join between volumes `prev` and `have` on
    /// its way to `coord`, by volume number, and those in unnumbered volumes by scan.
    fn middles_between(
        &self,
        owner: &Member,
        (prev, have): (u32, u32),
        coord: (usize, usize),
        at: (usize, usize),
        taken: (usize, usize),
    ) -> (PartsBy<'_, u32>, PartsBy<'_, usize>) {
        // The members each name can stand for: those still open and those unread openers
        // start. A middle that one of its own name can take is not a renamed part of `owner`.
        // ponytail: volumes and headers decide that, not whether parts lead there, because
        // `can_reach` calls this. Upgrade to a bounded search if real sets need it.
        let unread: Vec<Member> = if self.named {
            self.entries_from(at)
                .filter(|coord| !self.skip_entries.contains(coord))
                .filter_map(|coord| self.split_opener(coord))
                .collect()
        } else {
            Vec::new()
        };
        let mut by_name: HashMap<&str, Vec<&Member>> = HashMap::new();
        let open = self.open_members.iter().map(|&i| &self.members[i]);
        for m in open.chain(&unread) {
            by_name.entry(&m.name).or_default().push(m);
        }

        let mut numbered: PartsBy<'_, u32> = BTreeMap::new();
        let mut unnumbered: PartsBy<'_, usize> = BTreeMap::new();
        for (s_idx, e_idx) in self.unconsumed(at) {
            let scan = &self.scans[s_idx];
            let other = &scan.entries[e_idx];
            if (s_idx, e_idx) == taken
                || s_idx == coord.0
                || s_idx == owner.last_scan
                || scan.number.is_some_and(|v| v <= prev || v >= have)
                || !other.split_before
                || !other.split_after
                || !headers_agree(owner, scan, other, true)
                || self.skip_entries.contains(&(s_idx, e_idx))
            {
                continue;
            }
            let joins = other.name == owner.name
                || (self.named
                    && !by_name
                        .get(other.name.as_str())
                        .into_iter()
                        .flatten()
                        .any(|m| {
                            m.last_scan != s_idx
                                && m.last_volume
                                    .zip(scan.number)
                                    .is_none_or(|(last, v)| last < v)
                                && headers_agree(m, scan, other, true)
                        }));
            if !joins {
                continue;
            }
            match scan.number {
                Some(v) => numbered.entry(v).or_default().push(other),
                None => unnumbered.entry(s_idx).or_default().push(other),
            }
        }
        (numbered, unnumbered)
    }

    /// Every entry from `at` on, in listing order.
    fn entries_from(&self, at: (usize, usize)) -> impl Iterator<Item = (usize, usize)> + '_ {
        (at.0..self.scans.len())
            .flat_map(|s_idx| (0..self.scans[s_idx].entries.len()).map(move |e_idx| (s_idx, e_idx)))
            .filter(move |&coord| coord >= at)
    }

    /// The entries no member holds when assembly reaches `at`: all from there on, and the
    /// headless ones before it.
    fn unconsumed(&self, at: (usize, usize)) -> BTreeSet<(usize, usize)> {
        self.headless_entries
            .iter()
            .copied()
            .chain(self.entries_from(at))
            .collect()
    }

    /// The member the entry at `(s_idx, e_idx)` opens when it is a split opener, as it is
    /// before any continuation joins it.
    fn split_opener(&self, (s_idx, e_idx): (usize, usize)) -> Option<Member> {
        let scan = &self.scans[s_idx];
        let opener = &scan.entries[e_idx];
        (!opener.split_before && opener.split_after).then(|| Member {
            name: opener.name.clone(),
            format: scan.format,
            size: opener.size,
            packed_len: opener.data.end.saturating_sub(opener.data.start),
            last_volume: scan.number,
            last_scan: s_idx,
            headless: false,
            dropped: false,
            stored: opener.stored,
            encrypted: opener.encrypted,
            crypt: None,
            open: true,
            parts: Vec::new(),
            chunks: Vec::new(),
        })
    }

    /// Whether the continuation at `coord` belongs to a member other than `m`, as assembly
    /// assigns it: a differently named continuation joins `m` only in a named set where no
    /// member of that name can take it. The part at `taken` is joined elsewhere.
    fn owned_by_another(
        &self,
        m: &Member,
        coord: (usize, usize),
        at: (usize, usize),
        taken: (usize, usize),
    ) -> bool {
        self.scans[coord.0].entries[coord.1].name != m.name
            && (!self.named || self.has_owner_for(coord, at, taken))
    }

    /// For unsorted scans, split openers in later scans that could also own continuation `e`
    /// at `at`, which fits the open members `matches`: those named `e.name`, or of any name
    /// when `e` is a renamed continuation.
    fn later_competing_openers(
        &self,
        at: (usize, usize),
        e: &rar::Entry,
        matches: &[usize],
    ) -> Vec<Member> {
        let cur_scan = &self.scans[at.0];
        let competing = |coord: (usize, usize)| {
            if coord.0 <= at.0 || self.skip_entries.contains(&coord) {
                return None;
            }
            self.split_opener(coord)
                .filter(|opener| fits(opener, cur_scan, at.0, e))
        };
        // As in `renamed_candidates`, an open member of its name that can take it rules a
        // renamed join out. One that joins no open member can still belong to a later opener
        // of its name.
        let renamed = self.named
            && !self.has_open_owner_for(at, at, at)
            && !(matches.is_empty() && self.has_owner_for(at, at, at));
        if renamed {
            return self.entries_from(at).filter_map(competing).collect();
        }
        self.entries_by_name
            .get(e.name.as_str())
            .into_iter()
            .flatten()
            .copied()
            .filter_map(competing)
            .collect()
    }

    /// Whether `m` joined with continuation `e` at `cand` (evaluated while processing `at`)
    /// can still produce a real output. Blocked members and plain non-media sidecars without
    /// a plausible first or last part are dropped rather than failing the job.
    fn can_complete_output(
        &self,
        m: &Member,
        at: (usize, usize),
        cand: (usize, usize),
        e: &rar::Entry,
    ) -> bool {
        let leaf = leaf_of(&m.name);
        if self.job.blocks(leaf) {
            return false;
        }
        if names::classify(leaf) == Kind::Plain && media::kind(leaf).is_none() {
            if m.headless {
                return false;
            }
            if e.split_after && !self.has_closing_part(m, at, cand, e) {
                return false;
            }
        }
        true
    }

    /// Whether the parts assembly had not consumed when it reached `at` can complete `m`
    /// after middle continuation `e` at `cand`, in whatever order the scans are listed.
    ///
    /// Numbered volumes only join in number order, so they are walked by number. A part in
    /// an unnumbered volume can take any position, so those are chosen first, each volume
    /// at most once, and then fill the positions the walk does not take from a numbered
    /// volume.
    fn has_closing_part(
        &self,
        m: &Member,
        at: (usize, usize),
        cand: (usize, usize),
        e: &rar::Entry,
    ) -> bool {
        let cur_vol = self.scans[cand.0]
            .number
            .or_else(|| m.last_volume.and_then(|n| n.checked_add(1)));
        let cur_len = e.data.end.saturating_sub(e.data.start);
        let known_size = m.size.or(e.size);
        let plain_stored = m.stored && e.stored && !m.encrypted && !e.encrypted;
        let Some(base_len) = m.packed_len.checked_add(cur_len) else {
            return false;
        };

        // A renamed `cand` that also fits another open member is not settled as `m`'s, so a
        // closer that member reaches through it by name stays with that member.
        let contested = self.renamed_candidates(cand, at).len() > 1;
        let taken = if contested { at } else { cand };

        // The scans of `cand` and `m`'s last part cannot hold another part of `m`.
        let mut numbered: PartsBy<'_, u32> = BTreeMap::new();
        let mut unnumbered: PartsBy<'_, usize> = BTreeMap::new();
        for (s_idx, e_idx) in self.unconsumed(at) {
            let scan = &self.scans[s_idx];
            let other = &scan.entries[e_idx];
            if s_idx == cand.0
                || s_idx == m.last_scan
                || !other.split_before
                || other.encrypted != m.encrypted
                || !sizes_agree(known_size, other.size)
                || m.format.zip(scan.format).is_some_and(|(a, b)| a != b)
                || self.skip_entries.contains(&(s_idx, e_idx))
                || self.owned_by_another(m, (s_idx, e_idx), at, taken)
            {
                continue;
            }
            match scan.number {
                Some(v) if cur_vol.is_some_and(|cur| v <= cur) => {}
                Some(v) => numbered.entry(v).or_default().push(other),
                None => unnumbered.entry(s_idx).or_default().push(other),
            }
        }

        let start = BTreeSet::from([ClosingPath {
            len: plain_stored.then_some(base_len),
            size: known_size,
            loose: 0,
            closer: false,
        }]);
        let start = with_unnumbered(start, &unnumbered);
        if start.iter().any(ClosingPath::closes) {
            return true;
        }

        // Without a known volume to start from, any numbered volume can be the first, and
        // unnumbered parts can sit before it, so not all of them have to follow.
        let floating = cur_vol.is_none();
        let (mut last, mut paths) = match cur_vol {
            Some(cur) => (cur, start.clone()),
            None => (0, BTreeSet::new()),
        };
        for (&v, entries) in &numbered {
            // Unnumbered parts fill the volumes skipped since `last`. One of them must
            // stay to close a path that took an unnumbered closer.
            let fill = |path: &ClosingPath, positions: u32| {
                let loose = path.loose.checked_sub(positions)?;
                (loose > 0 || !path.closer).then_some(ClosingPath { loose, ..*path })
            };
            let before: BTreeSet<ClosingPath> = paths
                .iter()
                .filter_map(|path| fill(path, v.saturating_sub(last).saturating_sub(1)))
                .collect();
            if before.is_empty() && !floating {
                return false;
            }
            let mut next: BTreeSet<ClosingPath> =
                before.iter().filter_map(|path| fill(path, 1)).collect();
            let first = start.iter().filter(|_| floating);
            for path in before.iter().chain(first) {
                for other in entries {
                    let Some(joined) = path.with(other) else {
                        continue;
                    };
                    // A numbered closer comes last, so no unnumbered part may be left to
                    // place. An unnumbered closer takes the last of those left.
                    let unplaced = !other.split_after && joined.loose > 0 && !floating;
                    if !unplaced && joined.closes() {
                        return true;
                    }
                    if other.split_after {
                        next.insert(joined);
                    }
                }
            }
            cap_lengths(&mut next);
            (last, paths) = (v, next);
        }
        false
    }
}

/// A chain of parts `RarAssembly::has_closing_part` can join to a member.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ClosingPath {
    /// Packed length so far, or `None` when it is not checked: the parts are encrypted or
    /// not stored, or there were too many lengths to track. It then matches any total.
    len: Option<u64>,
    /// The first size a header on the path declared, as the join keeps it.
    size: Option<u64>,
    /// Chosen parts from unnumbered volumes that have no position yet.
    loose: u32,
    /// Whether the path has its closing part.
    closer: bool,
}

impl ClosingPath {
    /// The path with `other` joined, or `None` when `other` cannot be on it.
    fn with(&self, other: &rar::Entry) -> Option<Self> {
        let closer = !other.split_after;
        if (closer && self.closer) || !sizes_agree(self.size, other.size) {
            return None;
        }
        let size = self.size.or(other.size);
        let len = match self.len {
            Some(len) if other.stored => {
                Some(len.checked_add(other.data.end.saturating_sub(other.data.start))?)
            }
            _ => None,
        };
        len_fits(len, size).then_some(Self {
            len,
            size,
            closer: closer || self.closer,
            ..*self
        })
    }

    /// Whether the path has a closing part and its length meets the declared size.
    fn closes(&self) -> bool {
        self.closer && len_closes(self.len, self.size)
    }
}

/// `paths` extended with every choice of parts from `unnumbered` volumes, by scan, taking at
/// most one part from each. The chosen parts are `loose` until they are given a position.
fn with_unnumbered(
    mut paths: BTreeSet<ClosingPath>,
    unnumbered: &PartsBy<'_, usize>,
) -> BTreeSet<ClosingPath> {
    for entries in unnumbered.values() {
        let extended: Vec<ClosingPath> = paths
            .iter()
            .flat_map(|path| entries.iter().filter_map(|other| path.with(other)))
            .map(|path| ClosingPath {
                loose: path.loose + 1,
                ..path
            })
            .collect();
        paths.extend(extended);
        cap_lengths(&mut paths);
    }
    paths
}

/// Stops tracking lengths once `paths` holds more than `MAX_REACHABLE_LENGTHS`.
// ponytail: past the cap, any closer a path reaches is accepted (fail the job instead of
// dropping the member). Upgrade to interval merging if real sets ever hit the cap.
fn cap_lengths(paths: &mut BTreeSet<ClosingPath>) {
    if paths.len() > MAX_REACHABLE_LENGTHS {
        *paths = paths
            .iter()
            .map(|path| ClosingPath { len: None, ..*path })
            .collect();
    }
}

/// Whether a middle part's path length stays within the member's checked `total`.
fn len_fits(len: Option<u64>, total: Option<u64>) -> bool {
    len.zip(total).is_none_or(|(len, total)| len <= total)
}

/// Whether a closer's path length meets the member's checked `total`.
fn len_closes(len: Option<u64>, total: Option<u64>) -> bool {
    len.zip(total).is_none_or(|(len, total)| len == total)
}

/// Whether continuation `e` from `scan` can follow `m` based on headers already read.
fn fits(m: &Member, scan: &ScannedVolume, scan_idx: usize, e: &rar::Entry) -> bool {
    if !m.open || m.last_scan == scan_idx {
        return false;
    }
    if m.last_volume
        .zip(scan.number)
        .is_some_and(|(prev, next)| prev.checked_add(1) != Some(next))
    {
        return false;
    }
    headers_agree(m, scan, e, m.headless)
}

/// Whether the headers and packed lengths of `m` and continuation `e` from `scan` can
/// describe one member. `parts_missing` says other parts may add to the length, so a closer
/// does not have to complete it.
fn headers_agree(m: &Member, scan: &ScannedVolume, e: &rar::Entry, parts_missing: bool) -> bool {
    if m.format.zip(scan.format).is_some_and(|(a, b)| a != b) {
        return false;
    }
    if !sizes_agree(m.size, e.size) || m.encrypted != e.encrypted {
        return false;
    }
    if m.stored
        && e.stored
        && !m.encrypted
        && !e.encrypted
        && let Some(total) = m.size.or(e.size)
    {
        let Some(len) = m
            .packed_len
            .checked_add(e.data.end.saturating_sub(e.data.start))
        else {
            return false;
        };
        if e.split_after || parts_missing {
            if len > total {
                return false;
            }
        } else if len != total {
            return false;
        }
    }
    true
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

async fn scan_rar(job: &Job, vol: Volume, set: Option<usize>) -> Result<ScannedVolume, Error> {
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
    let format = scanner.format();
    job.note_set(set, |s| s.rar(format));
    let number = scanner.volume().number;
    Ok(ScannedVolume {
        vol,
        format,
        number,
        entries,
    })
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
        if job.blocks(leaf_of(&e.name)) {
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
            let archive = if kind == 0 {
                ArchiveType::Rar5
            } else {
                ArchiveType::SevenZip
            };
            let set = job.open_set(archive, level, &dir)?;
            let mut found = if kind == 0 {
                let vols = members.into_iter().map(|(_, v)| v).collect();
                rar_set(job, vols, set, !name.is_empty()).await?
            } else {
                let (numbers, vols): (Vec<u32>, Vec<Volume>) = members.into_iter().unzip();
                sevenzip_set(job, vols, &numbers, set).await?
            };
            for o in &mut found {
                o.path.splice(0..0, dir.iter().cloned());
            }
            out.extend(expand(job, found, level + 1).await?);
        }
        Ok(out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(
        name: &str,
        size: Option<u64>,
        len: u64,
        split_before: bool,
        split_after: bool,
    ) -> rar::Entry {
        rar::Entry {
            name: name.to_owned(),
            data: 0..len,
            size,
            crc32: None,
            split_before,
            split_after,
            stored: true,
            solid: false,
            encrypted: false,
            crypt: None,
        }
    }

    fn scanned_named(
        name: &str,
        format: Format,
        number: Option<u32>,
        entries: Vec<rar::Entry>,
    ) -> ScannedVolume {
        ScannedVolume {
            vol: Volume::of(
                name.to_owned(),
                &FileMeta::Multipart(MultipartFile {
                    parts: Vec::new(),
                    crypt: None,
                }),
            ),
            format: Some(format),
            number,
            entries,
        }
    }

    fn scanned(format: Format, number: Option<u32>, entries: Vec<rar::Entry>) -> ScannedVolume {
        scanned_named("vol.rar", format, number, entries)
    }

    fn open_member(
        name: &str,
        format: Format,
        size: Option<u64>,
        packed_len: u64,
        last_volume: Option<u32>,
        headless: bool,
    ) -> Member {
        Member {
            name: name.to_owned(),
            format: Some(format),
            size,
            packed_len,
            last_volume,
            last_scan: 0,
            headless,
            dropped: false,
            stored: true,
            encrypted: false,
            crypt: None,
            open: true,
            parts: Vec::new(),
            chunks: Vec::new(),
        }
    }

    #[test]
    fn leaf_of_handles_separators_and_trailing_slashes() {
        assert_eq!(leaf_of("sub\\dir\\notes.txt"), "notes.txt");
        assert_eq!(leaf_of("sub/readme.txt/"), "readme.txt");
        assert_eq!(leaf_of("plain.mkv"), "plain.mkv");
    }

    #[test]
    fn apply_filename_numbers_handles_part00_r01_gaps_and_duplicates() {
        let vol = |name: &str, h: Option<u32>| scanned_named(name, Format::Rar4, h, vec![]);

        // .part00..part03 stays distinct and consecutive (0..4).
        let mut part00 = vec![
            vol("p.part00.rar", None),
            vol("p.part01.rar", None),
            vol("p.part02.rar", None),
            vol("p.part03.rar", None),
        ];
        apply_filename_numbers(&mut part00, true);
        assert_eq!(
            part00.iter().map(|s| s.number).collect::<Vec<_>>(),
            [Some(0), Some(1), Some(2), Some(3)]
        );

        // .rar/.r01/.r02/.r03 (skipping .r00) maps to 0..4.
        let mut r01 = vec![
            vol("g.rar", None),
            vol("g.r01", None),
            vol("g.r02", None),
            vol("g.r03", None),
        ];
        apply_filename_numbers(&mut r01, true);
        assert_eq!(
            r01.iter().map(|s| s.number).collect::<Vec<_>>(),
            [Some(0), Some(1), Some(2), Some(3)]
        );

        // Missing middle volume (.part03 absent) preserves the gap (0, 1, 3, 4).
        let mut missing_mid = vec![
            vol("m.part01.rar", None),
            vol("m.part02.rar", None),
            vol("m.part04.rar", None),
            vol("m.part05.rar", None),
        ];
        apply_filename_numbers(&mut missing_mid, true);
        assert_eq!(
            missing_mid.iter().map(|s| s.number).collect::<Vec<_>>(),
            [Some(0), Some(1), Some(3), Some(4)]
        );

        // All volumes sharing one filename stay None.
        let mut shared = vec![vol("a.rar", None), vol("a.rar", None), vol("a.rar", None)];
        apply_filename_numbers(&mut shared, true);
        assert!(shared.iter().all(|s| s.number.is_none()));

        // Any repeated filename number leaves unknown numbers None, keeps header numbers.
        let mut repeated = vec![
            vol("s.part01.rar", None),
            vol("s.part01.rar", Some(4)),
            vol("s.part02.rar", None),
        ];
        apply_filename_numbers(&mut repeated, true);
        assert_eq!(
            repeated.iter().map(|s| s.number).collect::<Vec<_>>(),
            [None, Some(4), None]
        );
    }

    #[test]
    fn fits_enforces_volume_format_and_packed_length_bounds() {
        let m = open_member("clip.mkv", Format::Rar4, Some(100), 40, Some(0), false);
        let good_mid = entry("clip.mkv", Some(100), 30, true, true);
        let over_mid = entry("clip.mkv", Some(100), 61, true, true);
        let short_end = entry("clip.mkv", Some(100), 50, true, false);
        let exact_end = entry("clip.mkv", Some(100), 60, true, false);

        // Same scan index cannot continue itself.
        let same_scan = scanned(Format::Rar4, Some(1), vec![]);
        assert!(!fits(&m, &same_scan, 0, &good_mid));
        // Format mismatch rejected.
        let rar5 = scanned(Format::Rar5, Some(1), vec![]);
        assert!(!fits(&m, &rar5, 1, &good_mid));
        // Non-consecutive volume number rejected.
        let skipped = scanned(Format::Rar4, Some(2), vec![]);
        assert!(!fits(&m, &skipped, 1, &good_mid));
        // Middle part exceeding total rejected; exact final part accepted; short final rejected.
        let next = scanned(Format::Rar4, Some(1), vec![]);
        assert!(fits(&m, &next, 1, &good_mid));
        assert!(!fits(&m, &next, 1, &over_mid));
        assert!(!fits(&m, &next, 1, &short_end));
        assert!(fits(&m, &next, 1, &exact_end));
    }

    #[test]
    fn has_closing_part_rejects_same_volume_number_and_missing_gap_volume() {
        let m = open_member("notes.bin", Format::Rar4, Some(100), 30, Some(0), false);
        let mid_a = entry("notes.bin", Some(100), 30, true, true);
        let mid_b = entry("notes.bin", Some(100), 30, true, true);
        let same_num_end = entry("notes.bin", Some(100), 40, true, false);
        let next_num_end = entry("notes.bin", Some(100), 40, true, false);
        let gap_end = entry("notes.bin", Some(100), 20, true, false);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );

        // A final part with volume number 1 cannot follow a middle part also numbered 1.
        let scans_conflict = vec![
            scanned(
                Format::Rar4,
                Some(0),
                vec![entry("notes.bin", Some(100), 30, false, true)],
            ),
            scanned(Format::Rar4, Some(1), vec![mid_a.clone()]),
            scanned(Format::Rar4, Some(1), vec![mid_b.clone()]),
            scanned(Format::Rar4, Some(1), vec![same_num_end]),
        ];
        let asm = RarAssembly::new(&job, &scans_conflict, false, true);
        assert!(!asm.has_closing_part(&m, (1, 0), (1, 0), &mid_a));

        // A final part in volume 3 without any volume 2 middle part cannot bridge the gap.
        let scans_gap = vec![
            scanned(
                Format::Rar4,
                Some(0),
                vec![entry("notes.bin", Some(100), 30, false, true)],
            ),
            scanned(Format::Rar4, Some(1), vec![mid_a.clone()]),
            scanned(Format::Rar4, Some(1), vec![mid_b.clone()]),
            scanned(Format::Rar4, Some(3), vec![gap_end.clone()]),
        ];
        let asm = RarAssembly::new(&job, &scans_gap, false, true);
        assert!(!asm.has_closing_part(&m, (1, 0), (1, 0), &mid_a));

        // A volume 2 middle part whose length pushes the path over 100 bytes (30+30+50+20)
        // cannot bridge the gap either.
        let scans_over_len = vec![
            scanned(
                Format::Rar4,
                Some(0),
                vec![entry("notes.bin", Some(100), 30, false, true)],
            ),
            scanned(Format::Rar4, Some(1), vec![mid_a.clone()]),
            scanned(Format::Rar4, Some(1), vec![mid_b.clone()]),
            scanned(
                Format::Rar4,
                Some(2),
                vec![entry("notes.bin", Some(100), 50, true, true)],
            ),
            scanned(Format::Rar4, Some(3), vec![gap_end]),
        ];
        let asm = RarAssembly::new(&job, &scans_over_len, false, true);
        assert!(!asm.has_closing_part(&m, (1, 0), (1, 0), &mid_a));

        // A final part in volume 2 with exact remaining length (30 + 30 + 40 == 100) can close it.
        let scans_valid = vec![
            scanned(
                Format::Rar4,
                Some(0),
                vec![entry("notes.bin", Some(100), 30, false, true)],
            ),
            scanned(Format::Rar4, Some(1), vec![mid_a.clone()]),
            scanned(Format::Rar4, Some(1), vec![mid_b]),
            scanned(Format::Rar4, Some(2), vec![next_num_end]),
        ];
        let asm = RarAssembly::new(&job, &scans_valid, false, true);
        assert!(asm.has_closing_part(&m, (1, 0), (1, 0), &mid_a));
    }

    #[test]
    fn has_closing_part_requires_an_attainable_total_not_just_one_in_bounds() {
        // Opener 10 + volume 1 middle 10; volume 2 offers 10 or 30; volume 3 closes with 10.
        // Paths reach 40 or 60, never 50, even though 50 lies within [40, 60].
        let m = open_member("notes.bin", Format::Rar4, Some(50), 10, Some(0), false);
        let mid_1 = entry("notes.bin", Some(50), 10, true, true);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let scans_for = |mid_2_lens: &[u64]| {
            let mut scans = vec![
                scanned(
                    Format::Rar4,
                    Some(0),
                    vec![entry("notes.bin", Some(50), 10, false, true)],
                ),
                scanned(Format::Rar4, Some(1), vec![mid_1.clone()]),
            ];
            for &len in mid_2_lens {
                scans.push(scanned(
                    Format::Rar4,
                    Some(2),
                    vec![entry("notes.bin", Some(50), len, true, true)],
                ));
            }
            scans.push(scanned(
                Format::Rar4,
                Some(3),
                vec![entry("notes.bin", Some(50), 10, true, false)],
            ));
            scans
        };

        let unattainable = scans_for(&[10, 30]);
        let asm = RarAssembly::new(&job, &unattainable, false, true);
        assert!(!asm.has_closing_part(&m, (1, 0), (1, 0), &mid_1));

        // Control: a 20-byte volume 2 middle reaches exactly 50.
        let attainable = scans_for(&[20]);
        let asm = RarAssembly::new(&job, &attainable, false, true);
        assert!(asm.has_closing_part(&m, (1, 0), (1, 0), &mid_1));
    }

    #[test]
    fn has_closing_part_unsorted_requires_a_length_some_middle_path_reaches() {
        // Unsorted, unnumbered: opener 10 + middle 10, then a 30-byte middle and a 10-byte
        // closer. Paths reach 30 or 60, never 50, though 30 alone is under the total.
        let m = open_member("notes.bin", Format::Rar4, Some(50), 10, None, false);
        let mid_1 = entry("notes.bin", Some(50), 10, true, true);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let scans_for = |mid_2_len: u64| {
            vec![
                scanned(
                    Format::Rar4,
                    None,
                    vec![entry("notes.bin", Some(50), 10, false, true)],
                ),
                scanned(Format::Rar4, None, vec![mid_1.clone()]),
                scanned(
                    Format::Rar4,
                    None,
                    vec![entry("notes.bin", Some(50), mid_2_len, true, true)],
                ),
                scanned(
                    Format::Rar4,
                    None,
                    vec![entry("notes.bin", Some(50), 10, true, false)],
                ),
            ]
        };

        let unattainable = scans_for(30);
        let asm = RarAssembly::new(&job, &unattainable, false, false);
        assert!(!asm.has_closing_part(&m, (1, 0), (1, 0), &mid_1));

        // Control: a 20-byte middle reaches exactly 50 through the closer.
        let attainable = scans_for(20);
        let asm = RarAssembly::new(&job, &attainable, false, false);
        assert!(asm.has_closing_part(&m, (1, 0), (1, 0), &mid_1));
    }

    #[test]
    fn has_closing_part_unsorted_requires_consecutive_volumes_on_each_path() {
        // Unsorted by one unnumbered scan. Opener in volume 0, middle in volume 1, then
        // a middle and a closer whose lengths add up (10 + 10 + 10 + 20 == 50). Assembly
        // only joins consecutive numbers, so volumes 3 and 4 cannot follow volume 1.
        let m = open_member("notes.bin", Format::Rar4, Some(50), 10, Some(0), false);
        let mid_1 = entry("notes.bin", Some(50), 10, true, true);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let scans_for = |mid_vol: u32, end_vol: u32| {
            vec![
                scanned(
                    Format::Rar4,
                    Some(0),
                    vec![entry("notes.bin", Some(50), 10, false, true)],
                ),
                scanned(Format::Rar4, Some(1), vec![mid_1.clone()]),
                scanned(Format::Rar4, None, vec![]),
                scanned(
                    Format::Rar4,
                    Some(mid_vol),
                    vec![entry("notes.bin", Some(50), 10, true, true)],
                ),
                scanned(
                    Format::Rar4,
                    Some(end_vol),
                    vec![entry("notes.bin", Some(50), 20, true, false)],
                ),
            ]
        };

        // A middle that skips volume 2.
        let middle_gap = scans_for(3, 4);
        let asm = RarAssembly::new(&job, &middle_gap, false, false);
        assert!(!asm.has_closing_part(&m, (1, 0), (1, 0), &mid_1));

        // A closer that skips volume 3 after the volume 2 middle.
        let closer_gap = scans_for(2, 4);
        let asm = RarAssembly::new(&job, &closer_gap, false, false);
        assert!(!asm.has_closing_part(&m, (1, 0), (1, 0), &mid_1));

        // Control: consecutive volumes 2 and 3 close it.
        let consecutive = scans_for(2, 3);
        let asm = RarAssembly::new(&job, &consecutive, false, false);
        assert!(asm.has_closing_part(&m, (1, 0), (1, 0), &mid_1));
    }

    #[test]
    fn has_closing_part_needs_a_closer_past_the_length_cap() {
        // 13 later middles of 1, 2, 4, ... 4096 bytes reach 8192 distinct lengths, past
        // `MAX_REACHABLE_LENGTHS`, all under the 10000-byte total. Without a closer the
        // member cannot complete; with one, the untracked lengths accept it.
        let m = open_member("notes.txt", Format::Rar4, Some(10_000), 1, None, false);
        let mid_1 = entry("notes.txt", Some(10_000), 1, true, true);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let lens: Vec<u64> = (0..13).map(|k| 1 << k).collect();
        assert!(1 << lens.len() > MAX_REACHABLE_LENGTHS);

        // Unsorted and unnumbered: one middle per scan.
        let unsorted = |closer: bool| {
            let mut scans = vec![
                scanned(
                    Format::Rar4,
                    None,
                    vec![entry("notes.txt", Some(10_000), 1, false, true)],
                ),
                scanned(Format::Rar4, None, vec![mid_1.clone()]),
            ];
            for &len in &lens {
                scans.push(scanned(
                    Format::Rar4,
                    None,
                    vec![entry("notes.txt", Some(10_000), len, true, true)],
                ));
            }
            if closer {
                scans.push(scanned(
                    Format::Rar4,
                    None,
                    vec![entry("notes.txt", Some(10_000), 1, true, false)],
                ));
            }
            scans
        };
        let scans = unsorted(false);
        let asm = RarAssembly::new(&job, &scans, false, false);
        assert!(!asm.has_closing_part(&m, (1, 0), (1, 0), &mid_1));
        let scans = unsorted(true);
        let asm = RarAssembly::new(&job, &scans, false, false);
        assert!(asm.has_closing_part(&m, (1, 0), (1, 0), &mid_1));

        // Sorted: volume 2 + k offers a 1-byte or a (1 + 2^k)-byte middle.
        let m = open_member("notes.txt", Format::Rar4, Some(100_000), 1, Some(0), false);
        let mid_1 = entry("notes.txt", Some(100_000), 1, true, true);
        let sorted = |closer: bool| {
            let mut scans = vec![
                scanned(
                    Format::Rar4,
                    Some(0),
                    vec![entry("notes.txt", Some(100_000), 1, false, true)],
                ),
                scanned(Format::Rar4, Some(1), vec![mid_1.clone()]),
            ];
            let mut vol = 2;
            for &len in &lens {
                for len in [1, 1 + len] {
                    scans.push(scanned(
                        Format::Rar4,
                        Some(vol),
                        vec![entry("notes.txt", Some(100_000), len, true, true)],
                    ));
                }
                vol += 1;
            }
            if closer {
                scans.push(scanned(
                    Format::Rar4,
                    Some(vol),
                    vec![entry("notes.txt", Some(100_000), 1, true, false)],
                ));
            }
            scans
        };
        let scans = sorted(false);
        let asm = RarAssembly::new(&job, &scans, false, true);
        assert!(!asm.has_closing_part(&m, (1, 0), (1, 0), &mid_1));
        let scans = sorted(true);
        let asm = RarAssembly::new(&job, &scans, false, true);
        assert!(asm.has_closing_part(&m, (1, 0), (1, 0), &mid_1));
    }

    #[test]
    fn has_closing_part_skips_a_renamed_closer_another_member_opens() {
        // Named set [0, 1, 1, 2]: `notes.txt` opens in volume 0 and continues in volume 1,
        // which then opens `other.txt`. Volume 2 closes `other.txt`, so it cannot close
        // `notes.txt` even though the lengths add up (10 + 10 + 10 == 30).
        let m = open_member("notes.txt", Format::Rar4, Some(30), 10, Some(0), false);
        let mid = entry("notes.txt", Some(30), 10, true, true);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let scans_for = |opened: &str| {
            vec![
                scanned(
                    Format::Rar4,
                    Some(0),
                    vec![entry("notes.txt", Some(30), 10, false, true)],
                ),
                scanned(
                    Format::Rar4,
                    Some(1),
                    vec![mid.clone(), entry(opened, Some(30), 20, false, true)],
                ),
                scanned(Format::Rar4, Some(1), vec![mid.clone()]),
                scanned(
                    Format::Rar4,
                    Some(2),
                    vec![entry("other.txt", Some(30), 10, true, false)],
                ),
            ]
        };

        let owned = scans_for("other.txt");
        for sorted in [true, false] {
            let asm = RarAssembly::new(&job, &owned, true, sorted);
            assert!(
                !asm.has_closing_part(&m, (1, 0), (1, 0), &mid),
                "sorted: {sorted}"
            );
        }

        // Control: with no `other.txt` opener, the renamed closer still closes `notes.txt`.
        let unowned = scans_for("extra.txt");
        for sorted in [true, false] {
            let asm = RarAssembly::new(&job, &unowned, true, sorted);
            assert!(
                asm.has_closing_part(&m, (1, 0), (1, 0), &mid),
                "sorted: {sorted}"
            );
        }
    }

    #[test]
    fn has_closing_part_keeps_a_renamed_closer_only_a_later_volume_opens() {
        // Sorted named set [0, 1, 1, 2, 3]: volume 3 opens `other.txt`, but it cannot own
        // the renamed closer in volume 2, so that closer still closes `notes.txt`.
        let m = open_member("notes.txt", Format::Rar4, Some(30), 10, Some(0), false);
        let mid = entry("notes.txt", Some(30), 10, true, true);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let scans = vec![
            scanned(
                Format::Rar4,
                Some(0),
                vec![entry("notes.txt", Some(30), 10, false, true)],
            ),
            scanned(Format::Rar4, Some(1), vec![mid.clone()]),
            scanned(Format::Rar4, Some(1), vec![mid.clone()]),
            scanned(
                Format::Rar4,
                Some(2),
                vec![entry("other.txt", Some(30), 10, true, false)],
            ),
            scanned(
                Format::Rar4,
                Some(3),
                vec![entry("other.txt", Some(30), 10, false, true)],
            ),
        ];
        let asm = RarAssembly::new(&job, &scans, true, true);
        assert!(asm.has_closing_part(&m, (1, 0), (1, 0), &mid));
    }

    #[test]
    fn has_closing_part_checks_the_length_an_owner_reaches_through_unnumbered_parts() {
        // Named, unsorted. `notes.txt` can close with the renamed 5-byte closer in volume 2
        // (10 + 35 + 5 == 50). `other.txt` opens with 10 bytes in volume 0 and has one
        // unnumbered middle, so it owns that closer only when the middle holds 35 bytes.
        let m = open_member("notes.txt", Format::Rar4, Some(50), 10, Some(0), false);
        let mid = entry("notes.txt", Some(50), 35, true, true);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        for (middle, owned) in [(30, false), (35, true)] {
            let numbered = |number, entry| scanned(Format::Rar4, Some(number), vec![entry]);
            let scans = vec![
                numbered(0, entry("notes.txt", Some(50), 10, false, true)),
                numbered(1, mid.clone()),
                numbered(0, entry("other.txt", Some(50), 10, false, true)),
                scanned(
                    Format::Rar4,
                    None,
                    vec![entry("other.txt", Some(50), middle, true, true)],
                ),
                numbered(2, entry("other.txt", Some(50), 5, true, false)),
            ];
            let asm = RarAssembly::new(&job, &scans, true, false);
            assert_eq!(
                asm.has_owner_for((4, 0), (1, 0), (1, 0)),
                owned,
                "middle: {middle}"
            );
            assert_eq!(
                asm.has_closing_part(&m, (1, 0), (1, 0), &mid),
                !owned,
                "middle: {middle}"
            );
        }
    }

    #[test]
    fn has_closing_part_unsorted_counts_an_earlier_headless_closer() {
        // Four unnumbered scans: a 10-byte `notes.txt` opener, a 10-byte closer assembly
        // left headless, then two 10-byte middles. Listing order is not volume order, so
        // opener + middle + the earlier closer reaches the declared 30 bytes.
        let m = open_member("notes.txt", Format::Rar4, Some(30), 10, None, false);
        let mid = entry("notes.txt", Some(30), 10, true, true);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let scans = vec![
            scanned(
                Format::Rar4,
                None,
                vec![entry("notes.txt", Some(30), 10, false, true)],
            ),
            scanned(
                Format::Rar4,
                None,
                vec![entry("notes.txt", Some(30), 10, true, false)],
            ),
            scanned(Format::Rar4, None, vec![mid.clone()]),
            scanned(Format::Rar4, None, vec![mid.clone()]),
        ];
        let mut asm = RarAssembly::new(&job, &scans, false, false);
        asm.headless_entries.push((1, 0));
        assert!(asm.has_closing_part(&m, (2, 0), (2, 0), &mid));
        assert!(asm.has_closing_part(&m, (3, 0), (3, 0), &mid));

        // Control: a closer no longer headless (already claimed) does not count.
        asm.headless_entries.clear();
        assert!(!asm.has_closing_part(&m, (2, 0), (2, 0), &mid));
    }

    #[test]
    fn has_closing_part_unsorted_counts_a_bridge_listed_before_the_candidate() {
        // Volumes [0, 1, 2, None, 3] of a 600-byte `notes.txt`. Assembly is at the 250-byte
        // volume 1 middle, and the unnumbered 100-byte middle competes with it. Only the
        // competitor completes: 100 + 100 + 300 (volume 2, listed before it) + 100.
        let m = open_member("notes.txt", Format::Rar4, Some(600), 100, Some(0), false);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let scans_for = |bridge_vol: u32| {
            [
                (Some(0), 100, false, true),
                (Some(1), 250, true, true),
                (Some(bridge_vol), 300, true, true),
                (None, 100, true, true),
                (Some(3), 100, true, false),
            ]
            .map(|(number, len, before, after)| {
                scanned(
                    Format::Rar4,
                    number,
                    vec![entry("notes.txt", Some(600), len, before, after)],
                )
            })
        };
        let scans = scans_for(2);
        let mut asm = RarAssembly::new(&job, &scans, false, false);
        asm.members.push(open_member(
            "notes.txt",
            Format::Rar4,
            Some(600),
            100,
            Some(0),
            false,
        ));
        assert_eq!(asm.competing_continuations(0, (1, 0)), [(3, 0)]);
        assert!(!asm.has_closing_part(&m, (1, 0), (1, 0), &scans[1].entries[0]));
        assert!(asm.has_closing_part(&m, (1, 0), (3, 0), &scans[3].entries[0]));

        // Control: a bridge that is not the next volume does not count.
        let gap = scans_for(4);
        let asm = RarAssembly::new(&job, &gap, false, false);
        assert!(!asm.has_closing_part(&m, (1, 0), (3, 0), &gap[3].entries[0]));
    }

    #[test]
    fn has_closing_part_unsorted_does_not_depend_on_listing_order() {
        // `notes.txt` of 600 bytes: opener 100 (volume 0), then a 250-byte volume 1 middle
        // or a 100-byte unnumbered one, 300 (volume 2) and the 100-byte volume 3 closer.
        // Only the unnumbered middle completes it, wherever the parts are listed.
        let m = open_member("notes.txt", Format::Rar4, Some(600), 100, Some(0), false);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let part = |number: Option<u32>, len: u64, after: bool| {
            scanned(
                Format::Rar4,
                number,
                vec![entry("notes.txt", Some(600), len, number != Some(0), after)],
            )
        };
        // The scans listed after the opener, and whether the unnumbered middle completes.
        let bridge = |number| (number, 300, true);
        let (first, loose) = ((Some(1), 250, true), (None, 100, true));
        let closer = |number| (number, 100, false);
        for (listed, completes) in [
            ([first, loose, bridge(Some(2)), closer(Some(3))], true),
            ([closer(Some(3)), bridge(Some(2)), first, loose], true),
            ([bridge(Some(2)), closer(Some(3)), first, loose], true),
            ([closer(Some(3)), first, bridge(Some(2)), loose], true),
            // Unnumbered parts take the positions no numbered volume fills.
            ([closer(Some(3)), bridge(None), first, loose], true),
            ([closer(None), bridge(Some(2)), first, loose], true),
            // Gaps they cannot fill, or must overfill, end the path.
            ([closer(Some(4)), bridge(Some(2)), first, loose], false),
            ([closer(Some(2)), bridge(None), first, loose], false),
            ([closer(None), bridge(Some(3)), first, loose], false),
        ] {
            let mut scans = vec![part(Some(0), 100, true)];
            scans.extend(listed.map(|(number, len, after)| part(number, len, after)));
            let at = 1 + listed.iter().position(|&p| p == first).unwrap();
            let cand = 1 + listed.iter().position(|&p| p == loose).unwrap();
            let mut asm = RarAssembly::new(&job, &scans, false, false);
            asm.headless_entries = (1..at).map(|s_idx| (s_idx, 0)).collect();
            assert_eq!(
                asm.has_closing_part(&m, (at, 0), (cand, 0), &scans[cand].entries[0]),
                completes,
                "{listed:?}"
            );
            assert!(
                !asm.has_closing_part(&m, (at, 0), (at, 0), &scans[at].entries[0]),
                "{listed:?}"
            );
        }
    }

    #[test]
    fn has_closing_part_unsorted_uses_each_unnumbered_volume_once() {
        // Opener 10 + candidate 10 of 50 bytes, with no volume known. One 10-byte middle
        // and a 10-byte closer reach 40, and reach 50 only by counting the middle twice.
        let m = open_member("notes.txt", Format::Rar4, Some(50), 10, None, false);
        let mid = entry("notes.txt", Some(50), 10, true, true);
        let closer = entry("notes.txt", Some(50), 10, true, false);
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        for closer_number in [None, Some(4)] {
            for (middles, completes) in [(1, false), (2, true)] {
                let mut scans = vec![
                    scanned(
                        Format::Rar4,
                        None,
                        vec![entry("notes.txt", Some(50), 10, false, true)],
                    ),
                    scanned(Format::Rar4, closer_number, vec![closer.clone()]),
                    scanned(Format::Rar4, None, vec![mid.clone()]),
                ];
                scans.extend((0..middles).map(|_| scanned(Format::Rar4, None, vec![mid.clone()])));
                let mut asm = RarAssembly::new(&job, &scans, false, false);
                asm.headless_entries.push((1, 0));
                assert_eq!(
                    asm.has_closing_part(&m, (2, 0), (2, 0), &mid),
                    completes,
                    "closer {closer_number:?}, {middles} middles"
                );
            }
        }
    }

    #[test]
    fn ambiguous_renamed_target_counts_only_openers_that_can_still_own_the_continuation() {
        // Named, unsorted. The `clip.mkv` closer in volume 2 fits two open members. Another
        // `clip.mkv` opener owns it only when assembly has yet to reach that opener, its
        // volume can come before volume 2, its headers agree with the closer and a middle
        // part (`bridge` bytes in volume 1) leads over any volume in between.
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let closer = entry("clip.mkv", Some(40), 20, true, false);
        let opener = entry("clip.mkv", Some(40), 20, false, true);
        let sized = |size, len| entry("clip.mkv", size, len, false, true);
        let encrypted = rar::Entry {
            encrypted: true,
            ..opener.clone()
        };
        let rar4 = Format::Rar4;
        for (format, number, opener, bridge, listed_first, ambiguous) in [
            (rar4, Some(0), opener.clone(), None, true, true),
            (rar4, None, opener.clone(), None, true, true),
            (rar4, Some(1), opener.clone(), None, false, false),
            (rar4, None, opener.clone(), None, false, false),
            (rar4, Some(2), opener.clone(), None, false, true),
            (rar4, Some(3), opener.clone(), None, false, true),
            // Headers that disagree with the closer.
            (rar4, Some(1), sized(Some(999), 20), None, false, true),
            (rar4, None, sized(Some(999), 20), None, false, true),
            (rar4, Some(1), encrypted, None, false, true),
            (Format::Rar5, Some(1), opener, None, false, true),
            (rar4, Some(1), sized(None, 20), None, false, false),
            // A short opener needs a middle part in between to reach the declared size.
            (rar4, Some(1), sized(Some(40), 10), None, false, true),
            (rar4, Some(0), sized(Some(40), 10), None, false, true),
            (rar4, Some(0), sized(Some(40), 10), Some(5), false, true),
            (rar4, Some(0), sized(Some(40), 10), Some(10), false, false),
            (rar4, None, sized(Some(40), 10), None, false, false),
            (rar4, Some(0), sized(Some(40), 30), None, false, true),
        ] {
            let case = format!(
                "{format:?} opener {number:?}, bridge: {bridge:?}, listed first: {listed_first}: {opener:?}"
            );
            let mut scans = vec![scanned(rar4, Some(2), vec![closer.clone()])];
            let at = usize::from(listed_first);
            scans.insert(1 - at, scanned(format, number, vec![opener]));
            scans.extend(bridge.map(|len| {
                let middle = entry("clip.mkv", Some(40), len, true, true);
                scanned(rar4, Some(1), vec![middle])
            }));
            let mut asm = RarAssembly::new(&job, &scans, true, false);
            for name in ["first.mkv", "second.mkv"] {
                let mut member = open_member(name, Format::Rar4, Some(40), 20, Some(1), false);
                member.last_scan = usize::MAX;
                asm.members.push(member);
            }
            asm.open_members = vec![0, 1];
            assert_eq!(
                asm.ambiguous_renamed_target((at, 0), &closer).is_some(),
                ambiguous,
                "{case}"
            );
        }
    }

    #[test]
    fn a_renamed_continuation_that_fits_several_members_competes_unless_its_own_opener_comes() {
        // Named, unsorted. Two members are open and volume 1 closes `first.mkv`. The other
        // volume 1 closer, `clip.mkv`, fits both, so it competes for `first.mkv` unless the
        // opener listed in between carries its name.
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let closer = |name| entry(name, Some(40), 20, true, false);
        for (opened, competitors) in [("other.mkv", vec![(3, 0)]), ("clip.mkv", vec![])] {
            let numbered = |number, entry| scanned(Format::Rar4, Some(number), vec![entry]);
            let scans = vec![
                scanned(Format::Rar4, Some(0), vec![]),
                numbered(1, closer("first.mkv")),
                numbered(0, entry(opened, Some(40), 20, false, true)),
                numbered(1, closer("clip.mkv")),
            ];
            let mut asm = RarAssembly::new(&job, &scans, true, false);
            for name in ["first.mkv", "second.mkv"] {
                let member = open_member(name, Format::Rar4, Some(40), 20, Some(0), false);
                asm.members.push(member);
            }
            asm.open_members = vec![0, 1];
            assert_eq!(
                asm.competing_continuations(0, (1, 0)),
                competitors,
                "opened: {opened}"
            );
        }
    }

    #[test]
    fn renamed_continuation_joins_the_only_open_member_it_fits() {
        // Named, unsorted [0, 1, None]: `notes.txt` (200 of 999 bytes) stays open after a
        // conflicting closer, and volume 1 opens `clip.mkv` (20,000 of 40,000 bytes). The
        // renamed 20,000-byte closer fits only `clip.mkv`, so it joins it.
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let closer = entry("renamed.mkv", Some(40_000), 20_000, true, false);
        let scans = vec![
            scanned(Format::Rar4, Some(0), vec![]),
            scanned(Format::Rar4, Some(1), vec![]),
            scanned(Format::Rar4, None, vec![closer.clone()]),
            scanned(Format::Rar4, None, vec![closer.clone()]),
        ];
        let mut asm = RarAssembly::new(&job, &scans, true, false);
        asm.members.push(open_member(
            "notes.txt",
            Format::Rar4,
            Some(999),
            200,
            Some(0),
            false,
        ));
        let mut clip = open_member(
            "clip.mkv",
            Format::Rar4,
            Some(40_000),
            20_000,
            Some(1),
            false,
        );
        clip.last_scan = 1;
        asm.members.push(clip);
        asm.open_members = vec![0, 1];

        assert_eq!(asm.matching_members((2, 0)), [1]);
        // The same eligibility makes the duplicate renamed closer a competitor.
        assert_eq!(asm.competing_continuations(1, (2, 0)), [(3, 0)]);
        assert_eq!(asm.competing_continuations(0, (2, 0)), []);

        // Control: when both open members fit, the renamed closer joins neither.
        asm.members[0].size = None;
        asm.members[0].stored = false;
        assert_eq!(asm.matching_members((2, 0)), Vec::<usize>::new());
        assert!(asm.ambiguous_renamed_target((2, 0), &closer).is_some());
    }

    #[test]
    fn an_open_member_reserves_a_renamed_part_only_when_it_can_take_it() {
        // Named, unsorted. The `clip.mkv` closer in volume 2 is listed before the volume 1
        // middle part and fits `first.mkv`, which has reached volume 1.
        let client = Arc::new(infinidysk_nntp::Client::new(Vec::new()));
        let job = super::super::job(
            &client,
            &super::super::Rules::default(),
            None,
            Arc::new(super::super::Progress::default()),
            None,
            None,
            false,
        );
        let closer = entry("clip.mkv", Some(40), 20, true, false);
        let run = |open: &[(&str, u64, u64)], middle: &str| {
            let scans = vec![
                scanned(Format::Rar4, Some(2), vec![closer.clone()]),
                scanned(
                    Format::Rar4,
                    Some(1),
                    vec![entry(middle, Some(40), 10, true, true)],
                ),
            ];
            let mut asm = RarAssembly::new(&job, &scans, true, false);
            let mut first = open_member("first.mkv", Format::Rar4, Some(40), 20, Some(1), false);
            first.last_scan = usize::MAX;
            asm.members.push(first);
            for &(name, size, len) in open {
                let mut member = open_member(name, Format::Rar4, Some(size), len, Some(0), false);
                member.last_scan = usize::MAX;
                asm.members.push(member);
            }
            asm.open_members = (0..asm.members.len()).collect();
            asm.matching_members((0, 0))
        };
        // The middle part leads the open `clip.mkv` to its closer, so `first.mkv` must not
        // take it, although the closer does not fit `clip.mkv` yet.
        assert_eq!(
            run(&[("clip.mkv", 40, 10)], "clip.mkv"),
            Vec::<usize>::new()
        );
        // An open `clip.mkv` of another size cannot take the closer.
        assert_eq!(run(&[("clip.mkv", 999, 10)], "clip.mkv"), [0]);
        // The middle part is renamed. An open member of its name keeps it from `clip.mkv`
        // only when the headers agree.
        let clip = ("clip.mkv", 40, 10);
        assert_eq!(
            run(&[clip, ("notes.txt", 999, 10)], "notes.txt"),
            Vec::<usize>::new()
        );
        assert_eq!(run(&[clip, ("notes.txt", 40, 10)], "notes.txt"), [0]);
    }
}
