// infinidysk patch: not in upstream sqlx-sqlite. See `vendor/README.md`.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures_intrusive::sync::ManualResetEvent;

/// Counts the open SQLite handles of every connection made with one set of
/// [`SqliteConnectOptions`](crate::SqliteConnectOptions).
///
/// A connection counts from just before its worker thread starts until its SQLite handle
/// is closed. This includes two cases that `Pool::close` does not wait for:
///
/// - a connect whose future was dropped while the worker thread still opened the file;
/// - a connection dropped without `close`, whose handle closes later on its worker thread.
///
/// After `Pool::close` returns, no new connection starts, so [`closed`](Self::closed)
/// then returns once the database files are no longer open.
#[derive(Clone, Default)]
pub struct SqliteOpenHandles(Arc<Inner>);

struct Inner {
    open: Mutex<usize>,
    /// Set exactly while `open` is zero; changed only while `open` is locked.
    none_open: ManualResetEvent,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            open: Mutex::new(0),
            none_open: ManualResetEvent::new(true),
        }
    }
}

impl SqliteOpenHandles {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many handles are open or being opened now.
    pub fn count(&self) -> usize {
        *self.lock()
    }

    /// Waits until no handle is open or being opened.
    pub async fn closed(&self) {
        loop {
            self.0.none_open.wait().await;
            if self.count() == 0 {
                return;
            }
        }
    }

    /// Counts one handle until the returned guard drops.
    pub(crate) fn open(&self) -> OpenHandle {
        let mut open = self.lock();
        *open += 1;
        self.0.none_open.reset();
        OpenHandle(self.clone())
    }

    fn lock(&self) -> MutexGuard<'_, usize> {
        // The counter stays valid even if a holder panicked.
        self.0.open.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for SqliteOpenHandles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SqliteOpenHandles")
            .field(&self.count())
            .finish()
    }
}

/// One counted handle. Drop it only after the SQLite handle is closed.
pub(crate) struct OpenHandle(SqliteOpenHandles);

impl Drop for OpenHandle {
    fn drop(&mut self) {
        let mut open = self.0.lock();
        *open -= 1;
        if *open == 0 {
            self.0 .0.none_open.set();
        }
    }
}
