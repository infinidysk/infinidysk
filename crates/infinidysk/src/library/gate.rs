//! One gate per folder the library task touches (each library folder, the completed STRM
//! directory, each mount folder), so a mount that stops answering stalls only the calls
//! on its own folder. A blocking call runs on a worker that holds its folder's gate until
//! the call returns, however long that takes. A caller waits while the call makes
//! progress and gives up once it stops; later callers on that folder are turned away at
//! once, without starting another worker, until the hung call returns.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{OwnedMutexGuard, oneshot};
use tracing::{info, warn};

/// How long a call may go without progress before its caller gives up.
pub(super) const STALL: Duration = Duration::from_mins(2);

/// Why a gated call has no result.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Gated {
    /// The call failed; the folder answered.
    Failed(String),
    /// The folder did not answer, or an earlier call on it still has not returned. What
    /// the call does may still happen; nothing about the folder is known.
    Stalled(String),
}

impl std::fmt::Display for Gated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(reason) | Self::Stalled(reason) => f.write_str(reason),
        }
    }
}

pub(super) struct Gates {
    gates: Mutex<HashMap<PathBuf, Arc<Gate>>>,
    stall: Duration,
}

#[derive(Default)]
struct Gate {
    /// Held by the worker of the call in flight until the call returns.
    busy: Arc<tokio::sync::Mutex<()>>,
    /// Moved on by the call in flight as it reads entries.
    progress: AtomicUsize,
    /// A caller gave up on the call in flight; cleared once it returns.
    stalled: AtomicBool,
    /// The call in flight, so a caller waiting behind it can give up on it even when its
    /// own caller is gone.
    current: Mutex<Option<Arc<Mutex<Call>>>>,
}

impl Gates {
    pub(super) fn new(stall: Duration) -> Self {
        Self {
            gates: Mutex::default(),
            stall,
        }
    }

    fn gate(&self, folder: &Path) -> Arc<Gate> {
        let mut gates = self.gates.lock().unwrap_or_else(PoisonError::into_inner);
        // A gate only the map holds has no call in flight and no caller: it is a fresh
        // one, so folders a preview looked at once do not pile up.
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
        Arc::clone(gates.entry(folder.to_owned()).or_default())
    }

    /// Runs `work` on a blocking worker under the gate of `folder`. `work` moves the
    /// progress counter it gets on for each entry it reads.
    pub(super) async fn run<T: Send + 'static>(
        &self,
        folder: &Path,
        work: impl FnOnce(&AtomicUsize) -> io::Result<T> + Send + 'static,
    ) -> Result<T, Gated> {
        let gate = self.gate(folder);
        let stalled = || {
            Gated::Stalled(format!(
                "the folder {} did not answer within {} s",
                folder.display(),
                self.stall.as_secs()
            ))
        };
        if gate.stalled.load(Ordering::SeqCst) {
            return Err(stalled());
        }
        // An earlier call still runs: wait while it moves on.
        let lock = Arc::clone(&gate.busy).lock_owned();
        tokio::pin!(lock);
        let mut seen = gate.progress.load(Ordering::SeqCst);
        let mut ahead = gate.current();
        let call = Arc::new(Mutex::new(Call::default()));
        let answered = loop {
            tokio::select! {
                held = &mut lock => {
                    *gate.current.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(Arc::clone(&call));
                    break Answered {
                        gate: Arc::clone(&gate),
                        folder: folder.to_owned(),
                        call: Arc::clone(&call),
                        _held: held,
                    };
                }
                () = tokio::time::sleep(self.stall) => {
                    if gate.stalled.load(Ordering::SeqCst) {
                        return Err(stalled());
                    }
                    let now = gate.progress.load(Ordering::SeqCst);
                    let current = gate.current();
                    // A call that took the gate during the window has not had a whole
                    // window of its own yet.
                    let same = match (&ahead, &current) {
                        (Some(ahead), Some(current)) => Arc::ptr_eq(ahead, current),
                        (None, None) => true,
                        _ => false,
                    };
                    if now == seen && same {
                        // The call ahead stopped moving; if its own caller is gone, no one
                        // else marks the folder stalled for the callers after this one.
                        if let Some(ahead) = ahead.take() && gate.give_up_on(&ahead) {
                            warn_stalled(folder);
                        }
                        return Err(stalled());
                    }
                    seen = now;
                    ahead = current;
                }
            }
        };
        let (tx, mut rx) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            super::stall::stall_point(&answered.folder);
            let result = work(&answered.gate.progress);
            // A caller that gave up has dropped `rx`; `answered` tells it the call returned.
            let _ = tx.send(result);
            drop(answered);
        });
        let mut seen = gate.progress.load(Ordering::SeqCst);
        loop {
            match tokio::time::timeout(self.stall, &mut rx).await {
                Ok(Ok(result)) => return result.map_err(|e| Gated::Failed(e.to_string())),
                Ok(Err(_)) => return Err(Gated::Failed("the filesystem call crashed".to_owned())),
                Err(_) => {
                    let now = gate.progress.load(Ordering::SeqCst);
                    if now == seen {
                        break;
                    }
                    seen = now;
                }
            }
        }
        // A caller waiting behind this call may have given up on it first, and warned.
        // Warned even when the result lands meanwhile: the worker then says it answers again.
        if gate.give_up_on(&call) {
            warn_stalled(folder);
        }
        let gave_up = call.lock().unwrap_or_else(PoisonError::into_inner).gave_up;
        match rx.try_recv() {
            Ok(result) => result.map_err(|e| Gated::Failed(e.to_string())),
            Err(_) if !gave_up => Err(Gated::Failed("the filesystem call crashed".to_owned())),
            Err(_) => Err(stalled()),
        }
    }

    /// Waits until no call runs on `folder`.
    #[cfg(test)]
    pub(super) async fn settled(&self, folder: &Path) {
        drop(self.gate(folder).busy.lock().await);
    }
}

