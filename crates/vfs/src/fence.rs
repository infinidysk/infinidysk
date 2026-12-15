//! Per-item read admission retained until delivery releases its reply bytes.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use infinidysk_core::{BlobId, FileMeta, ItemId, repair::Patch};
use infinidysk_db::repair_jobs::QUEUE_CAPACITY;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, watch};

use crate::scope::{Effects, Scope};

type Entries = Mutex<State>;

#[derive(Default)]
struct State {
    entries: HashMap<ItemId, Weak<Inner>>,
    // Failed or cancelled publications outlive their delivery handles.
    blocked: HashMap<ItemId, Arc<Inner>>,
    // SQL has settled. These publications still own their item writers while
    // retrying kernel invalidation, but no longer need global admission.
    refreshing: HashMap<BlobId, Refresh>,
    stamp: u64,
    active: Option<Active>,
}

struct Refresh {
    items: Vec<ItemId>,
    // A shared article can hold up a different NZB. Remember the conflict
    // only while this refresh owns it, to avoid fetching the release again.
    waiting: BTreeSet<BlobId>,
    done: watch::Sender<bool>,
}

struct Active {
    effects: Effects,
    items: Vec<ItemId>,
    done: watch::Sender<bool>,
}

/// Blocks new affected opens while the coordinator owns publication and invalidation.
#[must_use = "retain through SQL publication and delivery invalidation"]
pub struct Publication {
    entries: Arc<Entries>,
    fences: Vec<ReadFence>,
    nzb: BlobId,
}

pub(crate) enum Admission {
    Retry,
    Wait(watch::Receiver<bool>),
    Ready(ReadFence),
}

#[derive(Default)]
pub(crate) struct Fences {
    entries: Arc<Entries>,
}

/// Every path and open handle of an item shares this fence.
#[derive(Clone)]
pub struct ReadFence {
    inner: Arc<Inner>,
}

struct Inner {
    item: ItemId,
    entries: Weak<Entries>,
    gate: Arc<RwLock<()>>,
    version: watch::Sender<u64>,
    scopes: Mutex<Vec<Scope>>,
    accessed: Mutex<BTreeSet<String>>,
    blocked: AtomicBool,
}

/// The item revision that produced buffered data or a queued damage report.
#[derive(Clone)]
pub struct ReadVersion {
    fence: ReadFence,
    value: u64,
}

/// Delivery must retain this lease through the transport's use of its bytes.
#[must_use = "keep the read lease until the reply bytes are released"]
pub struct ReadLease {
    // Unlock before releasing the registry owner.
    _guard: OwnedRwLockReadGuard<()>,
    _fence: ReadFence,
}

/// Exclusive admission; it does not itself refresh readers or invalidate kernel pages.
#[must_use = "keep the write lease throughout publication and invalidation"]
pub struct WriteLease {
    _guard: OwnedRwLockWriteGuard<()>,
    fence: ReadFence,
}

/// Armed before bytes change. Dropping this stage keeps delivery blocked.
#[must_use = "abort before committing, or retire and confirm invalidation"]
pub struct ArmedWrites<'a> {
    writers: &'a mut [WriteLease],
    previously_blocked: Vec<bool>,
}

/// All reader revisions advanced; native invalidation must still succeed.
#[must_use = "confirm native invalidation before reopening delivery"]
pub struct RetiredWrites<'a> {
    writers: &'a mut [WriteLease],
}

impl State {
    fn refresh_full(&self) -> bool {
        i64::try_from(self.refreshing.len()).unwrap_or(i64::MAX) >= QUEUE_CAPACITY
    }
}

impl Fences {
    pub(crate) fn refresh_busy(&self, nzb: BlobId) -> bool {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.refresh_full()
            || entries.refreshing.contains_key(&nzb)
            || entries
                .refreshing
                .values()
                .any(|refresh| refresh.waiting.contains(&nzb))
    }

