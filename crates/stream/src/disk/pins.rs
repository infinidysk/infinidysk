//! A reservation owns one reference per distinct article. Moving an ordinary
//! hit into it consumes cache budget even when it costs no extra disk space.
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use infinidysk_nntp::{Expect, MAX_DECODED_LEN};

use super::{Disk, Entry, HEADER, Index, RESERVE, free_space, key};

#[derive(Clone, Debug)]
pub struct PinArticle {
    pub id: Arc<str>,
    pub expect: Expect,
}

impl PinArticle {
    // The last article of an untrusted run may extend beyond the file.
    // Reserve at least the required span, or the entire known copy.
    fn bytes(&self, entry: Option<&Entry>) -> u64 {
        let payload = self.id.len() as u64 + u64::from(self.expect.min_len);
        // A smaller v2 file may cover the span. New pins confirm its
        // header before relying on the smaller size for admission.
        entry
            .filter(|e| e.bytes >= super::V2_HEADER as u64 + payload)
            .map_or(HEADER as u64 + payload, |e| e.bytes)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PinMode {
    New,
    Restore,
    /// A failed pin keeps only existing copies compatible with active pins.
    CachedOnly,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PinError {
    Disabled,
    Indexing,
    Conflict,
    Placement(Expect),
    Capacity {
        required: u64,
        available: u64,
        disk: bool,
    },
    Unavailable,
    Missing,
    Provider,
}

pub(super) struct Protected {
    pub entry: Option<Entry>,
    pub verified: Option<super::Posted>,
    /// Restoring offline data need not repeat a search for every v3 fallback.
    restored: bool,
    first: Expect,
    shared: Vec<Expect>,
    pub(super) bytes: u64,
}

// Exact lengths and minimum lengths can describe the same posted article.
fn overlap(mut a: Expect, b: Expect) -> Result<Expect, PinError> {
    if a.number.is_some() && b.number.is_some() && a.number != b.number {
        return Err(PinError::Conflict);
    }
    a.number = a.number.or(b.number);
    a.min_len = a.min_len.max(b.min_len);
    a.max_len = a.max_len.min(b.max_len);
    if a.offset != b.offset || a.min_len > a.max_len {
        return Err(PinError::Conflict);
    }
    Ok(a)
}

impl Protected {
    pub(super) fn required(&self) -> Expect {
        self.shared.iter().fold(self.first, |mut e, other| {
            e.number = e.number.or(other.number);
            e.min_len = e.min_len.max(other.min_len);
            e.max_len = e.max_len.min(other.max_len);
            e
        })
    }
}

/// Dropping the last reservation returns entries, with their original age,
/// to the ordinary eviction list.
pub struct PinLease {
    disk: Arc<Disk>,
    keys: Vec<(u128, Expect)>,
}

impl PinLease {
    /// What a fetch must satisfy for all current owners of this article.
    #[must_use]
    pub fn required(&self, id: &str) -> Option<Expect> {
        self.disk.lock().pins.get(&key(id)).map(Protected::required)
    }

    #[must_use]
    pub fn stale(&self, article: &PinArticle, error: &PinError) -> bool {
        // The owners can change twice between fetch, write and completion.
        // A failure only applies if all three used the same requirement.
        self.required(&article.id) != Some(article.expect)
            || matches!(error, PinError::Placement(required) if *required != article.expect)
    }

    #[must_use]
    pub fn intact(&self) -> bool {
        let index = self.disk.lock();
        self.keys
            .iter()
            .all(|(k, _)| index.pins.get(k).is_some_and(|p| p.verified.is_some()))
    }

    /// A permanent failure must not hold space for data that never arrived.
    pub fn release_missing(&mut self) {
        let mut index = self.disk.lock();
        self.keys.retain(|&(k, expect)| {
            if index.pins[&k].entry.is_some() {
                return true;
            }
            index.release(k, expect);
            false
        });
    }
}

impl Drop for PinLease {
    fn drop(&mut self) {
        let mut index = self.disk.lock();
        for &(k, expect) in &self.keys {
            index.release(k, expect);
        }
    }
}

impl Index {
    fn release(&mut self, k: u128, expect: Expect) {
        let Some(p) = self.pins.get_mut(&k) else {
            return;
        };
        if p.shared.is_empty() {
            self.committed -= p.bytes;
            if let Some(entry) = p.entry {
                self.protected -= entry.bytes;
                self.entries.insert(k, entry);
            }
            self.pins.remove(&k);
            return;
        }
        let old = p.required().min_len;
        if let Some(i) = p.shared.iter().position(|e| *e == expect) {
            p.shared.swap_remove(i);
        } else {
            p.first = p.shared.swap_remove(0);
        }
        // Only an unfilled reservation can shrink below the old minimum.
        let minimum = p.bytes - u64::from(old - p.required().min_len);
        let bytes = minimum.max(p.entry.map_or(0, |entry| entry.bytes));
        self.committed -= p.bytes - bytes;
        p.bytes = bytes;
    }

    pub(super) fn check_room(
        &self,
        limit: u64,
        free: u64,
        additional: u64,
        missing: u64,
    ) -> Result<(), PinError> {
        let available = limit.saturating_sub(self.committed);
        if additional > available {
            return Err(PinError::Capacity {
                required: additional,
                available,
                disk: false,
            });
        }
        // Ordinary hits promoted by this request cannot also be reclaimed.
        let promoted = additional.saturating_sub(missing);
        let reclaimable = self
            .total
            .saturating_sub(self.protected)
            .saturating_sub(promoted);
        let available = free
            .saturating_add(reclaimable)
            .saturating_sub(RESERVE)
            .saturating_sub(self.committed.saturating_sub(self.protected));
        if missing > available {
            return Err(PinError::Capacity {
                required: missing,
                available,
                disk: true,
            });
        }
        Ok(())
    }
}

impl Disk {
    // Only retain matching copies for failed pins. A header is enough to
    // exclude a wrong placement, never to declare an article verified.
    fn matches_cached(&self, k: u128, article: &PinArticle) -> bool {
        use std::io::Read;
        let index = self.lock();
        let Some(entry) = index.entry(k) else {
            return false;
        };
        let bytes = entry.bytes;
        let required = index.pins.get(&k).map(Protected::required);
        drop(index);
        let mut header = [0; HEADER];
        let Ok(mut file) = std::fs::File::open(self.path(k)) else {
            return false;
        };
        if file.read_exact(&mut header[..super::V2_HEADER]).is_err() || header[..4] != *super::MAGIC
        {
            return false;
        }
        let len = match u16::from_le_bytes([header[4], header[5]]) {
            2 => super::V2_HEADER,
            super::VERSION if file.read_exact(&mut header[super::V2_HEADER..]).is_ok() => HEADER,
            _ => return false,
        };
        let Some(payload) = bytes.checked_sub((len + article.id.len()) as u64) else {
            return false;
        };
        let posted = super::posted_from_header(&header[..len]);
        let fits = |e: Expect| e.admits(posted.offset, payload);
        fits(article.expect)
            && required.is_none_or(|e| overlap(e, article.expect).is_ok() && fits(e))
    }

    pub(crate) async fn reserve(
        self: &Arc<Self>,
        articles: &[PinArticle],
        mode: PinMode,
    ) -> Result<PinLease, PinError> {
        if mode == PinMode::New
            && (self.indexing.load(Ordering::Acquire) || self.restoring.load(Ordering::Acquire))
        {
            return Err(PinError::Indexing);
        }
        let mut distinct = HashMap::with_capacity(articles.len());
        for article in articles {
            if article.id.is_empty()
                || article.id.len() > u16::MAX as usize
                || article.expect.min_len as usize > MAX_DECODED_LEN
            {
                return Err(PinError::Conflict);
            }
            let (a, _) = distinct
                .entry(key(&article.id))
                .or_insert_with(|| (article.clone(), 0));
            if a.id != article.id {
                return Err(PinError::Conflict);
            }
            a.expect = overlap(a.expect, article.expect)?;
        }
        // A writer may already have checked this key and be renaming a
        // larger ordinary copy. Charge its final size before promoting it.
        let _changes = self.changes.lock().await;
        let mut check_headers = mode == PinMode::CachedOnly;
        {
            let index = self.lock();
            for (&k, (a, bytes)) in &mut distinct {
                *bytes = a.bytes(index.entry(k));
                // Restore protects existing pins without a capacity check.
                check_headers |= mode == PinMode::New && *bytes < a.bytes(None);
            }
            drop(index);
        }
        if check_headers {
            let disk = Arc::clone(self);
            distinct = tokio::task::spawn_blocking(move || {
                distinct.retain(|&k, (a, bytes)| {
                    if mode == PinMode::CachedOnly {
                        return disk.matches_cached(k, a);
                    }
                    if *bytes < a.bytes(None) && !disk.matches_cached(k, a) {
                        *bytes = a.bytes(None);
                    }
                    true
                });
                distinct
            })
            .await
            .map_err(|_| PinError::Unavailable)?;
        }
        let free = free_space(&self.dir);
        let mut index = self.lock();
        let mut additional = 0_u64;
        let mut missing = 0_u64;
        for (&k, (a, bytes)) in &mut distinct {
            // The startup scan can discover a larger entry during restore.
            if let Some(entry) = index.entry(k) {
                *bytes = (*bytes).max(entry.bytes);
            }
            if let Some(p) = index.pins.get(&k) {
                let required = overlap(p.required(), a.expect)?;
                if let Some(posted) = p.verified
                    && let Some(entry) = p.entry
                    && entry
                        .bytes
                        .checked_sub((posted.header_len() + a.id.len()) as u64)
                        .is_none_or(|len| !required.admits(posted.offset, len))
                {
                    return Err(PinError::Conflict);
                }
                let extra = bytes.saturating_sub(p.bytes);
                additional = additional.checked_add(extra).ok_or(PinError::Conflict)?;
                missing += extra;
                continue;
            }
            additional = additional.checked_add(*bytes).ok_or(PinError::Conflict)?;
            if index.entries.get(&k).is_none_or(|e| e.bytes != *bytes) {
                missing = missing.saturating_add(*bytes);
            }
        }
        if mode != PinMode::Restore {
            index.check_room(
                self.max_bytes.load(Ordering::Relaxed),
                free.ok_or(PinError::Unavailable)?,
                additional,
                missing,
            )?;
        }
        index.committed = index
            .committed
            .checked_add(additional)
            .ok_or(PinError::Conflict)?;
        let mut keys = Vec::with_capacity(distinct.len());
        for (k, (a, bytes)) in distinct {
            keys.push((k, a.expect));
            if let Some(p) = index.pins.get_mut(&k) {
                p.shared.push(a.expect);
                p.restored &= mode != PinMode::New;
                p.bytes = p.bytes.max(bytes);
            } else {
                let entry = index.entries.remove(&k);
                index.protected += entry.map_or(0, |e| e.bytes);
                index.pins.insert(
                    k,
                    Protected {
                        entry,
                        first: a.expect,
                        restored: mode == PinMode::Restore,
                        shared: Vec::new(),
                        bytes,
                        verified: None,
                    },
                );
            }
        }
        drop(index);
        Ok(PinLease {
            disk: Arc::clone(self),
            keys,
        })
    }
}

impl Disk {
    /// Check the entire existing copy without touching its age or playback counters.
    pub(crate) async fn verify(self: &Arc<Self>, article: &PinArticle) -> Result<bool, PinError> {
        let k = key(&article.id);
        let changes = Arc::clone(&self.changes).lock_owned().await;
        {
            let index = self.lock();
            let pin = index.pins.get(&k).ok_or(PinError::Conflict)?;
            if pin.verified.is_some() {
                return Ok(true);
            }
            if pin.entry.is_none() {
                return Ok(false);
            }
            drop(index);
        }
        let path = self.path(k);
        let size = (HEADER + article.id.len() + MAX_DECODED_LEN) as u64;
        let read = tokio::task::spawn_blocking(move || {
            use std::io::Read;
            let mut data = Vec::new();
            std::fs::File::open(path)?
                .take(size + 1)
                .read_to_end(&mut data)?;
            Ok::<_, std::io::Error>(data)
        })
        .await
        .map_err(|_| PinError::Unavailable)?;
        let copy = match read {
            Ok(file) => super::decode(file, &article.id).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            // Keep the unreadable copy until the writer can atomically
            // replace it with a body that fits every current owner.
            Err(_) => return Ok(false),
        };
        // Another owner may have joined or left during the read.
        let valid = {
            let mut index = self.lock();
            let pin = index.pins.get_mut(&k).ok_or(PinError::Conflict)?;
            let required = pin.required();
            pin.verified = copy.and_then(|(data, posted)| {
                required
                    .admits(posted.offset, data.len() as u64)
                    .then_some(posted)
            });
            let valid = pin.verified.is_some();
            drop(index);
            valid
        };
        if !valid {
            self.discard(k, changes).await;
            return Ok(false);
        }
        drop(changes);
        Ok(true)
    }

    /// A checked copy can still be the only offline fallback for a numbered pin.
    pub(crate) fn verified_pin(&self, article: &PinArticle) -> bool {
        self.lock()
            .pins
            .get(&key(&article.id))
            .is_some_and(|pin| pin.verified.is_some())
    }

    pub(crate) fn pin_ready(&self, article: &PinArticle) -> bool {
        self.lock().pins.get(&key(&article.id)).is_some_and(|pin| {
            pin.verified.is_some_and(|posted| {
                posted.preferred(Some(pin.required())) || (pin.restored && posted.part.is_some())
            })
        })
    }

    pub(crate) async fn write_pin(
        &self,
        article: &PinArticle,
        posted: super::Posted,
        data: bytes::Bytes,
    ) -> Result<(), PinError> {
        let (done, result) = tokio::sync::oneshot::channel();
        let queued = super::force_reserve_bytes(&self.queued_bytes, data.len());
        self.writes
            .send(super::Command::Store(super::Write {
                message_id: Arc::clone(&article.id),
                posted,
                data,
                expect: Some(article.expect),
                backup: false,
                done: Some(done),
                _queued: queued,
            }))
            .await
            .map_err(|_| PinError::Unavailable)?;
        result.await.map_err(|_| PinError::Unavailable)?
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Posted, capped};
    use super::*;
    use bytes::Bytes;
    use std::time::Duration;

    fn article(id: &str) -> PinArticle {
        PinArticle {
            id: id.into(),
            expect: Expect::exact(0, 4),
        }
    }

    #[test]
    fn promoted_hits_cannot_also_pay_for_missing_articles() {
        let index = Index {
            total: 10,
            ..Index::default()
        };
        assert_eq!(capped(20, 10, Some(RESERVE - 4)), 6);
        assert_eq!(index.check_room(20, RESERVE, 10, 0), Ok(()));
        assert_eq!(index.check_room(20, RESERVE, 10, 10), Ok(()));
        assert_eq!(
            index.check_room(20, RESERVE, 20, 10),
            Err(PinError::Capacity {
                required: 10,
                available: 0,
                disk: true
            })
        );
        assert_eq!(index.check_room(20, RESERVE + 10, 20, 10), Ok(()));
        assert_eq!(
            index.check_room(19, RESERVE + 10, 20, 10),
            Err(PinError::Capacity {
                required: 20,
                available: 19,
                disk: false
            })
        );
    }

    #[tokio::test]
    async fn verification_preserves_age_and_releases_damaged_or_missing_copies() {
        let dir = std::env::temp_dir().join(format!("pin-{}", infinidysk_core::ItemId::new()));
        let disk = Disk::open(dir.clone(), 1 << 20, 3600).await.unwrap();
        let a = article("a");
        let b = article("b");
        let posted = Posted {
            part: Some(0),
            offset: 0,
            announced: 4,
        };
        disk.offer(&a.id, posted, Bytes::from_static(b"abcd"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while disk.stats().indexing || disk.stats().items != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let k = key(&a.id);
        disk.lock().entries.get_mut(&k).unwrap().used = 1;
        // The short v3 copy occupies the same space as a longer v2 copy.
        let mut longer = a.clone();
        longer.expect = Expect::exact(0, 5);
        disk.set_limits(a.bytes(None), 3600);
        assert!(matches!(
            disk.reserve(&[longer], PinMode::New).await,
            Err(PinError::Capacity { disk: false, .. })
        ));
        disk.set_limits(1 << 20, 3600);
        let mut lease = disk
            .reserve(&[a.clone(), b.clone()], PinMode::New)
            .await
            .unwrap();
        assert!(disk.verify(&a).await.unwrap());
        assert!(!disk.verify(&b).await.unwrap());
        lease.release_missing();
        assert_eq!(disk.stats().committed_bytes, a.bytes(None));
        drop(lease);
        assert_eq!(disk.lock().entries[&k].used, 1);

        // A failed pin must not claim an ordinary copy of the right size
        // at another offset and block its real owner.
        let mut misplaced = a.clone();
        misplaced.expect.offset = Some(1);
        let _failed = disk
            .reserve(&[misplaced], PinMode::CachedOnly)
            .await
            .unwrap();
        assert_eq!(disk.stats().committed_bytes, 0);

        // An unreadable copy stays in place until a checked replacement lands.
        // A symlink loop fails to read even when the test runs as root.
        let path = disk.path(k);
        let held = disk
            .reserve(std::slice::from_ref(&a), PinMode::New)
            .await
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&path, &path).unwrap();
        assert!(!disk.verify(&a).await.unwrap());
        assert!(path.is_symlink());
        disk.write_pin(&a, posted, Bytes::from_static(b"abcd"))
            .await
            .unwrap();
        assert!(held.intact());
        drop(held);

        // Leave the header and file length intact. Only the checksum can
        // distinguish this copy from a ready one after restart.
        let mut file = std::fs::read(&path).unwrap();
        *file.last_mut().unwrap() ^= 1;
        std::fs::write(&path, file).unwrap();
        let mut lease = disk
            .reserve(std::slice::from_ref(&a), PinMode::New)
            .await
            .unwrap();
        assert!(!disk.verify(&a).await.unwrap());
        assert!(!lease.intact());
        lease.release_missing();
        assert_eq!(disk.stats().committed_bytes, 0);
        assert_eq!(disk.stats().protected_bytes, 0);
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn a_pin_write_does_not_evict_for_space_it_already_reserved() {
        let dir = std::env::temp_dir().join(format!("pin-{}", infinidysk_core::ItemId::new()));
        let ordinary = article("o");
        let pinned = article("p");
        let limit = ordinary.bytes(None) + pinned.bytes(None);
        let disk = Disk::open(dir.clone(), limit, 3600).await.unwrap();
        let posted = Posted {
            part: Some(0),
            offset: 0,
            announced: 4,
        };
        disk.offer(&ordinary.id, posted, Bytes::from_static(b"abcd"));
        tokio::time::timeout(Duration::from_secs(5), async {
            while disk.stats().indexing || disk.stats().items != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let _lease = disk
            .reserve(std::slice::from_ref(&pinned), PinMode::New)
            .await
            .unwrap();
        disk.write_pin(&pinned, posted, Bytes::from_static(b"abcd"))
            .await
            .unwrap();
        assert!(
            disk.lock().entries.contains_key(&key(&ordinary.id)),
            "the pin's bytes were already charged when it was reserved"
        );
        assert_eq!(disk.stats().items, 2);
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn shared_pins_charge_once_and_outlive_eviction() {
        let dir = std::env::temp_dir().join(format!("pin-{}", infinidysk_core::ItemId::new()));
        let mut a = article("a");
        a.expect = Expect::at_least(0, 3).with_number(std::num::NonZeroU32::new(3));
        let b = article("b");
        let minimum = a.bytes(None);
        let disk = Disk::open(dir.clone(), minimum, 3600).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while disk.indexing.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // An ordinary writer already owns the key. Admission must see its
        // final length even if the minimum would fit exactly.
        let writer = disk.changes.lock().await;
        let (admission, ()) = tokio::join!(
            biased;
            disk.reserve(std::slice::from_ref(&a), PinMode::New),
            async {
                disk.lock().insert(key(&a.id), Entry { bytes: minimum + 1, used: 1 });
                drop(writer);
            }
        );
        assert!(
            matches!(admission, Err(PinError::Capacity { required, available, disk: false })
            if required == minimum + 1 && available == minimum)
        );
        disk.lock().remove(key(&a.id));
        let first = disk
            .reserve(std::slice::from_ref(&a), PinMode::New)
            .await
            .unwrap();
        assert!(matches!(
            disk.reserve(&[b], PinMode::New).await,
            Err(PinError::Capacity {
                available: 0,
                disk: false,
                ..
            })
        ));
        assert!(!first.intact());
        let mut conflict = a.clone();
        conflict.expect = a.expect.with_number(std::num::NonZeroU32::new(4));
        assert!(matches!(
            disk.reserve(std::slice::from_ref(&conflict), PinMode::New)
                .await,
            Err(PinError::Conflict)
        ));
        conflict.expect = Expect::exact(1, 4);
        assert!(matches!(
            disk.reserve(&[conflict], PinMode::New).await,
            Err(PinError::Conflict)
        ));
        let second = disk
            .reserve(&[a.clone(), a.clone()], PinMode::New)
            .await
            .unwrap();
        let posted = Posted {
            part: Some(0),
            offset: 0,
            announced: 4,
        };
        let body = Bytes::from_static(b"abcd");
        assert_eq!(
            disk.write_pin(&a, posted, body.clone()).await,
            Err(PinError::Capacity {
                required: 1,
                available: 0,
                disk: false
            })
        );
        assert_eq!(disk.stats().committed_bytes, minimum);
        assert_eq!(disk.stats().bytes, 0);
        disk.set_limits(minimum + 1, 3600);
        let exact = article("a");
        let whole = disk
            .reserve(std::slice::from_ref(&exact), PinMode::New)
            .await
            .unwrap();
        assert_eq!(disk.stats().committed_bytes, minimum + 1);
        assert_eq!(
            first.required(&a.id),
            Some(exact.expect.with_number(a.expect.number))
        );
        // The exact owner joined after the fetch started and left after
        // the writer rejected the shorter body, before completion ran.
        let rejected = disk
            .write_pin(&a, posted, body.slice(..3))
            .await
            .unwrap_err();
        drop(whole);
        assert!(first.stale(&a, &rejected));
        assert_eq!(disk.stats().committed_bytes, minimum);
        disk.write_pin(&a, posted, body).await.unwrap();
        let whole = disk
            .reserve(std::slice::from_ref(&exact), PinMode::New)
            .await
            .unwrap();
        assert!(whole.intact());
        drop(whole);
        let mut too_short = exact;
        too_short.expect = Expect::exact(0, 3);
        assert!(matches!(
            disk.reserve(&[too_short], PinMode::New).await,
            Err(PinError::Conflict)
        ));
        assert_eq!(disk.stats().committed_bytes, minimum + 1);
        assert!(first.intact());
        drop(first);
        disk.set_limits(0, 0);
        disk.evict().await;
        assert_eq!(disk.get("a", None).await.unwrap().0, b"abcd"[..]);
        drop(second);
        assert_eq!(disk.stats().committed_bytes, 0);
        disk.evict().await;
        assert_eq!(disk.stats().bytes, 0);
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }
}