impl Gate {
    fn current(&self) -> Option<Arc<Mutex<Call>>> {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Marks the folder stalled behind `call` unless it already returned; whether this
    /// marked it. Under the lock of the call, so the worker either already returned or
    /// clears the flag once it does; a worker that returned (or panicked) never leaves it
    /// set, and a later call is never marked for this one.
    fn give_up_on(&self, call: &Mutex<Call>) -> bool {
        let mut call = call.lock().unwrap_or_else(PoisonError::into_inner);
        let marked = !call.returned && !call.gave_up;
        if marked {
            call.gave_up = true;
            self.stalled.store(true, Ordering::SeqCst);
        }
        drop(call);
        marked
    }
}

fn warn_stalled(folder: &Path) {
    warn!(
        folder = %folder.display(),
        reason = "no answer from the filesystem",
        "a library folder stopped answering; its library work waits until it answers again"
    );
}

/// What the caller and the worker of one call know of each other.
#[derive(Default)]
struct Call {
    /// The call returned or panicked.
    returned: bool,
    /// The caller gave up before the call returned, and marked the folder stalled.
    gave_up: bool,
}

/// Owned by the worker of a call: once the call returns or panics, the folder answers
/// again, then the gate opens.
struct Answered {
    gate: Arc<Gate>,
    folder: PathBuf,
    call: Arc<Mutex<Call>>,
    _held: OwnedMutexGuard<()>,
}

impl Drop for Answered {
    fn drop(&mut self) {
        *self
            .gate
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        let mut call = self.call.lock().unwrap_or_else(PoisonError::into_inner);
        call.returned = true;
        if call.gave_up {
            self.gate.stalled.store(false, Ordering::SeqCst);
            info!(
                folder = %self.folder.display(),
                "a library folder that had stopped answering answers again"
            );
        }
    }
}

/// The folder whose gate guards `path`: the deepest of `folders` it lies below, else
/// `path` itself.
pub(super) fn folder_of(folders: &[PathBuf], path: &Path) -> PathBuf {
    folders
        .iter()
        .filter(|f| path.starts_with(f))
        .max_by_key(|f| f.components().count())
        .map_or_else(|| path.to_owned(), Clone::clone)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::task::{Context, Poll, Waker};
    use std::time::Instant;

    use super::*;

    const SHORT: Duration = Duration::from_millis(200);

    /// A walk that reads an entry about every millisecond for `3 * SHORT`: each step is
    /// far below the stall window, while the whole walk outlasts several of them.
    fn walk_slowly(progress: &AtomicUsize) {
        let started = Instant::now();
        while started.elapsed() < SHORT * 3 {
            std::thread::sleep(Duration::from_millis(1));
            progress.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Blocks until the returned sender sends or drops.
    fn hang() -> (
        mpsc::Sender<()>,
        impl FnOnce(&AtomicUsize) -> io::Result<()> + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel::<()>();
        (tx, move |_: &AtomicUsize| {
            let _ = rx.recv();
            Ok(())
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_walk_that_moves_on_finishes() {
        let gates = Gates::new(SHORT);
        let walked = gates
            .run(Path::new("/lib"), |progress| {
                walk_slowly(progress);
                Ok(10)
            })
            .await;
        assert_eq!(walked, Ok(10));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_caller_waits_for_a_slow_walk_that_moves_on() {
        let gates = Arc::new(Gates::new(SHORT));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let first = tokio::spawn({
            let gates = Arc::clone(&gates);
            async move {
                gates
                    .run(Path::new("/lib"), move |progress| {
                        let _ = started_tx.send(());
                        walk_slowly(progress);
                        Ok("first")
                    })
                    .await
            }
        });
        started_rx.await.unwrap();
        let second = gates.run(Path::new("/lib"), |_| Ok("second")).await;
        assert_eq!(first.await.unwrap(), Ok("first"));
        assert_eq!(
            second,
            Ok("second"),
            "the second caller gave up on a walk that moved on"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hung_folder_turns_callers_away_and_others_go_on() {
        let gates = Gates::new(SHORT);
        let (release, work) = hang();
        let hung = gates.run(Path::new("/hung"), work).await;
        assert!(matches!(hung, Err(Gated::Stalled(_))), "{hung:?}");

        let ran = Arc::new(AtomicBool::new(false));
        let again = std::pin::pin!(gates.run(Path::new("/hung"), {
            let ran = Arc::clone(&ran);
            move |_| {
                ran.store(true, Ordering::SeqCst);
                Ok(())
            }
        }));
        let again = again.poll(&mut Context::from_waker(Waker::noop()));
        assert!(
            matches!(again, Poll::Ready(Err(Gated::Stalled(_)))),
            "a stalled folder is turned away at once: {again:?}"
        );
        assert!(
            !ran.load(Ordering::SeqCst),
            "no second worker on a stalled folder"
        );

        assert_eq!(gates.run(Path::new("/other"), |_| Ok(7)).await, Ok(7));

        drop(release);
        gates.settled(Path::new("/hung")).await;
        assert_eq!(gates.run(Path::new("/hung"), |_| Ok(8)).await, Ok(8));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_caller_gives_up_when_the_call_ahead_stops_moving() {
        let gates = Arc::new(Gates::new(SHORT));
        let (release, work) = hang();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let first = tokio::spawn({
            let gates = Arc::clone(&gates);
            async move {
                gates
                    .run(Path::new("/lib"), move |progress| {
                        let _ = started_tx.send(());
                        work(progress)
                    })
                    .await
            }
        });
        started_rx.await.unwrap();
        let second = gates.run(Path::new("/lib"), |_| Ok(())).await;
        assert!(matches!(second, Err(Gated::Stalled(_))), "{second:?}");
        assert!(matches!(first.await.unwrap(), Err(Gated::Stalled(_))));
        drop(release);
    }

    /// The call ahead returns within the window and the next queued call takes the gate
    /// without moving the progress count: the waiter behind it watches the new call for a
    /// whole window before it gives up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiter_watches_a_call_that_took_the_gate_for_a_whole_window() {
        const STALL: Duration = Duration::from_secs(1);
        let gates = Arc::new(Gates::new(STALL));
        let started = Instant::now();
        let (release_first, first_work) = hang();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let first = tokio::spawn({
            let gates = Arc::clone(&gates);
            async move {
                gates
                    .run(Path::new("/lib"), move |progress| {
                        let _ = started_tx.send(());
                        first_work(progress)
                    })
                    .await
            }
        });
        started_rx.await.unwrap();
        let (release_second, second_work) = hang();
        let second = tokio::spawn({
            let gates = Arc::clone(&gates);
            async move { gates.run(Path::new("/lib"), second_work).await }
        });
        // The gate's lock is fair: the second caller queues before the third.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let third = tokio::spawn({
            let gates = Arc::clone(&gates);
            async move { gates.run(Path::new("/lib"), |_| Ok("third")).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The first call returns halfway through the third caller's window; the second
        // call takes the gate and is still running when that window ends.
        tokio::time::sleep_until((started + STALL / 2).into()).await;
        drop(release_first);
        tokio::time::sleep_until((started + STALL * 5 / 4).into()).await;
        assert!(
            !third.is_finished(),
            "the third caller gave up on a call that had the gate for less than a window"
        );
        drop(release_second);

        assert_eq!(first.await.unwrap(), Ok(()));
        assert_eq!(second.await.unwrap(), Ok(()));
        assert_eq!(third.await.unwrap(), Ok("third"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hung_call_whose_caller_left_still_turns_callers_away() {
        let gates = Arc::new(Gates::new(SHORT));
        let (release, work) = hang();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let first = tokio::spawn({
            let gates = Arc::clone(&gates);
            async move {
                gates
                    .run(Path::new("/lib"), move |progress| {
                        let _ = started_tx.send(());
                        work(progress)
                    })
                    .await
            }
        });
        started_rx.await.unwrap();
        // The caller leaves before it gives up; its worker still hangs.
        first.abort();
        let _ = first.await;
        let second = gates.run(Path::new("/lib"), |_| Ok(())).await;
        assert!(matches!(second, Err(Gated::Stalled(_))), "{second:?}");

        let third = std::pin::pin!(gates.run(Path::new("/lib"), |_| Ok(())));
        let third = third.poll(&mut Context::from_waker(Waker::noop()));
        assert!(
            matches!(third, Poll::Ready(Err(Gated::Stalled(_)))),
            "the waiter that gave up marked the folder stalled: {third:?}"
        );

        drop(release);
        gates.settled(Path::new("/lib")).await;
        assert_eq!(gates.run(Path::new("/lib"), |_| Ok(2)).await, Ok(2));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_write_keeps_its_folder_gated_until_it_lands() {
        let root = std::env::temp_dir().join(format!(
            "infinidysk-gate-{}",
            infinidysk_core::ItemId::new()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("e.strm");
        let gates = Gates::new(SHORT);
        let (release, rx) = mpsc::channel::<()>();
        let written = gates
            .run(&root, {
                let file = file.clone();
                move |_| {
                    let _ = rx.recv();
                    std::fs::write(&file, "late")
                }
            })
            .await;
        assert!(matches!(written, Err(Gated::Stalled(_))), "{written:?}");
        let looked = gates
            .run(&root, {
                let file = file.clone();
                move |_| Ok(file.exists())
            })
            .await;
        assert!(
            matches!(looked, Err(Gated::Stalled(_))),
            "a look while the write may still land is no answer: {looked:?}"
        );
        drop(release);
        gates.settled(&root).await;
        let looked = gates
            .run(&root, {
                let file = file.clone();
                move |_| std::fs::read_to_string(&file)
            })
            .await;
        assert_eq!(looked.as_deref(), Ok("late"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_that_panics_late_opens_its_folder_again() {
        let gates = Gates::new(SHORT);
        let (release, rx) = mpsc::channel::<()>();
        let crashed = gates
            .run(Path::new("/lib"), move |_| -> io::Result<()> {
                let _ = rx.recv();
                panic!("a filesystem call crashed");
            })
            .await;
        assert!(matches!(crashed, Err(Gated::Stalled(_))), "{crashed:?}");
        drop(release);
        gates.settled(Path::new("/lib")).await;
        assert_eq!(gates.run(Path::new("/lib"), |_| Ok(1)).await, Ok(1));
    }

    #[tokio::test]
    async fn a_gate_nobody_holds_is_dropped() {
        let gates = Gates::new(SHORT);
        let (release, work) = hang();
        let hung = gates.run(Path::new("/hung"), work).await;
        assert!(matches!(hung, Err(Gated::Stalled(_))), "{hung:?}");
        for n in 0..5 {
            let folder = PathBuf::from(format!("/preview/{n}"));
            assert_eq!(gates.run(&folder, move |_| Ok(n)).await, Ok(n));
            gates.settled(&folder).await;
        }
        let other = gates.gate(Path::new("/other"));
        let mut kept: Vec<_> = gates.gates.lock().unwrap().keys().cloned().collect();
        kept.sort();
        assert_eq!(
            kept,
            [PathBuf::from("/hung"), PathBuf::from("/other")],
            "a gate a worker or caller holds stays"
        );
        drop((other, release));
    }

    #[test]
    fn a_path_takes_the_gate_of_its_deepest_folder() {
        let folders = [PathBuf::from("/lib"), PathBuf::from("/lib/strm")];
        assert_eq!(
            folder_of(&folders, Path::new("/lib/a/b")),
            Path::new("/lib")
        );
        assert_eq!(
            folder_of(&folders, Path::new("/lib/strm/a")),
            Path::new("/lib/strm")
        );
        assert_eq!(
            folder_of(&folders, Path::new("/elsewhere")),
            Path::new("/elsewhere")
        );
    }
}
