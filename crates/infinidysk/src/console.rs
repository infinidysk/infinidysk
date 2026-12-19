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
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{Layer, fmt};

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
    tracing_subscriber::registry()
        .with(console)
        .with(log_layers(filter, capture))
        .init();
    let bind = std::env::var("TOKIO_CONSOLE_BIND")
        .unwrap_or_else(|_| SocketAddr::new(Server::DEFAULT_IP, Server::DEFAULT_PORT).to_string());
    tracing::warn!(
        %bind,
        "diagnostics build: tokio-console serves task data without authentication, and the server is slower"
    );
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
        .with_filter(filter.and(filter_fn(|meta| !is_runtime_trace(meta))))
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
