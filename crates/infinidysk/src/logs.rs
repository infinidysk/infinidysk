//! Recent log events kept in memory for the UI, and in rotated files so they survive
//! restarts.

use std::collections::{HashMap, VecDeque};
use std::fmt::{Debug, Write as _};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Subscriber};
use tracing_appender::non_blocking::{ErrorCounter, NonBlocking, NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;
use utoipa::ToSchema;

/// Events kept; older ones drop off.
const CAPACITY: usize = 2000;
/// Events kept per task, apart from the rest so busy logs do not push them out.
const TASK_CAPACITY: usize = 1000;
/// A log file is rotated at this size.
const FILE_BYTES: u64 = 10_000_000;
/// Rotated files kept beside the current one.
const ROTATED: usize = 3;
const FILE_NAME: &str = "infinidysk.log";
const OWNERSHIP_TARGET: &str = "infinidysk::logs::ownership";
/// Lines waiting for the log file; a line that finds the queue full is dropped from the file.
/// It holds a burst of 1 600 lines per second for 10 s, such as a disk spin-up during a
/// provider outage. The empty queue costs about 0.5 MB; the queued lines come on top, about
/// 5 MB when it is full of 300-byte lines.
const QUEUE_LINES: usize = 16_384;
/// Least time between two notices that the log file is missing lines.
const NOTICE_MS: u64 = 10_000;

/// Every event the process logs, newest last.
pub static LOGS: Logs = Logs(Mutex::new(Rings {
    all: VecDeque::new(),
    tasks: None,
}));

/// Where log files go, once [`Capture::persisted`] ran.
static DIR: OnceLock<PathBuf> = OnceLock::new();

/// The log file sink, once [`Capture::persisted`] ran; [`close`] closes it.
static SINK: OnceLock<Arc<Sink>> = OnceLock::new();

/// Unix milliseconds this process started; marks which run logged an event.
static RUN: LazyLock<i64> = LazyLock::new(now_ms);

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Unix milliseconds this process started.
pub fn started_ms() -> i64 {
    *RUN
}

/// The FUSE library's request session. It warns on locally rejected notifications (such as
/// `ENOENT` for an already-evicted inode) and best-effort drop teardown on a busy mount.
const FUSE_SESSION: &str = "infinidysk_fuse::raw::session";

/// The log filter for a `RUST_LOG` value (`None` when unset): `info` when unset or invalid.
/// [`FUSE_SESSION`] stays at `error` unless a directive targets it; `EnvFilter` matches
/// targets by prefix, so `infinidysk_fuse=debug` does.
pub fn filter(rust_log: Option<&str>) -> EnvFilter {
    let quiet = format!("{FUSE_SESSION}=error");
    let fallback = || EnvFilter::new(format!("info,{quiet}"));
    let Some(value) = rust_log else {
        return fallback();
    };
    let targets_session = value.split(',').any(|directive| {
        directive
            .trim()
            .split(['[', '='])
            .next()
            .is_some_and(|target| !target.is_empty() && FUSE_SESSION.starts_with(target))
    });
    let value = if targets_session {
        value.to_owned()
    } else {
        format!("{value},{quiet}")
    };
    EnvFilter::try_new(value).unwrap_or_else(|_| fallback())
}

pub struct Logs(Mutex<Rings>);

struct Rings {
    all: VecDeque<Entry>,
    /// Events logged inside a span with a `task` field, per task.
    tasks: Option<HashMap<String, VecDeque<Entry>>>,
}

impl Rings {
    fn push(&mut self, entry: Entry) {
        if let Some(task) = &entry.task {
            let ring = self
                .tasks
                .get_or_insert_default()
                .entry(task.clone())
                .or_default();
            if ring.len() == TASK_CAPACITY {
                ring.pop_front();
            }
            ring.push_back(entry.clone());
        }
        if self.all.len() == CAPACITY {
            self.all.pop_front();
        }
        self.all.push_back(entry);
    }
}

#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct Entry {
    /// Unix milliseconds.
    pub time: i64,
    pub level: Level,
    /// Module that logged it.
    pub target: String,
    pub message: String,
    /// Structured fields as `key=value` pairs separated by spaces.
    pub fields: String,
    /// The task (a maintenance job id) it was logged for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// Unix milliseconds the logging process started; absent on older lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<i64>,
}

