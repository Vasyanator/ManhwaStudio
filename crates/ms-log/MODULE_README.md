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
- `log_slot` decides WHICH files a process writes when several app processes share one log
  directory: each process takes one slot, an exclusive OS lock (std `File::try_lock`) on
  `log-instance.lock` (slot 1) / `log-instance.N.lock`, held until the process ends (crash
  included, so nothing goes stale). Slot 1 owns the unsuffixed names, slot N `last.N.log`,
  `trace-last.N.log`, `memory-last.N.log` and their `previous` files. The first `init_*` of
  the process takes the slot; all pairs of the process share it.
- `rotating` is the one owner of the shared mechanics: the per-process rotation of a pair and
  the background line writer fed over an mpsc channel. Each public module keeps its own
  statics, file names, thread name and line format.

## Files and submodules
- `src/lib.rs`: crate root; declares the modules; `#[macro_export]` puts
  `trace_log!` / `trace_scope!` at the crate root (`ms_log::trace_log!`).
- `src/log_slot.rs`: `LogSlot` (`acquire`, `index`, `file_path`, `lock_warning`),
  `acquire_waiting_for_main`, `slot_file_name`, `MAX_LOG_SLOTS`, `LogFiles`, the process
  slot (`acquire_process_slot`, `acquire_process_slot_waiting_for_main`, `process_slot`).
- `src/rotating.rs`: `RotationNames`, `rotate_pair`, `open_last_for_append`,
  `open_in_process_slot` / `PairOpen` / `open_pair`, `spawn_line_writer` /
  `run_line_writer`;
  test-only `test_support` (unique temp dir, file read).
- `src/runtime_log.rs`: `init_session_logs` (rotating) / `init_session_logs_appending` (no
  rotation, for service runs), `session_log_files`, `log_info/warn/error/ai_backend`, panic hook.
- `src/trace.rs`: `init_trace` / `init_trace_appending`, `trace_log_files`, `emit`,
  `trace_enabled`, `TraceSpan`, `cat::*`, macros.
- `src/memory_log.rs`: `init_memory_log`, `memory_log_files`, `write_entry`.

## Contracts and invariants
- Dependencies stay minimal: `web-time` (wasm-safe clock) and `ms-thread` (writer
  threads, Web Workers on wasm); no dependency on the app crate or any other `ms-*` crate besides `ms-thread`.
- Callers pass the log directory in. The crate must not call into `config` or
  discover paths itself.
- Each `init_*` runs once per process (a second call is a no-op) and rotates its pair IN THE
  PROCESS'S SLOT: remove `previous`, rename `last` -> `previous`, create an empty `last`. The
  exceptions are `init_session_logs_appending` / `init_trace_appending`, which append to the
  slot's current `last` file and never rotate (the caller decides per run mode which one a
  process uses). Only the slot acquisition, the open (rotation or append) and the thread spawn
  return errors.
- A process never touches another slot's files. Detection is race-free (the lock is the
  decision) and works on Windows (`LockFileEx`) as on unix (`flock`). Lock files are never
  deleted (an unlink racing an open would give two holders one slot). Limits: at most
  `MAX_LOG_SLOTS` (8) slots — past them the init fails and the process has no file logs; a
  process logs into one directory (a different `log_dir` after the first init is an error);
  if slot 1 cannot be locked for a reason other than another holder (no file locks on that
  file system), it is used UNLOCKED with `LogSlot::lock_warning` set, which the app logs as a
  WARN (old behaviour: two such processes rotate each other's logs).
- "previous" means the previous run IN THE SAME SLOT: a run that overlapped another process
  leaves its log in `last.N.log` / `previous.N.log`, never in `previous.log`. A process that
  continues the same session in a new process (unix `--continue-update`, spawned while the old
  process exits) takes its slot through `acquire_process_slot_waiting_for_main`, which waits a
  bounded time for slot 1 before falling back to the next free one.
- Appending never rotates slot 1 (the main run rotates it). An append in a secondary slot
  rotates first when that slot's `last` exceeds `rotating::SECONDARY_APPEND_ROTATE_BYTES`
  (4 MiB): such a slot may see only service runs for a long time.
- Code that shows or copies "the log" must take the process's own paths
  (`runtime_log::session_log_files`, `memory_log::memory_log_files`, `trace::trace_log_files`),
  never the unsuffixed names.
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
- To change slot detection, the suffix rule or the slot cap, see `log_slot.rs`.
- To change the session log line format, see `runtime_log.rs` (`push`).
- To add a trace category or change trace output, see `trace.rs` (`cat` + `emit`).
- To change the memory log files or writer thread, see `memory_log.rs`; what an entry says
  is its caller's (the memory-record consumer), never this crate's.
- The app opens the session and memory logs in `src/startup/mod.rs`
  (`init_startup_logging_best_effort`) and the trace log in `init_minimal` there.
