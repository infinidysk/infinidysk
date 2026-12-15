//! A reservation owns one reference per distinct article. Moving an ordinary
//! hit into it consumes cache budget even when it costs no extra disk space.
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use infinidysk_nntp::Expect;

use super::{Disk, Entry, HEADER, Index, RESERVE, free_space, key};

#[derive(Clone, Debug)]
pub struct PinArticle {
    pub id: Arc<str>,
    pub expect: Expect,
}

impl PinArticle {
    pub(super) fn bytes(&self) -> u64 {
        (HEADER + self.id.len()) as u64 + u64::from(self.expect.max_len)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PinError {
    Disabled,
    Indexing,
    Conflict,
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
    pub verified: bool,
    pub expect: Expect,
    bytes: u64,
    references: usize,
}

/// Dropping the last reservation returns entries, with their original age,
/// to the ordinary eviction list.
pub struct PinLease {
    disk: Arc<Disk>,
    keys: Vec<u128>,
}

impl PinLease {
    #[must_use]
    pub fn intact(&self) -> bool {
        let index = self.disk.lock();
        self.keys
            .iter()
            .all(|k| index.pins.get(k).is_some_and(|p| p.verified))
    }

    /// A permanent failure must not hold space for data that never arrived.
    pub fn release_missing(&mut self) {
        let mut index = self.disk.lock();
        self.keys.retain(|k| {
            if index.pins[k].entry.is_some() {
                return true;
            }
            index.release(*k);
            false
        });
    }
}

impl Drop for PinLease {
    fn drop(&mut self) {
        let mut index = self.disk.lock();
        for k in &self.keys {
            index.release(*k);
        }
    }
}

impl Index {
    fn release(&mut self, k: u128) {
        let Some(p) = self.pins.get_mut(&k) else {
            return;
        };
        p.references -= 1;
        if p.references == 0 {
            self.committed -= p.bytes;
            if let Some(entry) = p.entry {
                self.protected -= entry.bytes;
                self.entries.insert(k, entry);
            }
            self.pins.remove(&k);
        }
    }

    fn check_room(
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
    pub(crate) fn reserve(
        self: &Arc<Self>,
        articles: &[PinArticle],
        restoring: bool,
    ) -> Result<PinLease, PinError> {
        if !restoring
            && (self.indexing.load(Ordering::Acquire) || self.restoring.load(Ordering::Acquire))
        {
            return Err(PinError::Indexing);
        }
        let mut distinct = HashMap::with_capacity(articles.len());
        for article in articles {
            if article.id.is_empty()
                || article.id.len() > u16::MAX as usize
                || article.expect.min_len != article.expect.max_len
                || distinct
                    .insert(key(&article.id), article)
                    .is_some_and(|old| old.expect != article.expect || old.id != article.id)
            {
                return Err(PinError::Conflict);
            }
        }
        let free = free_space(&self.dir);
        let mut index = self.lock();
        let mut additional = 0_u64;
        let mut missing = 0_u64;
        for (&k, a) in &distinct {
            if let Some(p) = index.pins.get(&k) {
                if p.expect != a.expect {
                    return Err(PinError::Conflict);
                }
                continue;
            }
            let bytes = a.bytes();
            additional = additional.checked_add(bytes).ok_or(PinError::Conflict)?;
            if index.entries.get(&k).is_none_or(|e| e.bytes != bytes) {
                missing = missing.saturating_add(bytes);
            }
        }
        if !restoring {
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
        for (k, a) in distinct {
            keys.push(k);
            if let Some(p) = index.pins.get_mut(&k) {
                p.references += 1;
            } else {
                let entry = index.entries.remove(&k);
                index.protected += entry.map_or(0, |e| e.bytes);
                index.pins.insert(
                    k,
                    Protected {
                        entry,
                        expect: a.expect,
                        bytes: a.bytes(),
                        verified: false,
                        references: 1,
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
            if pin.expect != article.expect {
                return Err(PinError::Conflict);
            }
            if pin.verified {
                return Ok(true);
            }
            if pin.entry.is_none() {
                return Ok(false);
            }
            drop(index);
        }
        let path = self.path(k);
        let size = article.bytes();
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
        let valid = match read {
            Ok(file) => super::decode(file, &article.id).is_ok_and(|(data, posted)| {
                article.expect.admits(posted.offset, data.len() as u64)
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => return Err(PinError::Unavailable),
        };
        if !valid {
            // A missing or damaged copy must not count as local coverage
            // if the provider cannot replace it.
            self.discard(k, changes).await;
            return Ok(false);
        }
        let mut index = self.lock();
        let pin = index.pins.get_mut(&k).ok_or(PinError::Conflict)?;
        if pin.expect != article.expect {
            return Err(PinError::Conflict);
        }
        pin.verified = true;
        drop(index);
        drop(changes);
        Ok(true)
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
            .send(super::Write {
                message_id: Arc::clone(&article.id),
                posted,
                data,
                replace: true,
                done: Some(done),
                _queued: queued,
            })
            .await
            .map_err(|_| PinError::Unavailable)?;
        result.await.map_err(|_| PinError::Unavailable)?
    }
}

#[cfg(test)]
mod tests {
    use super::super::Posted;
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
        let mut lease = disk.reserve(&[a.clone(), b.clone()], false).unwrap();
        assert!(disk.verify(&a).await.unwrap());
        assert!(!disk.verify(&b).await.unwrap());
        lease.release_missing();
        assert_eq!(disk.stats().committed_bytes, a.bytes());
        drop(lease);
        assert_eq!(disk.lock().entries[&k].used, 1);

        // Leave the header and file length intact. Only the checksum can
        // distinguish this copy from a ready one after restart.
        let path = disk.path(k);
        let mut file = std::fs::read(&path).unwrap();
        *file.last_mut().unwrap() ^= 1;
        std::fs::write(&path, file).unwrap();
        let mut lease = disk.reserve(std::slice::from_ref(&a), false).unwrap();
        assert!(!disk.verify(&a).await.unwrap());
        assert!(!lease.intact());
        lease.release_missing();
        assert_eq!(disk.stats().committed_bytes, 0);
        assert_eq!(disk.stats().protected_bytes, 0);
        tokio::fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn shared_pins_charge_once_and_outlive_eviction() {
        let dir = std::env::temp_dir().join(format!("pin-{}", infinidysk_core::ItemId::new()));
        let a = article("a");
        let b = article("b");
        let disk = Disk::open(dir.clone(), a.bytes(), 3600).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while disk.indexing.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let first = disk.reserve(std::slice::from_ref(&a), false).unwrap();
        assert!(matches!(
            disk.reserve(&[b], false),
            Err(PinError::Capacity {
                available: 0,
                disk: false,
                ..
            })
        ));
        assert!(!first.intact());
        let mut conflict = a.clone();
        conflict.expect = Expect::exact(1, 4);
        assert!(matches!(
            disk.reserve(&[conflict], false),
            Err(PinError::Conflict)
        ));
        let second = disk.reserve(&[a.clone(), a.clone()], false).unwrap();
        assert_eq!(disk.stats().committed_bytes, a.bytes());
        disk.write_pin(
            &a,
            Posted {
                offset: 0,
                announced: 4,
            },
            Bytes::from_static(b"abcd"),
        )
        .await
        .unwrap();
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