    pub(crate) fn refreshes(&self) -> Vec<BlobId> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.refreshing.keys().copied().collect()
    }

    pub(crate) fn refreshing(&self, nzb: BlobId) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .refreshing
            .contains_key(&nzb)
    }

    pub(crate) fn repair_pins(
        &self,
        cached_gap: impl Fn(ItemId) -> bool,
    ) -> (BTreeSet<BlobId>, BTreeSet<String>) {
        let live: Vec<_> = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .values()
            .filter_map(Weak::upgrade)
            .collect();
        let mut nzbs = BTreeSet::new();
        let mut articles = BTreeSet::new();
        for inner in live {
            // This snapshot and an idle gap entry own no delivery bytes.
            if Arc::strong_count(&inner) == 2 && cached_gap(inner.item) {
                continue;
            }
            let scopes = inner.scopes.lock().unwrap_or_else(PoisonError::into_inner);
            nzbs.extend(scopes.iter().filter_map(|scope| scope.nzb));
            // A reader may still fetch any article of its layout, so a named repair of
            // one it has not read yet stays too.
            for scope in scopes.iter() {
                scope.layout_ids(&mut articles);
            }
            drop(scopes);
            articles.extend(
                inner
                    .accessed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .cloned(),
            );
        }
        (nzbs, articles)
    }
    pub(crate) fn get(&self, item: ItemId) -> ReadFence {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let inner = entries
            .entries
            .get(&item)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let inner = Arc::new(Inner {
                    item,
                    entries: Arc::downgrade(&self.entries),
                    gate: Arc::new(RwLock::new(())),
                    version: watch::channel(0).0,
                    scopes: Mutex::new(Vec::new()),
                    accessed: Mutex::new(BTreeSet::new()),
                    blocked: AtomicBool::new(false),
                });
                entries.entries.insert(item, Arc::downgrade(&inner));
                inner
            });
        drop(entries);
        ReadFence { inner }
    }

    pub(crate) fn stamp(&self) -> u64 {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stamp
    }

    pub(crate) fn admit(&self, stamp: u64, item: ItemId, scope: Scope) -> Admission {
        let fence = self.get(item);
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if stamp != entries.stamp {
            return Admission::Retry;
        }
        // Selected items wait whatever they open; newly affected ones are caught by scope.
        if let Some(active) = &entries.active
            && (active.items.contains(&item) || active.effects.affects(&scope))
        {
            return Admission::Wait(active.done.subscribe());
        }
        fence.inner.remember(scope);
        drop(entries);
        Admission::Ready(fence)
    }

    pub(crate) fn publish(&self, nzb: BlobId, patches: &[Patch]) -> io::Result<Publication> {
        // Empty batches fence metadata-only publication for this NZB.
        if patches.len() > infinidysk_db::repair::MAX_PATCHES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid repair batch size",
            ));
        }
        let effects = Effects::new(nzb, patches);
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.active.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "repair publication is already active",
            ));
        }
        // A broken mount must not accumulate unbounded background tasks.
        // Reserve a slot before SQL, while publication is still exclusive.
        if entries.refresh_full() {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "too many repairs are waiting for FUSE refresh",
            ));
        }
        entries
            .stamp
            .checked_add(2)
            .ok_or_else(|| io::Error::other("publication revision exhausted"))?;
        let live: Vec<_> = entries.entries.values().filter_map(Weak::upgrade).collect();
        let mut fences: Vec<_> = live
            .iter()
            .filter(|inner| {
                let scopes = inner.scopes.lock().unwrap_or_else(PoisonError::into_inner);
                let mut retained = inner
                    .accessed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for scope in scopes.iter() {
                    effects.remember_shared(scope, &mut retained);
                }
                scopes.iter().any(|scope| scope.nzb == Some(nzb)) || effects.touches(&retained)
            })
            .map(|inner| ReadFence {
                inner: Arc::clone(inner),
            })
            .collect();
        // A retry already owns these writers. Waiting for it with global admission
        // closed would strand repairs of unrelated files.
        let mut busy = entries.refreshing.contains_key(&nzb);
        for refresh in entries.refreshing.values_mut() {
            if fences.iter().any(|f| refresh.items.contains(&f.item())) {
                busy = true;
                if i64::try_from(refresh.waiting.len()).unwrap_or(i64::MAX) < QUEUE_CAPACITY {
                    refresh.waiting.insert(nzb);
                }
            }
        }
        if busy {
            drop(entries);
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "a previous repair of this file is waiting for FUSE refresh",
            ));
        }
        let refreshing = |item| {
            entries
                .refreshing
                .values()
                .any(|refresh| refresh.items.contains(&item))
        };
        // Pick up abandoned blocks, including aliases no longer named by the patches.
        for inner in entries.blocked.values() {
            if !refreshing(inner.item)
                && !fences.iter().any(|fence| Arc::ptr_eq(&fence.inner, inner))
            {
                fences.push(ReadFence {
                    inner: Arc::clone(inner),
                });
            }
        }
        fences.sort_unstable_by_key(ReadFence::item);
        entries.stamp += 1;
        entries.active = Some(Active {
            effects,
            items: fences.iter().map(ReadFence::item).collect(),
            done: watch::channel(false).0,
        });
        drop(entries);
        drop(live);
        Ok(Publication {
            entries: Arc::clone(&self.entries),
            fences,
            nzb,
        })
    }
}

