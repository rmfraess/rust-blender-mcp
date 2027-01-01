//! Main-thread side: drains the job queue from a Blender timer (interactive)
//! or from a blocking loop (headless).

use crate::ops;
use crate::transport::{Job, JobKey, Shared};
use bmcp_proto::{BridgeMsg, FailKind, Failure, Op};
use crossbeam_channel::Receiver;
use pyo3::prelude::*;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub struct Runtime {
    pub shared: Arc<Shared>,
    pub rx: Receiver<Job>,
    pub timer: Option<Py<PyAny>>,
    pub info_path: std::path::PathBuf,
}

pub static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);
static MAIN_THREAD: AtomicU64 = AtomicU64::new(0);
static LAST_ACTIVITY: Mutex<Option<Instant>> = Mutex::new(None);

const HISTORY_LIMIT: usize = 50;
const ERROR_PREVIEW_CHARS: usize = 80;

struct HistoryEntry {
    started_unix: u64,
    op: &'static str,
    status: &'static str,
    duration_ms: u64,
    error: String,
}

static HISTORY: Mutex<VecDeque<HistoryEntry>> = Mutex::new(VecDeque::new());
static HISTORY_DIRTY: AtomicBool = AtomicBool::new(false);
static LAST_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

pub fn reset_ui_state() {
    LAST_CONNECTIONS.store(0, Ordering::Relaxed);
    HISTORY_DIRTY.store(false, Ordering::Relaxed);
}

fn preview_error(msg: &str) -> String {
    // A failed script reports what it printed after the traceback.
    let report = msg
        .split_once("\noutput before the error:")
        .map_or(msg, |(before, _)| before);
    let lines: Vec<&str> = report
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let line = if lines.first().is_some_and(|l| l.starts_with("Traceback (")) {
        lines
            .iter()
            .rev()
            .copied()
            .find(|l| {
                !l.starts_with("The scene was rolled back")
                    && !l.starts_with("Rollback was not possible")
            })
            .unwrap_or_else(|| lines.last().copied().unwrap_or(msg.trim()))
    } else {
        lines.first().copied().unwrap_or("")
    };
    if line.chars().count() > ERROR_PREVIEW_CHARS {
        let mut out: String = line.chars().take(ERROR_PREVIEW_CHARS - 1).collect();
        out.push('…');
        out
    } else {
        line.to_string()
    }
}

fn push_history(
    hist: &mut VecDeque<HistoryEntry>,
    started_unix: u64,
    op: &'static str,
    result: &Result<bmcp_proto::Reply, Failure>,
    elapsed: Duration,
) {
    let (status, error) = match result {
        Ok(_) => ("ok", String::new()),
        Err(f) => {
            let status = match f.kind {
                FailKind::Cancelled => "cancelled",
                FailKind::Denied => "denied",
                FailKind::Python | FailKind::Invalid | FailKind::Internal => "error",
            };
            (status, preview_error(&f.message))
        }
    };
    if hist.len() >= HISTORY_LIMIT {
        hist.pop_front();
    }
    hist.push_back(HistoryEntry {
        started_unix,
        op,
        status,
        duration_ms: elapsed.as_millis() as u64,
        error,
    });
}

fn record_history(
    started_unix: u64,
    op: &'static str,
    result: &Result<bmcp_proto::Reply, Failure>,
    elapsed: Duration,
) {
    push_history(&mut lock(&HISTORY), started_unix, op, result, elapsed);
    HISTORY_DIRTY.store(true, Ordering::Relaxed);
}

pub fn history() -> Vec<(u64, &'static str, &'static str, u64, String)> {
    lock(&HISTORY)
        .iter()
        .rev()
        .map(|e| {
            (
                e.started_unix,
                e.op,
                e.status,
                e.duration_ms,
                e.error.clone(),
            )
        })
        .collect()
}

pub fn clear_history() {
    lock(&HISTORY).clear();
    HISTORY_DIRTY.store(false, Ordering::Relaxed);
}

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn set_main_thread(id: u64) {
    MAIN_THREAD.store(id, Ordering::SeqCst);
}

pub fn handles() -> Option<(Arc<Shared>, Receiver<Job>)> {
    lock(&RUNTIME)
        .as_ref()
        .map(|r| (r.shared.clone(), r.rx.clone()))
}

