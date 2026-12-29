use std::os::unix::process::CommandExt as _;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context as _;
use infinidysk::app::{self, Boot, Exit};
use infinidysk::instance::{Attempt, Error as LockError, InstanceLock};
use infinidysk::logs::{self, Capture};
use infinidysk::update::swap::{self, Guard, Start, Swapped};
use infinidysk::update::{self, Failure};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

#[cfg(feature = "tokio-console")]
mod console;

fn main() -> anyhow::Result<()> {
    // Tune glibc arenas and thresholds before Tokio spawns worker threads.
    let allocator = infinidysk_allocator::configure();
    // Run the primary Tokio runtime on one `current_thread` reactor wired as shard 0 of
    // `IoRuntime` so NNTP I/O, streaming, cache, and WebDAV/FUSE stay cache-hot without
    // cross-core work-stealing contention; overflow shards spill onto dedicated OS threads
    // if shard 0 saturates, while blocking work still uses `spawn_blocking` across all cores.
    let config = infinidysk_nntp::IoRuntimeConfig::default();
    let hooks = infinidysk_nntp::PrimaryHooks::new(config);
    let park = hooks.clone();
    let unpark = hooks.clone();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .on_thread_park(move || park.on_park())
        .on_thread_unpark(move || unpark.on_unpark())
        .build()?
        .block_on(run(allocator, hooks))
}