/// A publication's item writers. Borrowing the publication makes the writers drop
/// before global admission reopens.
#[must_use]
pub struct Writers<'a> {
    leases: Vec<WriteLease>,
    _publication: PhantomData<&'a Publication>,
}

impl Deref for Writers<'_> {
    type Target = [WriteLease];

    fn deref(&self) -> &[WriteLease] {
        &self.leases
    }
}

impl DerefMut for Writers<'_> {
    fn deref_mut(&mut self) -> &mut [WriteLease] {
        &mut self.leases
    }
}

impl<'w> IntoIterator for &'w mut Writers<'_> {
    type Item = &'w mut WriteLease;
    type IntoIter = std::slice::IterMut<'w, WriteLease>;

    fn into_iter(self) -> Self::IntoIter {
        self.leases.iter_mut()
    }
}

impl Publication {
    pub fn items(&self) -> impl Iterator<Item = ItemId> + '_ {
        self.fences.iter().map(ReadFence::item)
    }

    pub async fn writers(&self) -> Writers<'_> {
        let mut leases = Vec::with_capacity(self.fences.len());
        for fence in &self.fences {
            leases.push(fence.write().await);
        }
        Writers {
            leases,
            _publication: PhantomData,
        }
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let done = if let Some(refresh) = entries.refreshing.remove(&self.nzb) {
            Some(refresh.done)
        } else {
            entries.stamp += 1;
            entries.active.take().map(|active| active.done)
        };
        drop(entries);
        if let Some(done) = done {
            done.send_replace(true);
        }
    }
}

impl ReadFence {
    pub fn item(&self) -> ItemId {
        self.inner.item
    }

    #[must_use]
    pub fn version(&self) -> ReadVersion {
        ReadVersion {
            fence: self.clone(),
            value: *self.inner.version.borrow(),
        }
    }

    pub async fn read(&self) -> io::Result<ReadLease> {
        let lease = ReadLease {
            _guard: Arc::clone(&self.inner.gate).read_owned().await,
            _fence: self.clone(),
        };
        if self.inner.blocked.load(Ordering::Acquire) {
            return Err(io::Error::other("repair publication needs reconciliation"));
        }
        Ok(lease)
    }

    /// Native READ replies must not wait behind a writer that is invalidating
    /// kernel pages: the kernel can be waiting for that same READ to finish.
    pub fn try_read(&self) -> io::Result<ReadLease> {
        let guard = Arc::clone(&self.inner.gate)
            .try_read_owned()
            .map_err(|_| io::Error::other("repair publication is in progress"))?;
        if self.inner.blocked.load(Ordering::Acquire) {
            return Err(io::Error::other("repair publication needs reconciliation"));
        }
        Ok(ReadLease {
            _guard: guard,
            _fence: self.clone(),
        })
    }

    /// Wait for previously admitted reads, then block new reads of this item.
    /// A coordinator must retire buffered data and complete kernel invalidation before
    /// releasing this lease. This is admission, not a publication acknowledgement.
    pub async fn write(&self) -> WriteLease {
        WriteLease {
            _guard: Arc::clone(&self.inner.gate).write_owned().await,
            fence: self.clone(),
        }
    }
}

impl ReadVersion {
    #[must_use]
    pub fn is_current(&self) -> bool {
        *self.fence.inner.version.borrow() == self.value
    }

    /// Recheck after admission and keep publication out while recording this report.
    pub async fn read(&self) -> Option<ReadLease> {
        let lease = self.fence.read().await.ok()?;
        self.is_current().then_some(lease)
    }

    /// [`Self::read`] without waiting; `None` also while a writer holds the item.
    pub fn try_read(&self) -> Option<ReadLease> {
        let lease = self.fence.try_read().ok()?;
        self.is_current().then_some(lease)
    }