/// Most to least severe.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Logs {
    /// Kept events at `level` or more severe, of `task` only when given, oldest first.
    pub fn snapshot(&self, level: Level, task: Option<&str>) -> Vec<Entry> {
        let rings = self.lock();
        let ring = match task {
            Some(task) => rings.tasks.as_ref().and_then(|t| t.get(task)),
            None => Some(&rings.all),
        };
        let entries = ring
            .into_iter()
            .flatten()
            .filter(|e| e.level <= level)
            .cloned()
            .collect();
        drop(rings);
        entries
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Rings> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The [`Layer`] feeding [`LOGS`] and, when persisted, the log file.
pub struct Capture(Option<Arc<Sink>>);

/// The log file behind a bounded queue and one writer thread, `log-file`.
struct Sink {
    file: Arc<Mutex<LogFile>>,
    /// The writer thread's guard and the sender, while lines go through the queue.
    /// `None` once [`Sink::close`] ran: from then on a line is written before `on_event`
    /// returns. The guard is first, so it is dropped first.
    queue: RwLock<Option<(WorkerGuard, NonBlocking)>>,
    /// Lines a full or closed queue dropped since the sink opened.
    dropped: ErrorCounter,
    /// The dropped-line count the last notice gave.
    noticed: AtomicUsize,
    /// No notice before this moment, in ms since `opened`. The thread that holds it is the
    /// one that gives the next notice.
    notice_after: Mutex<u64>,
    /// The start of the monotonic clock `notice_after` counts on.
    opened: Instant,
}

/// The writer thread's end of the queue.
struct Queued(Arc<Mutex<LogFile>>);

impl io::Write for Queued {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .append(line);
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Stops the log file queue. Call it before the process ends without running destructors
/// (`exec`, `std::process::exit`).
///
/// The queued lines are written on a best effort: it waits for the writer thread for about
/// 1.1 s at most, and for stdout when upstream prints that the queue stayed full (see
/// `Sink::close`). The lines not written by then are lost when the process ends first. A
/// line logged after it returns is in the file before the call that logs it returns; that
/// call waits while the writer thread is still in a write. Does nothing before
/// [`Capture::persisted`] ran, and nothing the second time.
pub fn close() {
    if let Some(sink) = SINK.get() {
        sink.close();
    }
}

/// Calls [`close`] when dropped, so a return from the function that holds it, or a panic that
/// unwinds out of it, closes the log queue before the locals declared earlier are dropped.
pub struct CloseOnDrop;

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        close();
    }
}

impl Sink {
    /// Opens the log file in `dir` behind a queue of `lines`, and starts its writer thread.
    fn open(dir: &Path, owner: (u32, u32), lines: usize) -> io::Result<Arc<Self>> {
        let file = open(dir, owner)?;
        let bytes = file.metadata()?.len();
        let file = Arc::new(Mutex::new(LogFile {
            dir: dir.to_owned(),
            file,
            bytes,
            owner,
        }));
        let (sender, guard) = NonBlockingBuilder::default()
            .lossy(true)
            .buffered_lines_limit(lines)
            .thread_name("log-file")
            .finish(Queued(Arc::clone(&file)));
        Ok(Arc::new(Self {
            file,
            dropped: sender.error_counter(),
            queue: RwLock::new(Some((guard, sender))),
            noticed: AtomicUsize::new(0),
            notice_after: Mutex::new(0),
            opened: Instant::now(),
        }))
    }

