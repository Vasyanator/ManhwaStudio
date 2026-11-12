/*
FILE OVERVIEW: crates/ms-log/src/trace.rs
Opt-in detailed execution tracing, gated behind the app's `--trace` CLI flag.

Main responsibilities:
- `init_trace`: when enabled, rotates `trace-last.log -> trace-previous.log` of this
  process's log slot (a second app process on the same directory writes `trace-last.2.log`,
  see `log_slot.rs`), creates a fresh `trace-last.log`, spawns an async writer thread
  (mirroring the design of `runtime_log.rs`) and flips the global enabled flag. When disabled
  it is a cheap no-op and tracing stays off.
- `init_trace_appending`: the same without the rotation, for service runs.
- `trace_log_files`: the paths of the pair this process writes.
- `trace_enabled`: inline atomic check; near-zero cost when tracing is off.
- `mod cat`: the set of trace categories (`&'static str`) used to tag events.
- `trace_log!` / `trace_scope!`: the two macros instrumenters call (see below).
- Line format `[<unix secs>.<micros>] [T<thread id> <name>] [<CAT>] <indent><message>` and the
  per-thread span depth (indented, visually-nested output) are owned here; the rotation and
  the `trace-writer` thread are `rotating.rs` (file I/O off the calling thread, best effort).

USAGE FOR INSTRUMENTERS
-----------------------
Both macros are `#[macro_export]` at the `ms_log` crate root; the app re-exports
them (`pub use ms_log::{trace_log, trace_scope};`) so call sites keep short paths:

    ms_log::trace_log!(ms_log::trace::cat::LAYER_MODEL, "add_node page={} uid={}", page, uid);
    // or, from the app after the re-export shim:
    crate::trace_log!(crate::trace::cat::LAYER_MODEL, "add_node page={} uid={}", page, uid);

    // RAII span: MUST be bound to a variable, otherwise it drops immediately and
    // the EXIT line is written with ~0µs.
    let _s = ms_log::trace_scope!(ms_log::trace::cat::RENDER, "render_text w={} h={}", w, h);

Tip: `use ms_log::trace::cat;` then `ms_log::trace_log!(cat::TYPING, "...")`.

Both macros check `trace_enabled()` BEFORE formatting their arguments, so when
`--trace` is not passed they cost a single relaxed atomic load and an early return
(the `trace_scope!` "guard" returned in that case does nothing on drop).

Categories (`crate::trace::cat::*`):
- LAYER_MODEL — layer/document model mutations (add/remove/reorder nodes, etc.).
- PS_EDITOR   — Photoshop-like editor operations and state changes.
- TYPING      — text input / typing pipeline.
- RENDER      — rendering passes (text-to-image, compositing, baking).
- SYNC        — synchronization between models / threads / views.
- INPUT       — raw user input events (mouse/keyboard/pointer).
- PERSIST     — persistence (load/save/serialize of documents & layer models).
- FRAME       — per-frame GUI loop markers.
- STARTUP     — application startup / initialization steps.
*/

use crate::log_slot::LogFiles;
use crate::rotating::{self, PairOpen, RotationNames};
use std::cell::Cell;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
use web_time::{Instant, SystemTime, UNIX_EPOCH};

/// The trace log pair; the error words match the texts this module always reported.
const TRACE_LOG: RotationNames = RotationNames { last: "trace-last.log", previous: "trace-previous.log", dir_label: "trace dir", file_label: "trace log" };

static TRACE_TX: OnceLock<Sender<String>> = OnceLock::new();
static TRACE_FILES: OnceLock<LogFiles> = OnceLock::new();
static TRACE_ENABLED: AtomicBool = AtomicBool::new(false);
static INIT_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    #[cfg_attr(target_os = "android", expect(clippy::missing_const_for_thread_local, reason = "clippy false positive on targets without native TLS: std's os-TLS thread_local wraps the const initializer in a plain init fn"))]
    static SPAN_DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Trace categories used to tag events. Stable `&'static str` identifiers.
/// `allow(dead_code)`: these are the public vocabulary for instrumenters; not
/// every category is referenced yet while instrumentation is being rolled out.
#[allow(dead_code)]
pub mod cat {
    pub const LAYER_MODEL: &str = "LAYER_MODEL";
    pub const PS_EDITOR: &str = "PS_EDITOR";
    pub const TYPING: &str = "TYPING";
    pub const RENDER: &str = "RENDER";
    pub const SYNC: &str = "SYNC";
    pub const INPUT: &str = "INPUT";
    pub const PERSIST: &str = "PERSIST";
    pub const FRAME: &str = "FRAME";
    pub const STARTUP: &str = "STARTUP";
}