    pub(crate) fn latest(&self) -> Self {
        self.fence.version()
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        self.value == other.value && Arc::ptr_eq(&self.fence.inner, &other.fence.inner)
    }

    pub(crate) fn blocked(&self) -> bool {
        self.fence.inner.blocked.load(Ordering::Acquire)
    }

    /// Wait through both SQL publication and any subsequent kernel refresh.
    pub(crate) fn publication(&self) -> Option<watch::Receiver<bool>> {
        let registry = self.fence.inner.entries.upgrade()?;
        let entries = registry.lock().unwrap_or_else(PoisonError::into_inner);
        entries
            .active
            .as_ref()
            .filter(|active| active.items.contains(&self.fence.item()))
            .map(|active| active.done.subscribe())
            .or_else(|| {
                entries
                    .refreshing
                    .values()
                    .find(|refresh| refresh.items.contains(&self.fence.item()))
                    .map(|refresh| refresh.done.subscribe())
            })
    }

    pub(crate) async fn track(&self, nzb: Option<BlobId>, meta: &Arc<FileMeta>) -> bool {
        let Some(registry) = self.fence.inner.entries.upgrade() else {
            return true;
        };
        let scope = Scope::new(nzb, meta);
        let waiting = {
            let entries = registry.lock().unwrap_or_else(PoisonError::into_inner);
            if !self.is_current() {
                return false;
            }
            if let Some(active) = &entries.active
                && active.effects.affects(&scope)
                && !active.items.contains(&self.fence.item())
            {
                Some(active.done.subscribe())
            } else {
                self.fence.inner.remember(scope);
                None
            }
        };
        if let Some(mut waiting) = waiting {
            let _ = waiting.changed().await;
            return false;
        }
        true
    }

    pub(crate) async fn access(&self, id: &str) -> io::Result<()> {
        loop {
            if self.blocked() || !self.is_current() {
                return Err(io::Error::other(
                    "file revision changed before segment access",
                ));
            }
            let Some(registry) = self.fence.inner.entries.upgrade() else {
                return Ok(());
            };
            let waiting = {
                let entries = registry.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(active) = &entries.active
                    && active.effects.contains(id)
                    && !active.items.contains(&self.fence.item())
                {
                    Some(active.done.subscribe())
                } else {
                    if !id.is_empty() {
                        let mut accessed = self
                            .fence
                            .inner
                            .accessed
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if !accessed.contains(id) {
                            accessed.insert(id.to_owned());
                        }
                    }
                    None
                }
            };
            let Some(mut waiting) = waiting else {
                return Ok(());
            };
            let _ = waiting.changed().await;
        }
    }

    pub(crate) async fn changed(self) {
        let mut receiver = self.fence.inner.version.subscribe();
        if *receiver.borrow_and_update() == self.value {
            let _ = receiver.changed().await;
        }
    }
}

impl Inner {
    fn remember(&self, scope: Scope) {
        let mut scopes = self.scopes.lock().unwrap_or_else(PoisonError::into_inner);
        if scopes.iter().any(|old| old.same(&scope)) {
            return;
        }
        scopes.push(scope);
        // An expired layout stays only as the last record of its NZB. One liveness
        // snapshot serves both passes: metadata can drop between two reads.
        let live: Vec<bool> = scopes.iter().map(Scope::live).collect();
        let mut kept: Vec<_> = scopes
            .iter()
            .zip(&live)
            .filter(|(_, live)| **live)
            .map(|(s, _)| s.nzb)
            .collect();
        let mut live = live.into_iter();
        scopes.retain(|s| {
            live.next().unwrap_or(false)
                || (!kept.contains(&s.nzb) && {
                    kept.push(s.nzb);
                    true
                })
        });
    }
}

impl WriteLease {
    pub fn item(&self) -> ItemId {
        self.fence.item()
    }

    /// Arm before COMMIT. Dropping a failed publication must not expose old buffers.
    pub fn block(&mut self) {
        self.fence.inner.blocked.store(true, Ordering::Release);
        if let Some(entries) = self.fence.inner.entries.upgrade() {
            entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .blocked
                .insert(self.item(), Arc::clone(&self.fence.inner));
        }
    }

    fn acknowledge(&mut self) {
        self.fence.inner.blocked.store(false, Ordering::Release);
        if let Some(entries) = self.fence.inner.entries.upgrade() {
            entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .blocked
                .remove(&self.item());
        }
    }

