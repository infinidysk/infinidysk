//! The developer diagnostics build: serves task data to the `tokio-console` CLI.
//!
//! Compiled only with the `tokio-console` feature and `--cfg tokio_unstable`. A private
//! module of the binary, so the library has no developer-only API.

use std::net::SocketAddr;
use std::time::Duration;

use console_subscriber::{ConsoleLayer, Server};
use infinidysk::logs::Capture;
use tracing::{Metadata, Subscriber};
use tracing_subscriber::filter::{EnvFilter, FilterExt as _, filter_fn};
use tracing_subscriber::layer::{Filter, Identity, SubscriberExt as _};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{Layer, Registry, fmt};

/// How long an ended task stays in the console. The engine starts a task per segment fetch
/// and per FUSE request, and an ended task holds about 50 kB (two latency histograms): at
/// 100 tasks/s the upstream hour grew by 5 MB every second. The CLI itself keeps an ended
/// task for 6 s.
///
/// A paused client suspends this. console-subscriber 0.5.0 keeps every ended task it has
/// not sent, whatever its age, and it stays paused after the client quits. It has no
/// option against that, so the README says to resume first.
const RETENTION: Duration = Duration::from_secs(6);

/// Events the console buffers before its aggregator drains them. The aggregator drains
/// slowly until the buffer is half full, so the upstream 102,400 held up to 1.2 GB of ended
/// tasks at 1000 tasks/s. 8192 dropped no event up to 3000 tasks/s.
const EVENT_BUFFER: usize = 8192;

/// Installs the global subscriber: the console layer next to the log layers.
pub(crate) fn init(filter: EnvFilter, capture: Capture) {
    // ponytail: a malformed `TOKIO_CONSOLE_*` value, or a port already in use, panics inside
    // console-subscriber (the port on the console's own thread, so the server keeps running
    // without a console). Fine for a developer build; parse the address ourselves to fail
    // with one line instead.
    let console = ConsoleLayer::builder()
        .retention(RETENTION)
        .event_buffer_capacity(EVENT_BUFFER)
        // After the defaults, so `TOKIO_CONSOLE_*` variables win.
        .with_default_env()
        .spawn();
    subscriber(console, filter, capture).init();
    let bind = std::env::var("TOKIO_CONSOLE_BIND")
        .unwrap_or_else(|_| SocketAddr::new(Server::DEFAULT_IP, Server::DEFAULT_PORT).to_string());
    tracing::warn!(
        %bind,
        "diagnostics build: tokio-console serves task data without authentication, and the server is slower"
    );
}

/// The console layer, the spans of named tasks and the logs, each behind its own filter.
fn subscriber<C>(
    console: C,
    filter: EnvFilter,
    capture: Capture,
) -> impl Subscriber + Send + Sync + 'static
where
    C: Layer<Registry> + Send + Sync + 'static,
{
    tracing_subscriber::registry()
        .with(console)
        .with(task_spans())
        .with(log_layers(filter, capture))
}

/// stdout and the log capture behind one filter, so both keep showing the same events.
/// The filter is per layer, not global: a global filter would hide Tokio's `trace` data
/// from the console layer too.
fn log_layers<S>(filter: EnvFilter, capture: Capture) -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fmt::layer()
        .and_then(capture)
        .with_filter(log_filter(filter))
}

/// `filter` minus the spans that exist only for the console, so the logs of this build
/// match the logs of a normal build.
fn log_filter<S: Subscriber>(filter: EnvFilter) -> impl Filter<S> {
    filter.and(filter_fn(|meta| {
        !is_runtime_trace(meta) && !is_task_span(meta)
    }))
}

/// Asks for the span of each named task and does nothing with it. The console and the logs
/// both filter that span out, and a span no layer asks for is never made: the task's
/// current span would stay Tokio's own, which is what the span is there to prevent (see
/// `infinidysk_nntp::spawn_named`).
fn task_spans<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    Identity::new().with_filter(filter_fn(is_task_span))
}

/// The span a named task runs in.
fn is_task_span(meta: &Metadata<'_>) -> bool {
    meta.is_span() && meta.target() == infinidysk_nntp::TASK_SPAN_TARGET
}

