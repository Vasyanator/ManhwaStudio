/*
FILE OVERVIEW: src/runtime_log.rs
Session log writer with file rotation for desktop runtime diagnostics.

Main responsibilities:
- `init_session_logs`: rotates `last.log -> previous.log`, creates new `last.log`,
  starts the `runtime-log-writer` thread and installs the panic hook. The files are those of
  this process's log slot (`log_slot.rs`): a second app process on the same directory gets
  `last.2.log` / `previous.2.log` and never rotates the first one's pair.
- `init_session_logs_appending`: the same without the rotation, appending to the current
  `last.log` of the slot (a service run that must not end the previous session's log).
- `session_log_files`: the paths of the pair this process writes (for "save the log" UIs and
  the startup line naming them).
- `log_info` / `log_warn` / `log_error`: generic log entry points for Rust-side events.
- `log_ai_backend`: dedicated tag for lines coming from AI backend process manager/output.
- Line format `[<unix secs>.<millis>] [<LEVEL>] <message>` is owned here; the rotation and
  the writer thread are `rotating.rs` (file I/O off the calling thread, best effort).
*/

use crate::log_slot::LogFiles;
use crate::rotating::{self, PairOpen, RotationNames};
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
use web_time::{SystemTime, UNIX_EPOCH};

/// The session log pair; the error words match the texts this module always reported.
const SESSION_LOG: RotationNames = RotationNames { last: "last.log", previous: "previous.log", dir_label: "log dir", file_label: "log" };

static LOG_TX: OnceLock<Sender<String>> = OnceLock::new();
static SESSION_FILES: OnceLock<LogFiles> = OnceLock::new();
static INIT_LOCK: Mutex<()> = Mutex::new(());
static PANIC_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();

/// Opens the session log in `log_dir` once per process: rotates the pair of this process's log
/// slot (`log_slot`; slot 1 = `last.log` / `previous.log`, a second process `last.2.log` / ...,
/// taken here unless an earlier init of this crate took it), starts the writer
/// thread, installs the panic hook (logs `panic: ...` then chains the previous hook) and logs
/// "runtime logging started". A second call (of this or [`init_session_logs_appending`]) is a
/// no-op returning `Ok`.
///
/// # Errors
/// No free log slot, or the rotation's message (see `rotating::open_in_process_slot`), or a
/// failed writer-thread spawn; no file log exists afterwards and every `log_*` call is dropped.
pub fn init_session_logs(log_dir: &Path) -> Result<(), String> {
    init_once(log_dir, PairOpen::Rotate, "runtime logging started")
}

/// Like [`init_session_logs`], but APPENDS to the current `last.log` of this process's slot
/// (created if missing)
/// instead of rotating: `previous.log` and the lines already in `last.log` stay as they are.
/// For a process that is not a new session of its own (a service run), so it never pushes the
/// previous session's log out.
///
/// # Errors
/// No free log slot, the directory or `last.log` cannot be created / opened for appending
/// (`rotating::open_in_process_slot`), or the writer thread failed to spawn; every `log_*` call
/// is dropped afterwards.
pub fn init_session_logs_appending(log_dir: &Path) -> Result<(), String> {
    init_once(log_dir, PairOpen::Append, "runtime logging started (appending to the current session log, no rotation)")
}

/// The paths of the session pair this process writes (`last.log` / `previous.log` of its log
/// slot), once the session log was initialized; `None` before that or after a failed init.
/// A "save the log" UI should copy these, not the unsuffixed names: a second app process
/// writes `last.2.log`.
#[must_use]
pub fn session_log_files() -> Option<&'static LogFiles> {
    SESSION_FILES.get()
}

/// The shared once-per-process init: `how` opens the slot's `last.log` (rotation or append),
/// then the writer thread, the panic hook and the `started` line follow.
fn init_once(log_dir: &Path, how: PairOpen, started: &str) -> Result<(), String> {
    let _guard = match INIT_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if LOG_TX.get().is_some() {
        return Ok(());
    }

    let files = rotating::open_in_process_slot(log_dir, &SESSION_LOG, how)?;
    let tx = rotating::spawn_line_writer(files.last.clone(), "runtime-log-writer").map_err(|err| format!("failed to spawn runtime log thread: {err}"))?;

    // Cannot fail: INIT_LOCK is held and LOG_TX was checked empty above; SESSION_FILES is set
    // only here, under the same lock.
    let _ = LOG_TX.set(tx);
    let _ = SESSION_FILES.set(files);
    install_panic_hook_once();
    log_info(started);
    Ok(())
}

