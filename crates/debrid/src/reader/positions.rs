//! The two positions of one open file. A player reads the beginning of a file, then the
//! index at its end, and then plays from the beginning. So the position it leaves is kept
//! for a while, with its bytes and its running request: at one service every new request
//! costs more than a second. It takes nothing meanwhile, as most jumps lead nowhere back.

use std::sync::Arc;
use std::time::Duration;

use tokio::task::{self, AbortHandle};
use tokio::time::sleep;

use super::{Episode, Inner, Life, Open};
use crate::error::Suspension;

/// How long a position is kept that the reader does not come back to.
const KEPT: Duration = Duration::from_secs(10);

/// What one reader has open. It changes under the lock of the account's standing, so
/// whatever ends the reader ends both.
#[derive(Debug)]
pub(crate) struct Positions {
    /// Where it reads.
    now: Arc<Open>,
    /// Where it was before its last jump, and the task that ends this after [`KEPT`].
    kept: Option<(Arc<Open>, AbortHandle)>,
}

impl Positions {
    pub(crate) const fn new(now: Arc<Open>) -> Self {
        Self { now, kept: None }
    }

    /// Ends both for a suspended account. No byte is served after this returns.
    pub(crate) fn suspend(mut self, account: &Inner, why: Suspension) {
        self.now.end(account, Life::Suspended(why));
        self.let_go(account);
    }

    /// Ends the one that is kept. Nobody hears of it.
    pub(crate) fn let_go(&mut self, account: &Inner) {
        if let Some((kept, timer)) = self.kept.take() {
            timer.abort();
            kept.end(account, Life::Closed);
        }
    }

    /// The reader `id` goes to `pos`, out of reach of where it is. Returns the position to
    /// go on with, or `None` when the one it has starts over.
    pub(super) fn jump(&mut self, pos: u64, id: u64, account: &Arc<Inner>) -> Option<Arc<Open>> {
        let stays = self.now.lock().leave();
        let next = match self.kept.take_if(|(kept, _)| kept.lock().reaches(pos)) {
            Some((kept, timer)) => {
                timer.abort();
                // What failed while nobody read there is forgotten, as at a fresh start.
                let mut state = kept.lock();
                (state.stuck, state.episode) = (0, Episode::default());
                drop(state);
                kept
            }
            None if stays => self.now.beside(&account.shared.memory),
            None => return None,
        };
        let before = std::mem::replace(&mut self.now, Arc::clone(&next));
        self.let_go(account);
        let stop = before.lock().stop;
        next.lock().stop = stop;
        if stays {
            let timer = tokio::spawn(run_out(Arc::clone(account), id));
            self.kept = Some((before, timer.abort_handle()));
        } else {
            before.end(account, Life::Closed);
        }
        Some(next)
    }
}

/// Ends what the reader `id` keeps when it did not come back, or sooner when somebody waits
/// for memory.
async fn run_out(account: Arc<Inner>, id: u64) {
    tokio::select! {
        () = sleep(KEPT) => {}
        () = account.shared.memory.wanted() => {}
    }
    account.positions(id, |positions| {
        // The reader may have come back just now, and even left again.
        if matches!(&positions.kept, Some((_, timer)) if timer.id() == task::id()) {
            positions.let_go(&account);
        }
    });
}
