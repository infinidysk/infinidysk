//! Task spawning that names each task for the diagnostics build.
//!
//! It lives in this crate because every crate that starts streaming tasks depends on it.

use std::future::Future;

use tokio::runtime::Handle;
use tokio::task::{AbortHandle, JoinHandle, JoinSet};

/// Target of the span a [`spawn_named`] task runs in, in the diagnostics build. The
/// diagnostics subscriber enables spans with this target and keeps them out of the logs.
pub const TASK_SPAN_TARGET: &str = "infinidysk::task";

/// Starts `future` as a task called `name`.
///
/// A normal build calls `tokio::spawn` and drops the name. The diagnostics build (the
/// `tokio-console` feature with `--cfg tokio_unstable`) does two more things:
///
/// - tokio-console shows `name`. One spawn site can serve several purposes, and Tokio
///   records no parent for a task, so the spawn location alone does not tell them apart.
/// - The task runs in a span of its own. A library that enters the caller's current span
///   on another thread, as the `SQLite` driver's worker does, would otherwise enter Tokio's
///   task span. The console would count that as a poll of the task, and the reply that
///   wakes the task as the task waking itself.
///
/// # Panics
///
/// Outside a Tokio runtime, like `tokio::spawn`.
#[track_caller]
pub fn spawn_named<F>(name: &'static str, future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(all(tokio_unstable, feature = "tokio-console"))]
    {
        use tracing::Instrument as _;

        tokio::task::Builder::new()
            .name(name)
            .spawn(future.instrument(task_span(name)))
            .expect("Builder::spawn has no error path: Tokio 1.x always returns Ok(handle)")
    }
    #[cfg(not(all(tokio_unstable, feature = "tokio-console")))]
    {
        let _ = name;
        tokio::spawn(future)
    }
}

/// Like [`spawn_named`], on the runtime of `handle`. It needs no runtime around the call.
#[track_caller]
pub fn spawn_named_on<F>(name: &'static str, handle: &Handle, future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(all(tokio_unstable, feature = "tokio-console"))]
    {
        use tracing::Instrument as _;

        tokio::task::Builder::new()
            .name(name)
            .spawn_on(future.instrument(task_span(name)), handle)
            .expect("Builder::spawn_on has no error path: Tokio 1.x always returns Ok(handle)")
    }
    #[cfg(not(all(tokio_unstable, feature = "tokio-console")))]
    {
        let _ = name;
        handle.spawn(future)
    }
}

/// Like [`spawn_named`], for a task that `set` owns.
///
/// # Panics
///
/// Outside a Tokio runtime, like [`JoinSet::spawn`].
#[track_caller]
pub fn spawn_named_in<F>(set: &mut JoinSet<F::Output>, name: &'static str, future: F) -> AbortHandle
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    #[cfg(all(tokio_unstable, feature = "tokio-console"))]
    {
        use tracing::Instrument as _;

        set.build_task()
            .name(name)
            .spawn(future.instrument(task_span(name)))
            .expect("Builder::spawn has no error path: Tokio 1.x always returns Ok(handle)")
    }
    #[cfg(not(all(tokio_unstable, feature = "tokio-console")))]
    {
        let _ = name;
        set.spawn(future)
    }
}

/// The span a named task runs in. A root span: with the spawner as its parent, the task's
/// log lines would gain the spawner's span context, which a normal build does not give them.
#[cfg(all(tokio_unstable, feature = "tokio-console"))]
fn task_span(name: &'static str) -> tracing::Span {
    tracing::trace_span!(target: TASK_SPAN_TARGET, parent: None, "named_task", name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_a_task_on_the_runtime_of_a_handle() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        // No runtime is entered here, where `tokio::spawn` panics: the handle alone says
        // where the task runs.
        let task = spawn_named_on("test-task", runtime.handle(), async { 7 });
        assert_eq!(runtime.block_on(task).unwrap(), 7);
    }

    /// Makes tracing ask every subscriber about a span, not only the current thread's.
    ///
    /// The tests below install their subscriber for one thread. While the process has one
    /// subscriber, tracing asks the thread that reaches a span first whether to make it,
    /// and keeps the answer for all threads. A test thread without a subscriber then
    /// turned the span off for the test that looks at it (5 of 60 runs). A second
    /// subscriber that stays alive ends that shortcut. It turns every level off, so no
    /// thread reaches a span while it is the only subscriber.
    #[cfg(all(tokio_unstable, feature = "tokio-console"))]
    fn ask_every_subscriber() {
        use tracing_subscriber::filter::LevelFilter;
        use tracing_subscriber::layer::SubscriberExt as _;

        static SECOND: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
        SECOND.get_or_init(|| {
            tracing::Dispatch::new(tracing_subscriber::registry().with(LevelFilter::OFF))
        });
    }

    /// What the `SQLite` driver does: it asks for the current span inside the task.
    #[cfg(all(tokio_unstable, feature = "tokio-console"))]
    #[tokio::test]
    async fn a_named_task_runs_in_its_own_span() {
        fn current() -> Option<(&'static str, &'static str)> {
            tracing::Span::current()
                .metadata()
                .map(|meta| (meta.target(), meta.name()))
        }

        ask_every_subscriber();
        // The bare registry enables every span, Tokio's task spans included.
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry());
        let plain = tokio::spawn(async { current() }).await.unwrap();
        let named = spawn_named("test-task", async { current() }).await.unwrap();
        let on = spawn_named_on("test-task", &Handle::current(), async { current() })
            .await
            .unwrap();
        let mut set = JoinSet::new();
        spawn_named_in(&mut set, "test-task", async { current() });
        let owned = set.join_next().await.unwrap().unwrap();
        assert_eq!(plain, Some(("tokio::task", "runtime.spawn")));
        assert_eq!(named, Some((TASK_SPAN_TARGET, "named_task")));
        assert_eq!(on, Some((TASK_SPAN_TARGET, "named_task")));
        assert_eq!(owned, Some((TASK_SPAN_TARGET, "named_task")));
    }

    /// Collects the `task.name` of each task Tokio starts: the name tokio-console shows.
    #[cfg(all(tokio_unstable, feature = "tokio-console"))]
    #[derive(Clone, Default)]
    struct Names(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    #[cfg(all(tokio_unstable, feature = "tokio-console"))]
    impl tracing::field::Visit for Names {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if field.name() == "task.name" {
                self.0.lock().unwrap().push(format!("{value:?}"));
            }
        }
    }

    #[cfg(all(tokio_unstable, feature = "tokio-console"))]
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Names {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _: &tracing::span::Id,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if attrs.metadata().name() == "runtime.spawn" {
                attrs.record(&mut self.clone());
            }
        }
    }

    #[cfg(all(tokio_unstable, feature = "tokio-console"))]
    #[tokio::test]
    async fn tokio_knows_a_task_by_its_name() {
        use tracing_subscriber::layer::SubscriberExt as _;

        ask_every_subscriber();
        let names = Names::default();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(names.clone()));
        spawn_named("test-task", async {}).await.unwrap();
        spawn_named_on("test-handle-task", &Handle::current(), async {})
            .await
            .unwrap();
        let mut set = JoinSet::new();
        spawn_named_in(&mut set, "test-set-task", async {});
        set.join_next().await.unwrap().unwrap();
        assert_eq!(
            *names.0.lock().unwrap(),
            ["test-task", "test-handle-task", "test-set-task"]
        );
    }
}