    /// Arm the entire batch before SQL publication.
    pub fn arm(writers: &mut [Self]) -> ArmedWrites<'_> {
        let previously_blocked = writers
            .iter()
            .map(|writer| writer.fence.inner.blocked.load(Ordering::Acquire))
            .collect();
        for writer in writers.iter_mut() {
            writer.block();
        }
        ArmedWrites {
            writers,
            previously_blocked,
        }
    }

    /// Retire userspace buffers after publication. The caller must still confirm
    /// native invalidation before releasing exclusive admission.
    pub fn retire(&mut self) -> io::Result<RetiredWrites<'_>> {
        Self::arm(std::slice::from_mut(self)).retire()
    }

    fn advance(&mut self) -> io::Result<()> {
        let version = &self.fence.inner.version;
        let next = (*version.borrow())
            .checked_add(1)
            .ok_or_else(|| io::Error::other("file revision exhausted"))?;
        version.send_replace(next);
        Ok(())
    }
}

impl ArmedWrites<'_> {
    /// Only for a publication that did not commit or change delivery bytes.
    /// An earlier unfinished publication remains blocked.
    pub fn abort(self) {
        for (writer, blocked) in self.writers.iter_mut().zip(self.previously_blocked) {
            if !blocked {
                writer.acknowledge();
            }
        }
    }

    pub fn block(&mut self) {
        for writer in self.writers.iter_mut() {
            writer.block();
        }
    }
}

impl<'a> ArmedWrites<'a> {
    pub fn retire(self) -> io::Result<RetiredWrites<'a>> {
        for writer in self.writers.iter_mut() {
            writer.advance()?;
        }
        Ok(RetiredWrites {
            writers: self.writers,
        })
    }
}