/// Raises KeyboardInterrupt in the main thread at its next bytecode boundary.
/// Called from reader and watchdog threads.
pub fn raise_interrupt() {
    let tid = MAIN_THREAD.load(Ordering::SeqCst);
    if tid == 0 {
        return;
    }
    // SAFETY: the interpreter is attached for the whole closure. `tid` is the
    // id of the Blender main thread and the exception is a static type object,
    // which is what PyThreadState_SetAsyncExc expects; it only flags the thread.
    Python::attach(|_| unsafe {
        pyo3::ffi::PyThreadState_SetAsyncExc(
            tid as std::ffi::c_long,
            pyo3::ffi::PyExc_KeyboardInterrupt,
        );
    });
}

/// Drops an interrupt that was requested but not delivered before the job ended.
pub fn clear_interrupt(_py: Python<'_>) {
    let tid = MAIN_THREAD.load(Ordering::SeqCst);
    if tid != 0 {
        // SAFETY: `_py` proves the GIL is held; a null exception clears the pending
        // asynchronous exception of thread `tid`.
        unsafe {
            pyo3::ffi::PyThreadState_SetAsyncExc(tid as std::ffi::c_long, std::ptr::null_mut());
        }
    }
}

/// While it lives, no cancel or timeout is raised in the running job: a cancel
/// only sets the flag that `cancelled` reads. Covers the undo step of a finished
/// edit and the rollback of a failed one, which an exception would break.
pub struct Shield {
    shared: Option<Arc<Shared>>,
    /// A cancel came before the shield. An edit that finished regardless is to
    /// be rolled back; one that comes later is too late for it.
    pub cancelled: bool,
}

pub fn shield(py: Python<'_>) -> Shield {
    let shared = handles().map(|(shared, _)| shared);
    // An interrupt holds the jobs lock while it waits for the GIL, so the GIL
    // is released here; once the lock is ours that interrupt is delivered and
    // the next line drops it.
    let cancelled = shared
        .as_ref()
        .is_some_and(|s| py.detach(|| s.set_shield(true)));
    clear_interrupt(py);
    Shield { shared, cancelled }
}

impl Drop for Shield {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            Python::attach(|py| py.detach(|| shared.set_shield(false)));
        }
    }
}

pub struct Watchdog {
    done: crossbeam_channel::Sender<()>,
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        let _ = self.done.send(());
    }
}

/// Interrupts the job if it is still running after limit.
pub fn watchdog(job: &Job, limit: Duration) -> Option<Watchdog> {
    let (shared, _) = handles()?;
    let key = JobKey {
        conn: job.conn.id,
        id: job.id,
    };
    let (done, wait) = crossbeam_channel::bounded::<()>(1);
    std::thread::Builder::new()
        .name("bmcp-watchdog".into())
        .spawn(move || {
            if wait.recv_timeout(limit) == Err(crossbeam_channel::RecvTimeoutError::Timeout) {
                shared.interrupt(key, false);
            }
        })
        .ok()?;
    Some(Watchdog { done })
}

/// Blender only tracks unsaved changes while it has a window, so in
/// background mode the bridge keeps its own flag.
static DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_dirty(dirty: bool) {
    DIRTY.store(dirty, Ordering::SeqCst);
}

/// Scene revision: goes up by one each time a call through the bridge
/// changes the scene (and when a file is opened or started), never down.
/// Changes made by hand in Blender's interface are not counted.
static REVISION: AtomicU64 = AtomicU64::new(0);

pub fn revision() -> u64 {
    REVISION.load(Ordering::SeqCst)
}

/// Records that the scene changed: a new revision, and unsaved changes.
pub fn scene_changed() -> u64 {
    set_dirty(true);
    bump_revision()
}

/// A new revision without touching the unsaved flag (a file was loaded).
pub fn bump_revision() -> u64 {
    REVISION.fetch_add(1, Ordering::SeqCst) + 1
}

pub fn is_dirty(py: Python<'_>) -> bool {
    let bpy = match py.import("bpy") {
        Ok(b) => b,
        Err(_) => return false,
    };
    let background = bpy
        .getattr("app")
        .and_then(|a| a.getattr("background"))
        .and_then(|b| b.extract::<bool>())
        .unwrap_or(false);
    if background {
        DIRTY.load(Ordering::SeqCst)
    } else {
        bpy.getattr("data")
            .and_then(|d| d.getattr("is_dirty"))
            .and_then(|d| d.extract::<bool>())
            .unwrap_or(false)
    }
}

