/*
File: crates/ms-log/src/lib.rs

Purpose:
Crate root of `ms-log` — the standalone logging and tracing layer extracted from
the ManhwaStudio binary. It owns the runtime session log (`last.log`/`previous.log`),
the optional flat/nesting trace log (`trace-last.log`) and the per-generation memory log
(`memory-last.log`), and nothing else.

Main responsibilities:
- expose `runtime_log` (structured session logging), `trace` (opt-in trace events) and
  `memory_log` (record-agnostic memory entries); the private `rotating` module is the one
  owner of their rotation and writer threads;
- expose `log_slot`, the one owner of which files a process writes when several app
  processes share one log directory (an OS lock per slot; slot 1 = the unsuffixed names, a
  second process `last.2.log`, ...);
- export the `trace_log!` / `trace_scope!` macros at the crate root via `#[macro_export]`.

Contract:
- No dependency on the application crate or its config. Log directories are passed
  in by the caller (`init_session_logs(log_dir)` / `init_session_logs_appending(log_dir)`,
  `init_trace(log_dir, enabled)`,
  `init_memory_log(log_dir)`),
  so this crate never resolves paths on its own.
*/

#![warn(clippy::all)]

pub mod log_slot;
pub mod memory_log;
mod rotating;
pub mod runtime_log;
pub mod trace;