    /// Serializes `entry` on this thread and queues it; a full queue drops it and counts it.
    /// After [`Sink::close`] it writes the line itself.
    fn write(&self, entry: &Entry) {
        let Ok(mut line) = serde_json::to_vec(entry) else {
            return;
        };
        line.push(b'\n');
        let queue = self.queue.read().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, sender)) = queue.as_ref() {
            // Never blocks: a lossy sender drops the line when the queue is full.
            let _ = sender.clone().write_all(&line);
        } else {
            drop(queue);
            self.file
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .append(&line);
        }
    }

    /// Drains and stops the queue; idempotent. Both halves go while the write lock is held,
    /// so no thread can queue a line behind the stop message, and the writer thread ends
    /// after the last queued line even when the guard could not send the stop message.
    ///
    /// `ponytail:` the guard waits at most 100 ms for a free slot and 1 s for the writer
    /// thread, fixed upstream. When a wait runs out, `close` returns while the writer thread
    /// still writes: direct writes share the file with it (every line whole, the order by
    /// `time`; a direct write waits for the write the writer thread is in), and the lines it
    /// has not written when the process ends are lost. When the 100 ms wait runs out (a full
    /// queue and one write over 100 ms), upstream also prints one raw line to stdout, whatever
    /// the log filter is, and `close` waits for that print when stdout blocks. Upgrade path:
    /// our own channel with a flush acknowledgement.
    fn close(&self) {
        let mut queue = self.queue.write().unwrap_or_else(PoisonError::into_inner);
        if let Some((guard, sender)) = queue.take() {
            // Upstream prints that line with `println!`, which panics when stdout is closed.
            // The panic must not end a stop or a restart, or abort an unwind. The panic hook
            // still prints the panic to stderr, with a backtrace when `RUST_BACKTRACE` is set.
            let _ = catch_unwind(AssertUnwindSafe(|| drop(guard)));
            drop(sender);
        }
        drop(queue);
    }

    /// A warning that the log file is missing lines, when the queue dropped lines since the
    /// last notice and the last notice is at least [`NOTICE_MS`] old.
    ///
    /// `dropped` is the total since the sink opened, and it includes notices a full queue
    /// dropped: upstream counts every failed send and does not say which. A dropped notice
    /// leaves the count above `noticed`, so the first event after [`NOTICE_MS`] makes one
    /// more; that one marks the gap in the file once the disk recovered, and its count is
    /// high by the notices dropped, at most one per [`NOTICE_MS`] of the outage. A process
    /// that stops before that event leaves the gap in the file unmarked.
    ///
    /// `ponytail:` a writer thread that hangs forever in one write never frees a slot, so the
    /// file never gets the notice; [`LOGS`] does. Upgrade path: export the count as a metric.
    fn notice(&self) -> Option<Entry> {
        if self.dropped.dropped_lines() <= self.noticed.load(Ordering::Relaxed) {
            return None;
        }
        // One thread at a time, and none waits: a thread that finds the lock taken leaves the
        // notice to its holder or to a later event. The count and the clock are read under
        // the lock, so a thread that was held gives no old count, and the interval moves only
        // when a notice goes out.
        let mut after = self.notice_after.try_lock().ok()?;
        let elapsed = || u64::try_from(self.opened.elapsed().as_millis()).unwrap_or(u64::MAX);
        let dropped = self.dropped.dropped_lines();
        if elapsed() < *after || dropped <= self.noticed.load(Ordering::Relaxed) {
            return None;
        }
        let notice = Entry {
            time: now_ms(),
            level: Level::Warn,
            target: module_path!().to_owned(),
            // The ring keeps only the newest events, so it may no longer have the dropped ones.
            message: "the log file is missing lines; the console output has every line, the \
                      Logs page only the newest"
                .to_owned(),
            fields: format!("dropped={dropped} reason=the log folder is too slow"),
            task: None,
            run: Some(*RUN),
        };
        // The interval counts from a moment after the notice got its time, so a thread that
        // was held here cannot let the next notice follow early. The clock is in whole ms.
        *after = elapsed().saturating_add(NOTICE_MS);
        self.noticed.store(dropped, Ordering::Relaxed);
        drop(after);
        Some(notice)
    }
}

struct LogFile {
    dir: PathBuf,
    file: File,
    bytes: u64,
    owner: (u32, u32),
}

impl Capture {
    /// Keeps events in memory only.
    pub const MEMORY: Self = Self(None);

    /// Loads the newest events earlier runs wrote to `dir`, then appends new ones there from
    /// a writer thread until [`close`].
    pub fn persisted(dir: &Path, owner: (u32, u32)) -> io::Result<Self> {
        let sink = Self::sink(dir, owner, QUEUE_LINES)?;
        let _ = SINK.set(Arc::clone(&sink));
        Ok(Self(Some(sink)))
    }

    /// [`Capture::persisted`] with a queue of `lines`, without making it the sink [`close`]
    /// closes.
    fn sink(dir: &Path, owner: (u32, u32), lines: usize) -> io::Result<Arc<Sink>> {
        LazyLock::force(&RUN);
        std::fs::create_dir_all(dir)?;
        own(dir, owner);
        for index in 1..=ROTATED {
            own(&rotated(dir, index), owner);
        }
        let _ = DIR.set(dir.to_owned());
        let mut history = load(dir);
        let sink = Sink::open(dir, owner, lines)?;
        {
            let mut logs = LOGS.lock();
            let mut rings = Rings {
                all: VecDeque::new(),
                tasks: None,
            };
            history.extend(logs.all.drain(..));
            for entry in history {
                rings.push(entry);
            }
            *logs = rings;
        }
        Ok(sink)
    }
}