/// Tokio's own instrumentation, which only the console wants. Without this, `RUST_LOG=trace`
/// pours it into stdout, the ring and the log file. `tokio::`, not `tokio`, so `tokio_util`
/// and `tokio_rustls` logs stay.
///
/// The stderr logs that `main` writes before [`init`] (the `import-rollback` command and
/// the wait for the config folder) do not pass through this filter: with `RUST_LOG=trace`
/// they show Tokio's instrumentation.
fn is_runtime_trace(meta: &Metadata<'_>) -> bool {
    let target = meta.target();
    *meta.level() == tracing::Level::TRACE
        && (target == "tokio"
            || target.starts_with("tokio::")
            || target == "runtime"
            || target.starts_with("runtime::")
            || meta.name().starts_with("runtime."))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::ThreadId;

    use infinidysk::logs::{LOGS, Level};
    use tracing::Instrument as _;
    use tracing::span::{Attributes, Id};
    use tracing_subscriber::layer::Context;

    use super::*;

    /// Counts Tokio's instrumentation.
    struct Runtime(Arc<AtomicUsize>);

    impl<S: Subscriber> Layer<S> for Runtime {
        fn on_new_span(&self, attrs: &Attributes<'_>, _: &Id, _: Context<'_, S>) {
            if is_runtime_trace(attrs.metadata()) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            if is_runtime_trace(event.metadata()) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Counts the times a thread other than `home` entered a span the layer is shown.
    struct Foreign {
        home: ThreadId,
        entered: Arc<AtomicUsize>,
    }

    impl<S: Subscriber> Layer<S> for Foreign {
        fn on_enter(&self, _: &Id, _: Context<'_, S>) {
            if std::thread::current().id() != self.home {
                self.entered.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// The real stack around a stand-in for the console layer, which is shown Tokio's
    /// instrumentation and nothing else. `entered` counts what the stand-in sees.
    fn stack(entered: &Arc<AtomicUsize>) -> impl Subscriber + Send + Sync + 'static {
        let console = Foreign {
            home: std::thread::current().id(),
            entered: Arc::clone(entered),
        };
        subscriber(
            console.with_filter(filter_fn(is_runtime_trace)),
            EnvFilter::new("trace"),
            Capture::MEMORY,
        )
    }

    /// What the `SQLite` driver's worker does with each query: it enters the span that
    /// was current where the query was made, on its own thread.
    fn query() {
        let span = tracing::Span::current();
        std::thread::spawn(move || drop(span.enter()))
            .join()
            .unwrap();
    }

    #[test]
    fn a_worker_thread_enters_the_span_of_a_named_task_not_tokios() {
        let console = Arc::default();
        let subscriber = stack(&console);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            runtime.block_on(async {
                tokio::spawn(async { query() }).await.unwrap();
                assert_eq!(
                    console.load(Ordering::Relaxed),
                    1,
                    "the worker entered Tokio's span of a plain task: a poll that never ran"
                );
                infinidysk_nntp::spawn_named("console-test", async { query() })
                    .await
                    .unwrap();
                assert_eq!(
                    console.load(Ordering::Relaxed),
                    1,
                    "the span of a named task is not the console's"
                );
            });
        });
    }

    /// A span that no layer asks for is never made, and callsites keep that answer for the
    /// whole process, tests of other stacks included. So this asks the stack itself.
    #[test]
    fn the_stack_asks_for_the_span_of_a_named_task_and_the_logs_do_not() {
        let meta = tracing::trace_span!(target: infinidysk_nntp::TASK_SPAN_TARGET, "named_task")
            .metadata()
            .expect("a span from the macro keeps its metadata, enabled or not");
        assert!(is_task_span(meta));
        assert!(!stack(&Arc::default()).register_callsite(meta).is_never());
        let logs = log_filter::<Registry>(EnvFilter::new("trace"));
        assert!(logs.callsite_enabled(meta).is_never());
    }

    #[test]
    fn logs_keep_task_events_and_drop_tokio_instrumentation() {
        const TASK: &str = "console-test-task";
        let seen = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry()
            // Behind a filter: a layer without one asks for every span, and callsites keep
            // that answer for the stacks of the tests that run at the same time.
            .with(Runtime(Arc::clone(&seen)).with_filter(filter_fn(is_runtime_trace)))
            .with(log_layers(EnvFilter::new("trace"), Capture::MEMORY));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            runtime.block_on(async {
                tokio::spawn(
                    async {
                        // Tokio reports the timer inside this span: without the log
                        // filter the ring holds a second entry.
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        tracing::trace!("in the task");
                    }
                    .instrument(tracing::info_span!("maintenance", task = TASK)),
                )
                .await
                .unwrap();
            });
        });
        assert!(
            seen.load(Ordering::Relaxed) > 0,
            "the build has Tokio's instrumentation"
        );
        let entries = LOGS.snapshot(Level::Trace, Some(TASK));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].message, "in the task");
    }
}