/// Initialize tracing. When `enabled` is false this is a cheap no-op and tracing
/// stays disabled. When true: rotates the trace pair of this process's log slot
/// (`trace-last.log` -> `trace-previous.log`, or the `.N` pair of a second process, see
/// `log_slot`), spawns the writer thread and flips the global enabled flag. A second call
/// (of this or [`init_trace_appending`]) only re-enables the flag.
///
/// # Errors
/// No free log slot or the rotation failed (`rotating::open_in_process_slot`), or the writer
/// thread failed to spawn; tracing stays disabled.
pub fn init_trace(log_dir: &Path, enabled: bool) -> Result<(), String> {
    init_trace_with(log_dir, enabled, PairOpen::Rotate)
}

/// Like [`init_trace`], but APPENDS to the current `trace-last.log` of this process's slot
/// instead of rotating it: for a service run that is no session of its own (the same rule as
/// `runtime_log::init_session_logs_appending`).
///
/// # Errors
/// As [`init_trace`], with the append open instead of the rotation.
pub fn init_trace_appending(log_dir: &Path, enabled: bool) -> Result<(), String> {
    init_trace_with(log_dir, enabled, PairOpen::Append)
}

/// The paths of the trace pair this process writes, once tracing was initialized; else `None`.
#[must_use]
pub fn trace_log_files() -> Option<&'static LogFiles> {
    TRACE_FILES.get()
}

/// The shared once-per-process init of [`init_trace`] / [`init_trace_appending`].
fn init_trace_with(log_dir: &Path, enabled: bool, how: PairOpen) -> Result<(), String> {
    if !enabled {
        return Ok(());
    }

    let _guard = match INIT_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if TRACE_TX.get().is_some() {
        TRACE_ENABLED.store(true, Ordering::Relaxed);
        return Ok(());
    }

    let files = rotating::open_in_process_slot(log_dir, &TRACE_LOG, how)?;
    let tx = rotating::spawn_line_writer(files.last.clone(), "trace-writer").map_err(|err| format!("failed to spawn trace writer thread: {err}"))?;

    // Cannot fail: INIT_LOCK is held and TRACE_TX was checked empty above; TRACE_FILES is set
    // only here, under the same lock.
    let _ = TRACE_TX.set(tx);
    let _ = TRACE_FILES.set(files);
    TRACE_ENABLED.store(true, Ordering::Relaxed);
    Ok(())
}

/// Fast inline check of whether tracing is active. Cheap when disabled.
#[inline(always)]
pub fn trace_enabled() -> bool {
    TRACE_ENABLED.load(Ordering::Relaxed)
}

/// Internal: emit a fully-formatted trace event at the current span depth.
/// Should only be reached when tracing is enabled (macros gate on
/// `trace_enabled()` first), but it re-checks defensively.
#[doc(hidden)]
pub fn emit(category: &str, message: &str) {
    let Some(tx) = TRACE_TX.get() else {
        return;
    };
    let depth = SPAN_DEPTH.with(|d| d.get());
    let indent = "  ".repeat(depth);
    let thread = std::thread::current();
    let tid = format!("{:?}", thread.id());
    let tname = thread.name().unwrap_or("unnamed");
    let line = format!(
        "[{}] [T{tid} {tname}] [{category}] {indent}{message}",
        unix_timestamp_micros()
    );
    // Best effort: a writer that ended (unopenable file, failed write) drops the line.
    let _ = tx.send(line);
}

/// RAII guard returned by `trace_scope!`. On creation it logs `ENTER <name>` and
/// increments the per-thread depth; on drop it decrements depth and logs
/// `EXIT <name> (<duration>µs)`. The disabled variant carries no data and does
/// nothing on drop.
#[doc(hidden)]
#[allow(dead_code)] // consumed by `trace_scope!` once instrumenters add spans
pub struct TraceSpan {
    inner: Option<TraceSpanInner>,
}

#[allow(dead_code)]
struct TraceSpanInner {
    category: &'static str,
    name: String,
    start: Instant,
}

#[allow(dead_code)] // called by `trace_scope!` once instrumenters add spans
impl TraceSpan {
    #[inline]
    pub fn disabled() -> Self {
        TraceSpan { inner: None }
    }

