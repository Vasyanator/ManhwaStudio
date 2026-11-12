/*
File: crates/ms-log/src/memory_log.rs

Purpose:
The per-generation memory log file pair `memory-last.log` / `memory-previous.log`, rotated
once per process beside the session log and written by the `memory-log-writer` thread. The
files are those of this process's log slot (`log_slot.rs`; a second app process on the same
directory writes `memory-last.2.log`).

Key items:
- `init_memory_log`: rotate the pair and start the writer (once per process).
- `memory_log_files`: the paths of the pair this process writes.
- `write_entry`: append one caller-formatted entry verbatim plus a newline.

Contract: record-agnostic. This module knows nothing about what an entry says (the memory
record, its rendering and severity live with the caller); an entry may span several lines and
is written as one unit, never interleaved with another entry. Best effort like
`runtime_log`: entries before init, after a writer failure or from a failed init are dropped.
*/

use crate::log_slot::LogFiles;
use crate::rotating::{self, PairOpen, RotationNames};
use std::path::Path;
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};

/// The memory log pair.
const MEMORY_LOG: RotationNames = RotationNames { last: "memory-last.log", previous: "memory-previous.log", dir_label: "memory log dir", file_label: "memory log" };

static MEMORY_TX: OnceLock<Sender<String>> = OnceLock::new();
static MEMORY_FILES: OnceLock<LogFiles> = OnceLock::new();
static INIT_LOCK: Mutex<()> = Mutex::new(());

/// Opens the memory log in `log_dir` once per process: rotates `memory-last.log` ->
/// `memory-previous.log` of this process's log slot (`log_slot`), creates an empty `memory-last.log` and starts the
/// `memory-log-writer` thread. A second call is a no-op returning `Ok`.
///
/// # Errors
/// No free log slot, the rotation's message (directory, removal, rename or creation failure,
/// naming the path) or a failed writer-thread spawn; every `write_entry` is then dropped.
pub fn init_memory_log(log_dir: &Path) -> Result<(), String> {
    let _guard = match INIT_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if MEMORY_TX.get().is_some() {
        return Ok(());
    }

    let files = rotating::open_in_process_slot(log_dir, &MEMORY_LOG, PairOpen::Rotate)?;
    let tx = rotating::spawn_line_writer(files.last.clone(), "memory-log-writer").map_err(|err| format!("failed to spawn memory log thread: {err}"))?;

    // Cannot fail: INIT_LOCK is held and MEMORY_TX was checked empty above; MEMORY_FILES is set
    // only here, under the same lock.
    let _ = MEMORY_TX.set(tx);
    let _ = MEMORY_FILES.set(files);
    Ok(())
}

/// The paths of the memory pair this process writes, once the memory log was initialized;
/// else `None`.
#[must_use]
pub fn memory_log_files() -> Option<&'static LogFiles> {
    MEMORY_FILES.get()
}

/// Appends `entry` verbatim followed by a newline to `memory-last.log`, off the calling thread.
/// Best effort, the same contract as `runtime_log::log_info`: dropped silently when the log was
/// not initialized or its writer ended (unopenable file, failed write). Never blocks on I/O.
pub fn write_entry(entry: &str) {
    if let Some(tx) = MEMORY_TX.get() {
        // Best effort by contract: a writer that ended drops the entry.
        let _ = tx.send(entry.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotating::test_support::{TempDir, read};
    use std::fs;
    use std::sync::mpsc;

    #[test]
    fn rotation_uses_the_memory_pair_names() {
        let tmp = TempDir::new("memory-rotate");
        let dir = &tmp.0;
        fs::create_dir_all(dir).unwrap_or_else(|err| panic!("{err}"));
        fs::write(dir.join("memory-last.log"), "entry of run one\n").unwrap_or_else(|err| panic!("{err}"));
        fs::write(dir.join("last.log"), "session\n").unwrap_or_else(|err| panic!("{err}"));
        let last = rotating::rotate_pair(dir, &MEMORY_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(last, dir.join("memory-last.log"));
        assert_eq!(read(&dir.join("memory-previous.log")), "entry of run one\n");
        assert_eq!(read(&last), "");
        // The session pair is someone else's: untouched.
        assert_eq!(read(&dir.join("last.log")), "session\n");
        assert!(!dir.join("previous.log").exists());
    }

    #[test]
    fn rotation_error_names_the_memory_log() {
        let tmp = TempDir::new("memory-blocked");
        fs::create_dir_all(&tmp.0).unwrap_or_else(|err| panic!("{err}"));
        let blocker = tmp.0.join("file");
        fs::write(&blocker, "x").unwrap_or_else(|err| panic!("{err}"));
        let err = rotating::rotate_pair(&blocker.join("dir"), &MEMORY_LOG, 1).err().unwrap_or_default();
        assert!(err.starts_with("failed to create memory log dir '"), "{err}");
    }

    #[test]
    fn multi_line_entries_are_written_verbatim_with_one_trailing_newline() {
        let tmp = TempDir::new("memory-writer");
        let last = rotating::rotate_pair(&tmp.0, &MEMORY_LOG, 1).unwrap_or_else(|err| panic!("{err}"));
        let (tx, rx) = mpsc::channel::<String>();
        for entry in ["[1] [ERROR] header\n  device: under\n{\"schema\":1}", "[2] [INFO] next"] {
            tx.send(entry.to_string()).unwrap_or_else(|err| panic!("{err}"));
        }
        drop(tx);
        rotating::run_line_writer(&last, &rx);
        assert_eq!(read(&last), "[1] [ERROR] header\n  device: under\n{\"schema\":1}\n[2] [INFO] next\n");
    }
}