/// True when the client asked to cancel the job that is running now.
pub fn cancelled() -> bool {
    handles().is_some_and(|(shared, _)| shared.cancel.load(Ordering::SeqCst))
}

pub fn run_job(py: Python<'_>, shared: &Shared, job: Job) {
    let started_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let started = Instant::now();
    let op_name = job.op.name();
    let is_ping = matches!(job.op, Op::Ping);
    let key = JobKey {
        conn: job.conn.id,
        id: job.id,
    };
    let began = py.detach(|| shared.begin(key, &job.conn));
    let result = if !began {
        Err(Failure::new(
            FailKind::Cancelled,
            "cancelled before it started",
        ))
    } else {
        let outcome = if matches!(job.op, Op::Shutdown) && !shared.headless {
            Ok(Err(Failure::new(
                FailKind::Denied,
                "Only headless Blender can be shut down by the bridge.",
            )
            .into()))
        } else if job.conn.read_only && job.op.mutates() {
            Ok(Err(Failure::new(
                FailKind::Denied,
                format!(
                    "'{}' modifies the scene and the server is in read-only mode.",
                    job.op.name()
                ),
            )
            .into()))
        } else {
            crate::prof::begin(job.queued.elapsed().as_secs_f64() * 1000.0);
            let outcome = catch_unwind(AssertUnwindSafe(|| ops::dispatch(py, &job)));
            crate::prof::mark("rest");
            let timing = crate::prof::finish();
            outcome.map(|r| {
                r.map(|mut reply| {
                    if let Some(t) = timing {
                        reply.text.push_str(&format!("\n{t}\n"));
                    }
                    if let Some(serde_json::Value::Object(data)) = &mut reply.data {
                        data.entry("revision").or_insert(revision().into());
                    }
                    reply
                })
            })
        };
        py.detach(|| shared.finish());
        clear_interrupt(py);
        match outcome {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(e)) => {
                let mut failure = e.into_failure(py);
                // On the way its exception becomes an ordinary error: in an
                // operator, or in a text that says what failed. A refusal is none.
                if cancelled() && failure.kind != FailKind::Denied {
                    failure.kind = FailKind::Cancelled;
                }
                Err(failure)
            }
            Err(panic) => {
                let msg = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown panic".into());
                Err(Failure::new(
                    FailKind::Internal,
                    format!("bridge bug: {msg}"),
                ))
            }
        }
    };
    if result.is_ok() && matches!(job.op, Op::Shutdown) {
        shared.shutdown.store(true, Ordering::SeqCst);
    }
    if !is_ping {
        record_history(started_unix, op_name, &result, started.elapsed());
    }
    let conn = job.conn.clone();
    let id = job.id;
    // Large replies can block on the pipe: do not hold the GIL meanwhile.
    py.detach(move || conn.send(&BridgeMsg::Done { id, result }));
}

/// How long a tick waits for the next request after finishing one. A client
/// that works through a list of calls sends the next one well within this,
/// and so skips Blender's event loop (about 5 ms when idle, a full redraw
/// after a change) between calls.
const LINGER: Duration = Duration::from_millis(3);
/// Longest a tick keeps Blender's interface waiting before it lets it redraw.
const TICK_BUDGET: Duration = Duration::from_millis(80);