    pub fn enter(category: &'static str, name: String) -> Self {
        emit(category, &format!("ENTER {name}"));
        SPAN_DEPTH.with(|d| d.set(d.get() + 1));
        TraceSpan {
            inner: Some(TraceSpanInner {
                category,
                name,
                start: Instant::now(),
            }),
        }
    }
}

impl Drop for TraceSpan {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            let micros = inner.start.elapsed().as_micros();
            SPAN_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
            emit(
                inner.category,
                &format!("EXIT {} ({}µs)", inner.name, micros),
            );
        }
    }
}

fn unix_timestamp_micros() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => format!("{}.{:06}", duration.as_secs(), duration.subsec_micros()),
        Err(_) => "0.000000".to_string(),
    }
}

/// Emit a flat trace event. Checks `trace_enabled()` BEFORE formatting args, so
/// it is near-free when tracing is disabled.
///
/// `crate::trace_log!(crate::trace::cat::RENDER, "blit x={} y={}", x, y);`
#[macro_export]
macro_rules! trace_log {
    ($cat:expr, $($arg:tt)*) => {{
        if $crate::trace::trace_enabled() {
            $crate::trace::emit($cat, &format!($($arg)*));
        }
    }};
}

/// Open a timed, nesting-aware RAII span. MUST be bound to a variable:
/// `let _s = crate::trace_scope!(crate::trace::cat::RENDER, "name n={}", n);`
/// When tracing is disabled it returns a no-op guard without formatting args.
#[macro_export]
macro_rules! trace_scope {
    ($cat:expr, $($arg:tt)*) => {{
        if $crate::trace::trace_enabled() {
            $crate::trace::TraceSpan::enter($cat, format!($($arg)*))
        } else {
            $crate::trace::TraceSpan::disabled()
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotating::test_support::{TempDir, read};
    use std::fs;
    use std::sync::mpsc;

    #[test]
    fn rotation_creates_dir_and_empty_last_without_previous() {
        let tmp = TempDir::new("trace-fresh");
        let dir = tmp.0.join("nested");
        rotating::rotate_pair(&dir, &TRACE_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(read(&dir.join("trace-last.log")), "");
        assert!(!dir.join("trace-previous.log").exists());
    }

    #[test]
    fn rotation_moves_last_to_previous_and_drops_old_previous() {
        let tmp = TempDir::new("trace-rotate");
        let dir = &tmp.0;
        fs::create_dir_all(dir).unwrap_or_else(|err| panic!("{err}"));
        fs::write(dir.join("trace-previous.log"), "oldest\n").unwrap_or_else(|err| panic!("{err}"));
        fs::write(dir.join("trace-last.log"), "run one\n").unwrap_or_else(|err| panic!("{err}"));
        rotating::rotate_pair(dir, &TRACE_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(read(&dir.join("trace-previous.log")), "run one\n");
        assert_eq!(read(&dir.join("trace-last.log")), "");
    }

    #[test]
    fn second_rotation_moves_first_run_lines_into_previous() {
        let tmp = TempDir::new("trace-twice");
        let dir = &tmp.0;
        rotating::rotate_pair(dir, &TRACE_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        fs::write(dir.join("trace-last.log"), "first run\n").unwrap_or_else(|err| panic!("{err}"));
        rotating::rotate_pair(dir, &TRACE_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(read(&dir.join("trace-previous.log")), "first run\n");
        assert_eq!(read(&dir.join("trace-last.log")), "");
    }

    #[test]
    fn rotation_reports_a_directory_that_cannot_be_created() {
        let tmp = TempDir::new("trace-blocked");
        fs::create_dir_all(&tmp.0).unwrap_or_else(|err| panic!("{err}"));
        let blocker = tmp.0.join("file");
        fs::write(&blocker, "x").unwrap_or_else(|err| panic!("{err}"));
        let err = rotating::rotate_pair(&blocker.join("dir"), &TRACE_LOG, 1).err().unwrap_or_default();
        assert!(err.starts_with("failed to create trace dir '"), "{err}");
    }

    #[test]
    fn writer_appends_one_line_per_message() {
        let tmp = TempDir::new("trace-writer");
        let dir = &tmp.0;
        rotating::rotate_pair(dir, &TRACE_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        let path = dir.join("trace-last.log");
        let (tx, rx) = mpsc::channel::<String>();
        for line in ["alpha", "beta"] {
            tx.send(line.to_string()).unwrap_or_else(|err| panic!("{err}"));
        }
        drop(tx);
        rotating::run_line_writer(&path, &rx);
        assert_eq!(read(&path), "alpha\nbeta\n");
    }
}
