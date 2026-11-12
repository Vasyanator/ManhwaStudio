# Module: crates/ms-log

## Purpose
Standalone logging + tracing layer for ManhwaStudio, so that every crate (and the app)
can log without depending on the application crate.

## Architecture
Three independent public modules over one private mechanics module. All are configured with
an explicit log directory supplied by the caller; the crate never reads config or resolves
paths.

- Session logging (`runtime_log`) writes `last.log` (rotating the prior run to
  `previous.log`) through the `runtime-log-writer` thread.
- Tracing (`trace`) is opt-in (`init_trace(dir, enabled)`); when enabled it writes
  `trace-last.log` (rotating to `trace-previous.log`) via the `trace-writer` thread.
- The memory log (`memory_log`) writes `memory-last.log` (rotating to `memory-previous.log`)
  via the `memory-log-writer` thread. It is record-agnostic: callers hand it finished,
  possibly multi-line entries (the per-generation memory record is rendered by its consumer).
- `rotating` is the one owner of the shared mechanics: the per-process rotation of a pair and
  the background line writer fed over an mpsc channel. Each public module keeps its own
  statics, file names, thread name and line format.

## Files and submodules
- `src/lib.rs`: crate root; declares the modules; `#[macro_export]` puts
  `trace_log!` / `trace_scope!` at the crate root (`ms_log::trace_log!`).
- `src/rotating.rs`: `RotationNames`, `rotate_pair`, `open_last_for_append`, `spawn_line_writer` /
  `run_line_writer`;
  test-only `test_support` (unique temp dir, file read).
- `src/runtime_log.rs`: `init_session_logs` (rotating) / `init_session_logs_appending` (no
  rotation, for service runs), `log_info/warn/error/ai_backend`, panic hook.
- `src/trace.rs`: `init_trace`, `emit`, `trace_enabled`, `TraceSpan`, `cat::*`, macros.
- `src/memory_log.rs`: `init_memory_log`, `write_entry`.

## Contracts and invariants
- Dependencies stay minimal: `web-time` (wasm-safe clock) and `ms-thread` (writer
  threads, Web Workers on wasm); no dependency on the app crate or any other `ms-*` crate besides `ms-thread`.
- Callers pass the log directory in. The crate must not call into `config` or
  discover paths itself.
- Each `init_*` runs once per process (a second call is a no-op) and rotates its pair: remove
  `previous`, rename `last` -> `previous`, create an empty `last`. The exception is
  `init_session_logs_appending`, which appends to the current `last.log` and never rotates (the
  caller decides per run mode which one a process uses). Only the open (rotation or append) and
  the thread spawn return errors.
- Writing is best effort, deliberately: a message sent before init is dropped; a writer that
  cannot open its file or fails a write ends and later messages are dropped; a failed flush
  keeps the line buffered. A writer's FIRST such failure is reported once on stderr (no panic,
  no retry loop). A log must never stop or slow the program it describes.
- One message = one `writeln!` + flush on the writer thread, so a multi-line entry is never
  interleaved with another message of the same file.
- The `trace_log!` / `trace_scope!` macros use `$crate::trace::...`, so they resolve
  against `ms_log` regardless of the calling crate. Callers may re-export them
  (`pub use ms_log::{trace_log, trace_scope};`) to keep short call paths.

## Editing map
- To change rotation or the writer (for every pair at once), see `rotating.rs`.
- To change the session log line format, see `runtime_log.rs` (`push`).
- To add a trace category or change trace output, see `trace.rs` (`cat` + `emit`).
- To change the memory log files or writer thread, see `memory_log.rs`; what an entry says
  is its caller's (the memory-record consumer), never this crate's.
- The app opens the session and memory logs in `src/startup/mod.rs`
  (`init_startup_logging_best_effort`).