impl LogFile {
    /// Appends one serialized line (JSON and `\n`), rotating first when it would pass
    /// [`FILE_BYTES`]. It runs on the `log-file` thread while the queue is open, and on the
    /// thread that logs after [`close`]; either way the line goes to the file unbuffered.
    fn append(&mut self, line: &[u8]) {
        if self.bytes > 0 && self.bytes + line.len() as u64 > FILE_BYTES {
            for n in (1..ROTATED).rev() {
                let _ = std::fs::rename(rotated(&self.dir, n), rotated(&self.dir, n + 1));
            }
            let _ = std::fs::rename(self.dir.join(FILE_NAME), rotated(&self.dir, 1));
            let Ok(file) = open(&self.dir, self.owner) else {
                return;
            };
            self.file = file;
            self.bytes = 0;
        }
        if self.file.write_all(line).is_ok() {
            self.bytes += line.len() as u64;
        }
    }
}

/// The newest events in the current and last rotated file, oldest first.
fn load(dir: &Path) -> VecDeque<Entry> {
    tail([rotated(dir, 1), dir.join(FILE_NAME)], CAPACITY, |_| true)
}

/// The last `limit` warnings and errors in every kept log file, oldest first; reads them
/// all, so call it off the async runtime.
pub fn warnings(limit: usize) -> Vec<Entry> {
    let Some(dir) = DIR.get() else {
        return Vec::new();
    };
    let files = (1..=ROTATED)
        .rev()
        .map(|n| rotated(dir, n))
        .chain([dir.join(FILE_NAME)]);
    tail(files, limit, |line| {
        line.contains(r#""level":"warn""#) || line.contains(r#""level":"error""#)
    })
    .into()
}

/// The last `limit` entries in `files` whose line passes `keep`.
fn tail(
    files: impl IntoIterator<Item = PathBuf>,
    limit: usize,
    keep: impl Fn(&str) -> bool,
) -> VecDeque<Entry> {
    let mut history = VecDeque::with_capacity(limit);
    for path in files {
        let Ok(file) = File::open(path) else {
            continue;
        };
        // A line cut short by a crash does not parse and is skipped.
        for entry in BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter(|line| keep(line))
            .filter_map(|line| serde_json::from_str(&line).ok())
        {
            if history.len() == limit {
                history.pop_front();
            }
            history.push_back(entry);
        }
    }
    history
}

fn open(dir: &Path, owner: (u32, u32)) -> io::Result<File> {
    let path = dir.join(FILE_NAME);
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    own(&path, owner);
    Ok(file)
}

fn own(path: &Path, (uid, gid): (u32, u32)) {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !metadata.file_type().is_symlink()
        && metadata.uid() == 0
        && (uid != 0 || metadata.gid() != gid)
        && let Err(error) = std::os::unix::fs::lchown(path, Some(uid), Some(gid))
    {
        tracing::debug!(target: OWNERSHIP_TARGET, path = %path.display(), reason = %error, "could not change log ownership");
    }
}

fn rotated(dir: &Path, n: usize) -> PathBuf {
    dir.join(format!("{FILE_NAME}.{n}"))
}

/// The `task` field of a span, kept in its extensions.
struct Task(String);

#[derive(Default)]
struct TaskField(Option<String>);

impl Visit for TaskField {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "task" {
            self.0 = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "task" {
            self.0 = Some(format!("{value:?}"));
        }
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Capture {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut task = TaskField::default();
        attrs.record(&mut task);
        if let (Some(task), Some(span)) = (task.0, ctx.span(id)) {
            span.extensions_mut().insert(Task(task));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut fields = Fields::default();
        event.record(&mut fields);
        let task = ctx.event_scope(event).and_then(|scope| {
            scope
                .into_iter()
                .find_map(|span| span.extensions().get::<Task>().map(|t| t.0.clone()))
        });
        let entry = Entry {
            time: now_ms(),
            level: match *meta.level() {
                tracing::Level::ERROR => Level::Error,
                tracing::Level::WARN => Level::Warn,
                tracing::Level::INFO => Level::Info,
                tracing::Level::DEBUG => Level::Debug,
                tracing::Level::TRACE => Level::Trace,
            },
            target: meta.target().to_owned(),
            message: fields.message,
            fields: fields.rest,
            task,
            run: Some(*RUN),
        };
        // `append` logs ownership diagnostics while it holds the file, on the writer thread or
        // after `close` on the thread that logs. They must never reach the sink: after `close`
        // that thread would wait for the file it holds.
        let sink = self
            .0
            .as_ref()
            .filter(|_| meta.target() != OWNERSHIP_TARGET);
        let notice = sink.and_then(|sink| {
            sink.write(&entry);
            let notice = sink.notice();
            if let Some(notice) = &notice {
                sink.write(notice);
            }
            notice
        });
        let mut rings = LOGS.lock();
        rings.push(entry);
        if let Some(notice) = notice {
            rings.push(notice);
        }
    }
}

#[derive(Default)]
struct Fields {
    message: String,
    rest: String,
}

impl Fields {
    fn sep(&mut self, field: &Field) {
        if !self.rest.is_empty() {
            self.rest.push(' ');
        }
        self.rest.push_str(field.name());
        self.rest.push('=');
    }
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            value.clone_into(&mut self.message);
        } else {
            self.sep(field);
            self.rest.push_str(value);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.sep(field);
            let _ = write!(self.rest, "{value:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use tracing::Dispatch;
    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;

    /// A log folder of its own, and a persisted sink with a queue of `lines` in it that
    /// [`close`] does not know, so tests that run at once do not close each other's sink.
    fn sink(name: &str, lines: usize) -> (PathBuf, Arc<Sink>, Dispatch) {
        let dir = std::env::temp_dir().join(format!("infinidysk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let metadata = dir.metadata().unwrap();
        let sink = Capture::sink(&dir, (metadata.uid(), metadata.gid()), lines).unwrap();
        let dispatch =
            Dispatch::new(tracing_subscriber::registry().with(Capture(Some(Arc::clone(&sink)))));
        (dir, sink, dispatch)
    }

    /// Runs `log` with `dispatch` on a new thread; whether it finished within 10 s.
    fn logged_beside(dispatch: &Dispatch, log: impl FnOnce() + Send + 'static) -> bool {
        let dispatch = dispatch.clone();
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            tracing::dispatcher::with_default(&dispatch, log);
            let _ = done.send(());
        });
        finished.recv_timeout(Duration::from_secs(10)).is_ok()
    }

    fn in_ring(message: &str) -> usize {
        LOGS.snapshot(Level::Trace, None)
            .iter()
            .filter(|e| e.message == message)
            .count()
    }

    /// The `n` field of every line in the log file with `message`, in file order.
    fn in_file(dir: &Path, message: &str) -> Vec<String> {
        tail([dir.join(FILE_NAME)], CAPACITY, |_| true)
            .into_iter()
            .filter(|e| e.message == message)
            .map(|e| e.fields)
            .collect()
    }

    #[test]
    fn a_blocked_log_file_does_not_hold_the_thread_that_logs() {
        const MESSAGE: &str = "blocked log file test";
        let (dir, sink, dispatch) = sink("log-blocked", QUEUE_LINES);
        let held = sink.file.lock().unwrap();
        let finished = logged_beside(&dispatch, || {
            for n in 0..10 {
                tracing::warn!(n, "{MESSAGE}");
            }
        });
        let ringed = in_ring(MESSAGE);
        drop(held);
        assert!(finished, "the thread that logs waited for the log file");
        assert_eq!(ringed, 10);
        sink.close();
        let expected: Vec<_> = (0..10).map(|n| format!("n={n}")).collect();
        assert_eq!(in_file(&dir, MESSAGE), expected);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_full_queue_drops_lines_and_says_so() {
        const MESSAGE: &str = "full queue test";
        let (dir, sink, dispatch) = sink("log-full", 2);
        let held = sink.file.lock().unwrap();
        let finished = logged_beside(&dispatch, || {
            for n in 0..10 {
                tracing::warn!(n, "{MESSAGE}");
            }
        });
        // No other test fills its queue, so every notice in the ring is this test's.
        let notices: Vec<_> = LOGS
            .snapshot(Level::Trace, None)
            .into_iter()
            .filter(|e| e.message.starts_with("the log file is missing lines"))
            .collect();
        drop(held);
        assert!(finished, "the thread that logs waited for the log file");
        assert!(sink.dropped.dropped_lines() > 0);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].level == Level::Warn);
        assert!(notices[0].fields.starts_with("dropped="));
        assert_eq!(notices[0].run, Some(*RUN));
        sink.close();
        assert!(in_file(&dir, MESSAGE).len() < 10);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn after_close_a_line_is_in_the_file_when_the_call_returns() {
        const MESSAGE: &str = "closed sink test";
        let (dir, sink, dispatch) = sink("log-closed", QUEUE_LINES);
        sink.close();
        sink.close();
        assert!(sink.queue.read().unwrap().is_none());
        tracing::dispatcher::with_default(&dispatch, || tracing::warn!(n = 0, "{MESSAGE}"));
        assert_eq!(in_file(&dir, MESSAGE), ["n=0"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn captures_message_and_fields() {
        let subscriber = tracing_subscriber::registry().with(Capture::MEMORY);
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(path = "/a b", count = 3, "capture test");
        });
        let entry = LOGS
            .snapshot(Level::Warn, None)
            .into_iter()
            .find(|e| e.message == "capture test")
            .expect("the event was just logged");
        assert_eq!(entry.fields, "path=/a b count=3");
    }

    #[test]
    fn rust_log_keeps_fuse_session_warnings_out_unless_it_targets_them() {
        let logged = |rust_log: Option<&str>, message: &str| {
            let subscriber = tracing_subscriber::registry()
                .with(filter(rust_log))
                .with(Capture::MEMORY);
            tracing::subscriber::with_default(subscriber, || {
                tracing::warn!(target: "infinidysk_fuse::raw::session", "{message}");
            });
            LOGS.snapshot(Level::Warn, None)
                .iter()
                .any(|e| e.message == message)
        };
        assert!(!logged(None, "fuse session: unset"));
        assert!(!logged(
            Some("info,infinidysk_mount=debug"),
            "fuse session: app only"
        ));
        assert!(logged(
            Some("info,infinidysk_fuse=warn"),
            "fuse session: named"
        ));
    }

    #[test]
    fn events_in_a_task_span_carry_the_task() {
        let subscriber = tracing_subscriber::registry().with(Capture::MEMORY);
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("maintenance", task = "capture-task");
            let _in = span.enter();
            tracing::info_span!("inner").in_scope(|| tracing::info!("in the task"));
        });
        let entries = LOGS.snapshot(Level::Info, Some("capture-task"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].message, "in the task");
        assert_eq!(entries[0].task.as_deref(), Some("capture-task"));
    }

    #[test]
    fn ownership_skips_symlinks_and_persistence_still_writes() {
        let dir = std::env::temp_dir().join(format!("infinidysk-log-links-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("untouched");
        std::fs::write(&target, "keep").unwrap();
        let before = target.metadata().unwrap();
        std::os::unix::fs::symlink(&target, rotated(&dir, 1)).unwrap();
        std::os::unix::fs::symlink(dir.join("absent"), rotated(&dir, 2)).unwrap();
        let capture = Capture::persisted(&dir, (1000, 1000)).unwrap();
        let after = target.metadata().unwrap();
        assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        let sink = Arc::clone(capture.0.as_ref().unwrap());
        sink.file.lock().unwrap().bytes = FILE_BYTES;
        let subscriber = tracing_subscriber::registry().with(capture);
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!("ownership repair must not stop persistence");
            tracing::debug!(target: OWNERSHIP_TARGET, "ownership diagnostic");
        });
        sink.close();
        let kept = load(&dir);
        assert!(
            kept.iter()
                .any(|entry| entry.message == "ownership repair must not stop persistence")
        );
        assert!(!kept.iter().any(|e| e.message == "ownership diagnostic"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn persisted_events_keep_ownership_across_rotation_and_restart() {
        let dir = std::env::temp_dir().join(format!("infinidysk-logs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let metadata = dir.metadata().unwrap();
        let owner = if metadata.uid() == 0 {
            (1000, 1000)
        } else {
            (metadata.uid(), metadata.gid())
        };
        std::fs::write(dir.join(FILE_NAME), "").unwrap();
        for index in 1..=ROTATED {
            std::fs::write(rotated(&dir, index), "").unwrap();
        }
        let capture = Capture::persisted(&dir, owner).unwrap();
        let sink = Arc::clone(capture.0.as_ref().unwrap());
        sink.file.lock().unwrap().bytes = FILE_BYTES;
        let subscriber = tracing_subscriber::registry().with(capture);
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!("before the restart");
        });
        sink.close();

        assert!(
            load(&dir)
                .iter()
                .any(|e| e.message == "before the restart" && e.run == Some(*RUN))
        );
        for path in [dir.clone(), dir.join(FILE_NAME)]
            .into_iter()
            .chain((1..=ROTATED).map(|index| rotated(&dir, index)))
        {
            let metadata = path.metadata().unwrap();
            assert_eq!((metadata.uid(), metadata.gid()), owner);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