impl RetiredWrites<'_> {
    /// After SQL and reader retirement, only the affected items need to stay
    /// closed. A fresh open of any other item will see the new database state.
    pub fn defer_refresh(self, publication: &Publication) -> io::Result<Self> {
        if publication.fences.len() != self.writers.len()
            || publication
                .fences
                .iter()
                .zip(self.writers.iter())
                .any(|(fence, writer)| !Arc::ptr_eq(&fence.inner, &writer.fence.inner))
        {
            return Err(io::Error::other(
                "retired writers do not match this publication",
            ));
        }
        let mut entries = publication
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if entries.refreshing.contains_key(&publication.nzb) {
            return Ok(self);
        }
        let active = entries
            .active
            .take()
            .expect("this publication owns global admission until deferred");
        // Install the next notification before waking waiters on the global slot.
        entries.refreshing.insert(
            publication.nzb,
            Refresh {
                items: active.items,
                waiting: BTreeSet::new(),
                done: watch::channel(false).0,
            },
        );
        entries.stamp += 1;
        drop(entries);
        active.done.send_replace(true);
        Ok(self)
    }

    /// Acknowledgement is reachable only after retirement and successful native
    /// invalidation of the whole batch. Errors and cancellation retain the block.
    pub async fn acknowledge_after(
        self,
        invalidation: impl std::future::Future<Output = io::Result<()>>,
    ) -> io::Result<()> {
        invalidation.await?;
        for writer in self.writers.iter_mut() {
            writer.acknowledge();
        }
        Ok(())
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let Some(entries) = self.entries.upgrade() else {
            return;
        };
        let mut entries = entries.lock().unwrap_or_else(PoisonError::into_inner);
        // Another lookup can replace the expired weak entry before this drop runs.
        if entries
            .entries
            .get(&self.item)
            .is_some_and(|entry| std::ptr::eq(entry.as_ptr(), self))
        {
            entries.entries.remove(&self.item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn one_segment(id: &str) -> Arc<FileMeta> {
        use infinidysk_core::{NzbFile, Segment, Segments};
        Arc::new(FileMeta::Nzb(NzbFile {
            segments: Segments {
                items: vec![Segment {
                    id: id.into(),
                    size: 1,
                    fallbacks: vec![],
                }],
                ..Segments::default()
            },
            proof: None,
        }))
    }

    fn named_patch(id: &str) -> Patch {
        use infinidysk_core::{ByteRange, PatchId, repair::Source};
        Patch {
            id: PatchId::new(),
            source: Source {
                set: [1; 16],
                file: [2; 16],
                range: ByteRange { start: 0, end: 1 },
                file_length: 1,
                message_id: Some(id.into()),
                part: None,
                total: None,
            },
            sha256: [0; 32],
        }
    }

    #[tokio::test]
    async fn active_readers_pin_their_layout_before_reading_it() {
        let registry = Fences::default();
        let meta = one_segment("later@test");
        let fence = registry.get(ItemId::new());
        let admitted = registry.admit(registry.stamp(), fence.item(), Scope::new(None, &meta));
        assert!(matches!(admitted, Admission::Ready(_)));
        let (_, articles) = registry.repair_pins(|_| false);
        assert!(articles.contains("later@test"));
    }

    #[tokio::test]
    async fn a_second_open_keeps_the_first_readers_layout_pinned() {
        let registry = Fences::default();
        let nzb = Some(BlobId::new());
        let fence = registry.get(ItemId::new());
        let first = one_segment("first@test");
        let second = one_segment("second@test");
        for meta in [&first, &second] {
            let admitted = registry.admit(registry.stamp(), fence.item(), Scope::new(nzb, meta));
            assert!(matches!(admitted, Admission::Ready(_)));
        }
        drop(second);
        let (nzbs, articles) = registry.repair_pins(|_| false);
        assert!(articles.contains("first@test"));
        assert!(!articles.contains("second@test"));
        assert_eq!(
            nzbs.into_iter().collect::<Vec<_>>(),
            nzb.into_iter().collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn opens_of_a_selected_item_wait_for_its_publication() {
        let registry = Fences::default();
        let shared = one_segment("shared@test");
        let fence = registry.get(ItemId::new());
        let admitted = registry.admit(registry.stamp(), fence.item(), Scope::new(None, &shared));
        assert!(matches!(admitted, Admission::Ready(_)));
        fence.version().access("shared@test").await.unwrap();
        drop(shared);
        let publication = registry
            .publish(BlobId::new(), &[named_patch("shared@test")])
            .unwrap();
        let other = one_segment("other@test");
        assert!(matches!(
            registry.admit(registry.stamp(), fence.item(), Scope::new(None, &other)),
            Admission::Wait(_)
        ));
        drop(publication);
        assert!(matches!(
            registry.admit(registry.stamp(), fence.item(), Scope::new(None, &other)),
            Admission::Ready(_)
        ));
    }

    #[tokio::test]
    async fn reconciliation_selects_an_unread_alias_after_its_metadata_expires() {
        use infinidysk_core::{ByteRange, NzbFile, PatchId, Segment, Segments, repair::Source};
        let registry = Fences::default();
        let meta = Arc::new(FileMeta::Nzb(NzbFile {
            segments: Segments {
                items: vec![Segment {
                    id: "shared@test".into(),
                    size: 1,
                    fallbacks: vec![],
                }],
                ..Segments::default()
            },
            proof: None,
        }));
        let alias = registry.get(ItemId::new());
        assert!(matches!(
            registry.admit(
                registry.stamp(),
                alias.item(),
                Scope::new(Some(BlobId::new()), &meta)
            ),
            Admission::Ready(_)
        ));
        let nzb = BlobId::new();
        let patches = [Patch {
            id: PatchId::new(),
            source: Source {
                set: [1; 16],
                file: [2; 16],
                range: ByteRange { start: 0, end: 1 },
                file_length: 1,
                message_id: Some("shared@test".into()),
                part: None,
                total: None,
            },
            sha256: [0; 32],
        }];
        let publication = registry.publish(nzb, &patches).unwrap();
        let mut writers = publication.writers().await;
        assert_eq!(writers.len(), 1);
        writers[0].block();
        drop(writers);
        drop(publication);
        drop(meta);
        assert!(alias.read().await.is_err());
        let retry = registry.publish(nzb, &patches).unwrap();
        let mut writers = retry.writers().await;
        assert_eq!(writers.len(), 1);
        writers[0]
            .retire()
            .unwrap()
            .acknowledge_after(async { Ok(()) })
            .await
            .unwrap();
        drop(writers);
        assert!(alias.read().await.is_ok());
    }

    #[tokio::test]
    async fn expired_metadata_keeps_only_accessed_articles_and_new_fetches_wait() {
        use infinidysk_core::{ByteRange, NzbFile, PatchId, Segment, Segments, repair::Source};
        let registry = Fences::default();
        let meta = Arc::new(FileMeta::Nzb(NzbFile {
            segments: Segments {
                items: vec![Segment {
                    id: "shared@test".into(),
                    size: 1,
                    fallbacks: vec![],
                }],
                ..Segments::default()
            },
            proof: None,
        }));
        let weak = Arc::downgrade(&meta);
        let touched = registry.get(ItemId::new());
        let untouched = registry.get(ItemId::new());
        for fence in [&touched, &untouched] {
            assert!(matches!(
                registry.admit(registry.stamp(), fence.item(), Scope::new(None, &meta)),
                Admission::Ready(_)
            ));
        }
        touched.version().access("shared@test").await.unwrap();
        drop(meta);
        assert!(
            weak.upgrade().is_none(),
            "cached native aliases do not pin metadata"
        );
        let publication = registry
            .publish(
                BlobId::new(),
                &[Patch {
                    id: PatchId::new(),
                    source: Source {
                        set: [1; 16],
                        file: [2; 16],
                        range: ByteRange { start: 0, end: 1 },
                        file_length: 1,
                        message_id: Some("shared@test".into()),
                        part: None,
                        total: None,
                    },
                    sha256: [3; 32],
                }],
            )
            .unwrap();
        let writers = publication.writers().await;
        assert_eq!(writers.len(), 1);
        assert_eq!(writers[0].item(), touched.item());
        let version = untouched.version();
        let mut access = Box::pin(version.access("shared@test"));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut access)
                .await
                .is_err()
        );
        drop(writers);
        drop(publication);
        access.await.unwrap();
    }

    #[tokio::test]
    async fn queued_reports_recheck_their_revision_after_admission() {
        let registry = Fences::default();
        let fence = registry.get(ItemId::new());
        let queued = fence.version();
        let mut publication = fence.write().await;
        let mut report = Box::pin(queued.read());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut report)
                .await
                .is_err(),
            "the report queues behind the writer"
        );
        publication
            .retire()
            .unwrap()
            .acknowledge_after(async { Ok(()) })
            .await
            .unwrap();
        drop(publication);
        assert!(report.await.is_none());
        let current = fence.version();
        let accepted = current.read().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), fence.write())
                .await
                .is_err()
        );
        drop(accepted);
        let mut publication = fence.write().await;
        publication
            .retire()
            .unwrap()
            .acknowledge_after(async { Ok(()) })
            .await
            .unwrap();
        drop(publication);
        assert!(!current.is_current());
    }

    #[tokio::test]
    async fn aliases_share_admission_and_other_items_keep_reading() {
        let registry = Fences::default();
        let item = ItemId::new();
        let first = registry.get(item);
        let alias = registry.get(item);
        let unrelated = registry.get(ItemId::new());
        let read = first.read().await.unwrap();
        drop(first);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), alias.write())
                .await
                .is_err()
        );
        let other = tokio::time::timeout(Duration::from_secs(1), unrelated.write())
            .await
            .unwrap();
        drop(other);
        drop(read);
        let write = tokio::time::timeout(Duration::from_secs(1), alias.write())
            .await
            .unwrap();
        let next = registry.get(item);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), next.read())
                .await
                .is_err()
        );
        drop(write);
        let read = tokio::time::timeout(Duration::from_secs(1), next.read())
            .await
            .unwrap()
            .unwrap();
        drop(read);
        drop(next);
        drop(alias);
        drop(unrelated);
        assert_eq!(
            registry.entries.lock().unwrap().entries.len(),
            0,
            "expired items do not accumulate"
        );
    }

    #[tokio::test]
    async fn cancelled_waiters_and_registry_teardown_leave_no_owned_entries() {
        let registry = Fences::default();
        let fence = registry.get(ItemId::new());
        let weak = Arc::downgrade(&fence.inner);
        let write = fence.write().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(20), fence.read())
                .await
                .is_err()
        );
        drop(write);
        let read = tokio::time::timeout(Duration::from_secs(1), fence.read())
            .await
            .unwrap()
            .unwrap();
        let entries = Arc::downgrade(&registry.entries);
        drop(registry);
        assert!(entries.upgrade().is_none());
        drop(fence);
        assert!(
            weak.upgrade().is_some(),
            "the lease retains its identity without the registry"
        );
        drop(read);
        assert!(weak.upgrade().is_none());
    }
}
