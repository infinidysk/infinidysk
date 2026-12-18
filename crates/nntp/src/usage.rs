use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Bytes read from one provider's sockets, and the cap past which requests skip it.
/// Attach with [`Endpoint::with_usage`](crate::Endpoint::with_usage).
#[derive(Debug, Default)]
pub struct Usage {
    used: AtomicU64,
    /// 0 for no cap.
    cap: AtomicU64,
    /// Also counts every byte added here; see [`within`](Self::within).
    parent: Option<Arc<Self>>,
}

impl Usage {
    /// Counts its own bytes and adds each to `parent` too; used up when `parent` is.
    /// For a caller that needs the bytes of its own connections only, while they still
    /// count against the provider's quota.
    #[must_use]
    pub fn within(parent: Arc<Self>) -> Self {
        Self {
            parent: Some(parent),
            ..Self::default()
        }
    }

    pub(crate) fn add(&self, bytes: u64) {
        // A parent's increment publishes the preceding charge to its child meter.
        self.used.fetch_add(bytes, Ordering::Release);
        if let Some(parent) = &self.parent {
            parent.add(bytes);
        }
    }

    /// Bytes counted here. If a child meter added bytes to this counter, reading
    /// the child after observing that charge here includes the child's increment.
    #[must_use]
    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    pub fn set_used(&self, bytes: u64) {
        self.used.store(bytes, Ordering::Relaxed);
    }

    #[must_use]
    pub fn cap(&self) -> Option<u64> {
        Some(self.cap.load(Ordering::Relaxed)).filter(|&cap| cap > 0)
    }

    pub fn set_cap(&self, cap: Option<u64>) {
        self.cap.store(cap.unwrap_or(0), Ordering::Relaxed);
    }

    /// Checked before each request, so requests in flight may overshoot the cap a little.
    #[must_use]
    pub fn exhausted(&self) -> bool {
        self.cap().is_some_and(|cap| self.used() >= cap)
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.exhausted())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_usage_within_another_counts_into_both_and_stops_with_it() {
        let quota = Arc::new(Usage::default());
        quota.set_used(10_000);
        let own = Usage::within(Arc::clone(&quota));
        own.add(300);
        assert_eq!(own.used(), 300);
        assert_eq!(quota.used(), 10_300);

        // Other traffic on the parent, and a reset of it, never reach the child.
        quota.add(5_000);
        quota.set_used(0);
        own.add(200);
        assert_eq!(own.used(), 500);
        assert_eq!(quota.used(), 200);

        assert!(!own.exhausted());
        quota.set_cap(Some(200));
        assert!(own.exhausted());
        assert_eq!(own.cap(), None);
    }
}