async fn run(
    allocator: infinidysk_allocator::Applied,
    primary: infinidysk_nntp::PrimaryHooks,
) -> anyhow::Result<()> {
    // Asked now: once an update or an admin replaces the file, the system no longer
    // knows this path.
    let exe = std::env::current_exe();
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("reset-password")) {
        if std::env::args_os().nth(2).is_some() {
            eprintln!("usage: infinidysk reset-password");
            std::process::exit(2);
        }
        if let Err(reason) = app::reset_password().await {
            tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .init();
            tracing::warn!(%reason, "could not reset the admin password");
            std::process::exit(1);
        }
        println!("Admin password reset. Start infinidysk and sign in again.");
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("openapi") {
        println!("{}", infinidysk::admin::openapi_json()?);
        return Ok(());
    }
    // An update runs this on the new binary before it replaces the old one.
    if std::env::args().nth(1).as_deref() == Some("version") {
        let about = infinidysk::update::stage::About::own();
        println!("{}", serde_json::to_string(&about)?);
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("import-report") {
        let args: Vec<String> = std::env::args().skip(2).collect();
        if args.first().is_some_and(|a| a == "--from") {
            let lines = infinidysk::upgrade::ReportProgress::default();
            let progress = |p| {
                if let Some(line) = lines.line(p, std::time::Instant::now()) {
                    eprintln!("{line}");
                }
            };
            print!(
                "{}",
                infinidysk::upgrade::source_report(&args[1..], progress).await?
            );
            return Ok(());
        }
        let home = app::home_from_env()?;
        let config = std::env::args()
            .nth(2)
            .map_or_else(|| home.clone(), std::path::PathBuf::from);
        let default_cache_dir = home.join("cache").display().to_string();
        eprintln!(
            "Reading the 1.x install in {}. A large install takes a few minutes; the report prints when done.",
            config.display()
        );
        let lines = infinidysk::upgrade::ReportProgress::default();
        let progress = |p| {
            if let Some(line) = lines.line(p, std::time::Instant::now()) {
                eprintln!("{line}");
            }
        };
        let report = infinidysk::upgrade::report(&config, &default_cache_dir, progress).await?;
        print!("{report}");
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("import-rollback") {
        let _stderr = tracing_subscriber::registry()
            .with(logs::filter(std::env::var("RUST_LOG").ok().as_deref()))
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .set_default();
        let args: Vec<String> = std::env::args().skip(2).collect();
        print!("{}", infinidysk::upgrade::source_rollback(&args).await?);
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        let listen = infinidysk::app::listen_from_env()?;
        match infinidysk::healthcheck::probe(listen).await {
            Ok(body) => println!("{body}"),
            // An expected answer, not a crash: one line, no backtrace.
            Err(error) => {
                eprintln!("unhealthy: {error:#}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("config") {
        if std::env::args().skip(2).ne(["validate"]) {
            eprintln!("usage: infinidysk config validate");
            std::process::exit(2);
        }
        match app::validate_deployment() {
            Ok(()) => println!("fresh-install configuration valid"),
            Err(error) => {
                eprintln!("invalid: {}", reason(&error));
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    // Checked before anything reads it, so a folder infinidysk cannot use stops with one line.
    let setting = match app::config_dir_from_env() {
        Ok(setting) => setting,
        Err(error) => {
            tracing_subscriber::fmt().init();
            let reason = format!("{error:#}");
            tracing::warn!(
                %reason,
                "cannot use INFINIDYSK_CONFIG_DIR; fix the setting or the folder's permissions, then restart"
            );
            std::process::exit(1);
        }
    };
    // Taken before anything reads the folder, so the selection, the logs and the database
    // are those the previous owner left once it exited. Held until `main` returns, after
    // `serve` has stopped the workers and unmounted.
    let home = app::home(setting.as_deref());
    let (_instance, start) = {
        // Logs only to stderr while waiting: the persisted logs belong to the owner.
        let _stderr = tracing_subscriber::registry()
            .with(logs::filter(std::env::var("RUST_LOG").ok().as_deref()))
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
            .set_default();
        let instance = own_config_folder(&home).await?;
        // An update in progress decides what this start is. Only the owner of the folder
        // may act on it.
        // Without the path of its own binary this process cannot tell whether an update
        // is about it.
        let start = exe.as_deref().map_or(Start::Serve(None), |exe| {
            swap::on_start(&home, exe, update::running())
        });
        let start = match start {
            Start::Exec(binary) => {
                let error = swap::start(&binary);
                tracing::warn!(
                    binary = %binary.display(),
                    reason = %error,
                    "an update is being undone, but its binary cannot be started; move the files of the .previous folder in the install folder back by hand, then start infinidysk"
                );
                std::process::exit(1);
            }
            Start::Broken => std::process::exit(1),
            start => start,
        };
        (instance, start)
    };
    // Declared after `_instance` and before `candidate`. Locals drop in reverse order, so on
    // every return and unwind the start of a new version is settled first, then the log
    // queue is closed, and only then may a waiting server take the config folder. A close
    // that ran out of time on a stalled log folder leaves the writer thread running: it may
    // write its queued lines after that, for as long as this process lives.
    let _logs = logs::CloseOnDrop;
    // The new version of an update, until it is ready: a start that ends early puts the
    // old version back.
    let (candidate, settled) = match start {
        Start::Candidate(guard) => (Some(guard), None),
        Start::Serve(settled) => (None, settled),
        Start::Exec(_) | Start::Broken => (None, None),
    };
    let boot = match Boot::from_env(setting.as_deref()) {
        Ok(boot) => boot,
        // A bad variable is a known failure: one line, no backtrace.
        Err(error) if is_bad_input(&error) => {
            tracing_subscriber::fmt().init();
            failed_start(candidate.as_ref(), &error);
            exit_on_bad_input(&error);
        }
        Err(error) => {
            // No logs are kept yet. Without this, the warning of a new version that
            // cannot go back, with the steps to take by hand, would reach no one.
            tracing_subscriber::fmt().init();
            failed_start(candidate.as_ref(), &error);
            return Err(error);
        }
    };
    let (capture, unkept) = match Capture::persisted(&boot.log_dir, (boot.uid, boot.gid)) {
        Ok(capture) => (capture, None),
        Err(error) => (Capture::MEMORY, Some(error)),
    };
    let filter = logs::filter(std::env::var("RUST_LOG").ok().as_deref());
    #[cfg(not(feature = "tokio-console"))]
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(capture)
        .init();
    #[cfg(feature = "tokio-console")]
    console::init(filter, capture);
    tracing::info!(dir = %boot.home.display(), "using the config folder");
    if infinidysk_allocator::SUPPORTED {
        tracing::info!(
            arena_max_applied = allocator.arena_max,
            mmap_threshold_applied = allocator.mmap_threshold,
            trim_threshold_applied = allocator.trim_threshold,
            "configured glibc allocator defaults"
        );
    }
    if let Some(marker) = &settled {
        swap::log_settled(marker);
    }
    if let Some(error) = unkept {
        tracing::warn!(
            dir = %boot.log_dir.display(),
            reason = %error,
            "logs are not kept across restarts: directory is not writable"
        );
    }
    let listener = match TcpListener::bind(boot.listen).await {
        Ok(listener) => listener,
        Err(error) => {
            let error = anyhow::Error::new(error).context(format!("listening on {}", boot.listen));
            failed_start(candidate.as_ref(), &error);
            return Err(error);
        }
    };
    let cancel = CancellationToken::new();
    let mut term = signal(SignalKind::terminate()).context("installing the SIGTERM handler")?;
    let stop = cancel.clone();
    let signalled = Arc::new(AtomicBool::new(false));
    let signal_seen = Arc::clone(&signalled);
    let stopped = candidate
        .as_ref()
        .map(|guard| Arc::clone(guard.candidate()));
    infinidysk_nntp::spawn_named("shutdown-signal", async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        tracing::info!("shutting down");
        signal_seen.store(true, Ordering::Relaxed);
        // A stop before the new version is ready is no failed start, even when startup
        // does not end in time: the start timer must not bring the old version back.
        if let Some(candidate) = stopped {
            candidate.excuse();
        }
        stop.cancel();
    });
    let ready = {
        let candidate = candidate
            .as_ref()
            .map(|guard| Arc::clone(guard.candidate()));
        move || {
            if let Some(candidate) = candidate {
                candidate.ready();
            }
        }
    };
    let served = app::serve_with_primary(
        listener,
        &boot,
        std::env::vars(),
        cancel,
        ready,
        Some(primary),
    )
    .await;
    let exit = match served {
        Ok(exit) => exit,
        // Invalid settings are a known failure: one line, no backtrace.
        Err(error)
            if matches!(
                error.downcast_ref::<infinidysk::config::Error>(),
                Some(
                    infinidysk::config::Error::Invalid { .. }
                        | infinidysk::config::Error::Input { .. }
                )
            ) =>
        {
            let reason = reason(&error);
            let message = "the settings are invalid; fix the saved setting or the INFINIDYSK variable named in the reason, then restart";
            // A stricter RUST_LOG must not hide why startup stopped.
            if tracing::enabled!(tracing::Level::WARN) {
                tracing::warn!(%reason, "{message}");
            } else {
                eprintln!("{message}: {reason}");
            }
            failed_start(candidate.as_ref(), &error);
            // `exit` runs no destructors: the queued lines, the warning above among them, are
            // written here, on a best effort.
            logs::close();
            std::process::exit(1);
        }
        Err(error) => {
            // A database server that is down is no fault of a new version.
            if error.downcast_ref::<app::DatabaseUnreachable>().is_some() {
                excuse(candidate.as_ref());
            } else {
                failed_start(candidate.as_ref(), &error);
            }
            return Err(error);
        }
    };
    // Serving ended in order. Before a new version was ready, that is a stop or a restart
    // someone asked for, not a failed start.
    excuse(candidate.as_ref());
    // The update swap and the restart below end the process without destructors. `close`
    // comes after the start of a new version is settled, so its wait cannot run into the
    // start timer. It writes the queued lines on a best effort (it waits about 1.1 s at
    // most). Every line logged from here on is in the log file before the call that logs it
    // returns; that call waits while the writer thread is still in a write.
    logs::close();
    if exit == Exit::Update {
        let exe = exe.context("finding the binary to update")?;
        let stopping = || signalled.load(Ordering::Relaxed);
        match swap::swap(&boot.home, &exe, update::running(), &stopping) {
            Swapped::Stop => return Ok(()),
            Swapped::Broken => std::process::exit(1),
            Swapped::Start(binary) => {
                let error = swap::start(&binary);
                // The binary could not be started at all: the old files go back, and the
                // marker keeps why.
                match swap::not_started(&boot.home, &exe, update::running(), &error) {
                    Start::Exec(old) => {
                        tracing::warn!(reason = %error, "cannot start the new version; starting this version again");
                        return Err(swap::start(&old))
                            .context("starting again after a failed update");
                    }
                    Start::Broken => std::process::exit(1),
                    Start::Serve(_) | Start::Candidate(_) => {}
                }
                return Err(error).context("starting after the update");
            }
        }
    }
    // A stop signal during a restart wins: the container is being stopped.
    if exit == Exit::Restart && !signalled.load(Ordering::Relaxed) {
        let exe = exe.context("finding the binary to restart")?;
        tracing::info!("starting again");
        let error = Command::new(exe).args(std::env::args_os().skip(1)).exec();
        return Err(error).context("restarting");
    }
    Ok(())
}

/// Startup of a new version ended in an error: the old version comes back. Returns when
/// this start is no new version, or when nothing can go back.
fn failed_start(candidate: Option<&Guard>, error: &anyhow::Error) {
    if let Some(guard) = candidate {
        let _ = guard
            .candidate()
            .failed(Failure::StartFailed, &format!("{error:#}"));
    }
}

/// This start of a new version ended for a reason that is not its fault.
fn excuse(candidate: Option<&Guard>) {
    if let Some(guard) = candidate {
        guard.candidate().excuse();
    }
}

/// A bad environment variable, which startup reports in one line.
fn is_bad_input(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref(),
        Some(infinidysk::config::Error::Input { .. })
    )
}

fn exit_on_bad_input(error: &anyhow::Error) -> ! {
    let reason = reason(error);
    tracing::warn!(%reason, "cannot use the environment; fix the variable named in the reason, then restart");
    std::process::exit(1);
}

/// Waits until no other infinidysk runs on `home`, then holds it. A lock file that cannot
/// be opened stops startup, because the owner may still be running. A missing folder or a
/// filesystem without file locks leaves the folder unlocked, with one warning.
async fn own_config_folder(home: &std::path::Path) -> anyhow::Result<Option<InstanceLock>> {
    match InstanceLock::try_acquire(home) {
        Ok(Attempt::Acquired(lock)) => Ok(Some(lock)),
        Ok(Attempt::Busy(busy)) => {
            tracing::warn!(
                path = %busy.path().display(),
                reason = "another infinidysk is using this config folder",
                "waiting for the other server to stop before starting; it may still be shutting down"
            );
            let lock = tokio::task::spawn_blocking(move || busy.wait())
                .await
                .context("waiting for the config folder")?
                .context("locking the config folder")?;
            tracing::info!("the other server stopped; starting");
            Ok(Some(lock))
        }
        Err(LockError::Open { source, .. })
            if source.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            tracing::warn!(
                dir = %home.display(),
                reason = %source,
                "cannot open infinidysk.lock in the config folder; give it to PUID/PGID while infinidysk is stopped, then restart"
            );
            std::process::exit(1);
        }
        // No server can own a folder that does not exist yet.
        Err(LockError::Open { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                dir = %home.display(),
                reason = %source,
                "cannot lock the config folder: it does not exist; a second server on it would not be stopped"
            );
            Ok(None)
        }
        Err(error @ LockError::Open { .. }) => {
            tracing::warn!(
                dir = %home.display(),
                reason = %error,
                "cannot open infinidysk.lock in the config folder; replace it with an empty file while infinidysk is stopped, then restart"
            );
            std::process::exit(1);
        }
        Err(error @ LockError::Lock { .. }) => {
            tracing::warn!(
                dir = %home.display(),
                reason = %error,
                "cannot lock the config folder; a second server on it would not be stopped"
            );
            Ok(None)
        }
    }
}

/// The error chain, led by the setting path when the message lacks it.
fn reason(error: &anyhow::Error) -> String {
    match error.downcast_ref::<infinidysk::config::Error>() {
        Some(infinidysk::config::Error::Invalid { path, .. }) => format!("{path}: {error:#}"),
        _ => format!("{error:#}"),
    }
}