/// Timer body. Returns the delay until the next call.
pub fn tick(py: Python<'_>) -> Option<f64> {
    let (shared, rx) = handles()?;
    if shared.shutdown.load(Ordering::SeqCst) {
        return None;
    }
    let start = Instant::now();
    let mut ran = false;
    let mut next = rx.try_recv().ok();
    while let Some(job) = next.take() {
        run_job(py, &shared, job);
        ran = true;
        if shared.shutdown.load(Ordering::SeqCst) || start.elapsed() > TICK_BUDGET {
            break;
        }
        next = py.detach(|| rx.recv_timeout(LINGER)).ok();
    }
    let connections = shared.connections.load(Ordering::Relaxed);
    let connections_changed = LAST_CONNECTIONS.load(Ordering::Relaxed) != connections;
    if connections_changed {
        LAST_CONNECTIONS.store(connections, Ordering::Relaxed);
    }
    let history_changed = HISTORY_DIRTY.swap(false, Ordering::Relaxed);
    if connections_changed || history_changed {
        crate::ctx::redraw_ui_sidebar(py);
    }
    let mut last = lock(&LAST_ACTIVITY);
    if ran {
        *last = Some(Instant::now());
        return Some(0.0);
    }
    // Checking the queue costs microseconds, so stay responsive for as long
    // as a session plausibly lasts and only then let an idle Blender rest.
    let idle = last.map(|t| t.elapsed()).unwrap_or(Duration::MAX);
    Some(if idle < Duration::from_secs(600) {
        0.0
    } else {
        0.05
    })
}

/// Blocking loop for background mode, where timers never fire.
pub fn serve_forever(py: Python<'_>, exit_when_orphaned: bool) -> PyResult<()> {
    let Some((shared, rx)) = handles() else {
        return Ok(());
    };
    let started = Instant::now();
    loop {
        if shared.shutdown.load(Ordering::SeqCst) {
            break;
        }
        let job = py.detach(|| rx.recv_timeout(Duration::from_millis(200)));
        match job {
            Ok(job) => run_job(py, &shared, job),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                py.check_signals()?;
                if exit_when_orphaned && shared.connections.load(Ordering::SeqCst) == 0 {
                    let gone =
                        lock(&shared.last_disconnect).map(|t| t.elapsed() > Duration::from_secs(2));
                    let never = !shared.ever_connected.load(Ordering::SeqCst)
                        && started.elapsed() > Duration::from_secs(60);
                    if gone == Some(true) || never {
                        break;
                    }
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_records_newest_first_evicts_at_limit_and_maps_statuses() {
        let mut hist = VecDeque::new();
        let ok = Ok(bmcp_proto::Reply::text("ok"));
        let err = Err(Failure::new(FailKind::Invalid, "bad arg"));
        let cancelled = Err(Failure::new(FailKind::Cancelled, "stopped"));
        let denied = Err(Failure::new(FailKind::Denied, "blocked"));

        push_history(&mut hist, 100, "scene", &ok, Duration::from_millis(1));
        for i in 0..HISTORY_LIMIT {
            push_history(
                &mut hist,
                200 + i as u64,
                "object",
                &err,
                Duration::from_millis(2),
            );
        }
        push_history(&mut hist, 300, "exec", &cancelled, Duration::from_millis(3));
        push_history(&mut hist, 400, "exec", &denied, Duration::from_millis(4));

        assert_eq!(hist.len(), HISTORY_LIMIT);
        let newest: Vec<_> = hist
            .iter()
            .rev()
            .take(3)
            .map(|e| (e.started_unix, e.op, e.status, e.error.as_str()))
            .collect();
        assert_eq!(
            newest,
            [
                (400, "exec", "denied", "blocked"),
                (300, "exec", "cancelled", "stopped"),
                (
                    200 + (HISTORY_LIMIT - 1) as u64,
                    "object",
                    "error",
                    "bad arg"
                ),
            ]
        );
    }

    #[test]
    fn error_preview_extracts_traceback_exception_line() {
        let tb = "Traceback (most recent call last):\n  File \"<mcp:1>\", line 1, in <module>\n    raise RuntimeError('boom')\nRuntimeError: boom\nThe scene was rolled back.";
        assert_eq!(preview_error(tb), "RuntimeError: boom");
        let printed = tb.replace(
            "boom\nThe scene",
            "boom\noutput before the error:\nstep 1\nThe scene",
        );
        assert_eq!(preview_error(&printed), "RuntimeError: boom");
        assert_eq!(
            preview_error("Invalid arguments: missing name\nMore detail"),
            "Invalid arguments: missing name"
        );
    }

    #[test]
    fn error_preview_clips_long_utf8_safely() {
        let msg = "α".repeat(ERROR_PREVIEW_CHARS + 10);
        let clipped = preview_error(&msg);
        assert_eq!(clipped.chars().count(), ERROR_PREVIEW_CHARS);
        assert!(clipped.ends_with('…'));
    }
}