pub fn log_info(message: impl AsRef<str>) {
    push("INFO", message.as_ref());
}

pub fn log_warn(message: impl AsRef<str>) {
    push("WARN", message.as_ref());
}

pub fn log_error(message: impl AsRef<str>) {
    push("ERROR", message.as_ref());
}

pub fn log_ai_backend(message: impl AsRef<str>) {
    push("AI_BACKEND", message.as_ref());
}

fn install_panic_hook_once() {
    if PANIC_HOOK_INSTALLED.set(()).is_err() {
        return;
    }
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        log_error(format!("panic: {panic_info}"));
        previous_hook(panic_info);
    }));
}

fn push(level: &str, message: &str) {
    let line = format!("[{}] [{level}] {message}", unix_timestamp_millis());
    if let Some(tx) = LOG_TX.get() {
        // Best effort: a writer that ended (unopenable file, failed write) drops the line.
        let _ = tx.send(line);
    }
}

fn unix_timestamp_millis() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => format!("{}.{:03}", duration.as_secs(), duration.subsec_millis()),
        Err(_) => "0.000".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotating::test_support::{TempDir, read};
    use std::fs;
    use std::sync::mpsc;

    #[test]
    fn rotation_creates_dir_and_empty_last_without_previous() {
        let tmp = TempDir::new("session-fresh");
        let dir = tmp.0.join("nested");
        let last = rotating::rotate_pair(&dir, &SESSION_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(last, dir.join("last.log"));
        assert_eq!(read(&dir.join("last.log")), "");
        assert!(!dir.join("previous.log").exists());
    }

    #[test]
    fn rotation_moves_last_to_previous_and_drops_old_previous() {
        let tmp = TempDir::new("session-rotate");
        let dir = &tmp.0;
        fs::create_dir_all(dir).unwrap_or_else(|err| panic!("{err}"));
        fs::write(dir.join("previous.log"), "oldest\n").unwrap_or_else(|err| panic!("{err}"));
        fs::write(dir.join("last.log"), "run one\n").unwrap_or_else(|err| panic!("{err}"));
        rotating::rotate_pair(dir, &SESSION_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(read(&dir.join("previous.log")), "run one\n");
        assert_eq!(read(&dir.join("last.log")), "");
    }

    #[test]
    fn second_rotation_moves_first_run_lines_into_previous() {
        let tmp = TempDir::new("session-twice");
        let dir = &tmp.0;
        rotating::rotate_pair(dir, &SESSION_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        fs::write(dir.join("last.log"), "first run\n").unwrap_or_else(|err| panic!("{err}"));
        rotating::rotate_pair(dir, &SESSION_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(read(&dir.join("previous.log")), "first run\n");
        assert_eq!(read(&dir.join("last.log")), "");
    }

    #[test]
    fn rotation_reports_a_directory_that_cannot_be_created() {
        let tmp = TempDir::new("session-blocked");
        fs::create_dir_all(&tmp.0).unwrap_or_else(|err| panic!("{err}"));
        let blocker = tmp.0.join("file");
        fs::write(&blocker, "x").unwrap_or_else(|err| panic!("{err}"));
        let err = rotating::rotate_pair(&blocker.join("dir"), &SESSION_LOG, 1).err().unwrap_or_default();
        assert!(err.starts_with("failed to create log dir '"), "{err}");
    }

    #[test]
    fn writer_appends_one_line_per_message() {
        let tmp = TempDir::new("session-writer");
        let dir = &tmp.0;
        rotating::rotate_pair(dir, &SESSION_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        let path = dir.join("last.log");
        let (tx, rx) = mpsc::channel::<String>();
        for line in ["alpha", "beta"] {
            tx.send(line.to_string()).unwrap_or_else(|err| panic!("{err}"));
        }
        drop(tx);
        rotating::run_line_writer(&path, &rx);
        assert_eq!(read(&path), "alpha\nbeta\n");
    }
}
