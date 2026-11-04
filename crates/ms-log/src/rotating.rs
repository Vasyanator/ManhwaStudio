/*
File: crates/ms-log/src/rotating.rs

Purpose:
The one owner of the rotating-log mechanics shared by every log file pair of this crate
(`last.log` / `previous.log`, `trace-last.log` / `trace-previous.log`,
`memory-last.log` / `memory-previous.log`): the per-process rotation and the background
line writer. Callers own their statics, file names, thread names and line formats.

Key items:
- `RotationNames`: the two file names of one pair plus the labels of its error texts.
- `rotate_pair`: remove `previous`, rename `last` -> `previous`, create an empty `last`.
- `spawn_line_writer` / `run_line_writer`: one named writer thread per pair that appends
  one line per channel message and flushes after each line.

Contract (best effort, deliberate): a log must never stop or slow the program it describes.
A writer that cannot open its file, or whose write fails, ends silently and every later
message is dropped; a failed flush is ignored. Only the rotation reports errors, so the
caller can say at startup that a file log is unavailable.
*/

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};

/// Names of one rotating pair inside the log directory, plus the words its error texts use.
pub(crate) struct RotationNames {
    /// The current run's file (`last.log`).
    pub(crate) last: &'static str,
    /// The previous run's file (`previous.log`).
    pub(crate) previous: &'static str,
    /// Names the directory in "failed to create {dir_label} '<dir>'".
    pub(crate) dir_label: &'static str,
    /// Names the file in "failed to remove previous {file_label}" / "failed to rotate {file_label}".
    pub(crate) file_label: &'static str,
}

/// Rotates one pair in `log_dir` (created if missing): removes `previous`, renames an existing
/// `last` to `previous` (contents kept), then creates an empty `last` and returns its path.
/// Without a `last` file no `previous` appears.
///
/// # Errors
/// A human-readable message naming the path when the directory cannot be created, the old
/// `previous` cannot be removed (a missing one is fine), the rename fails or `last` cannot be
/// created.
pub(crate) fn rotate_pair(log_dir: &Path, names: &RotationNames) -> Result<PathBuf, String> {
    fs::create_dir_all(log_dir).map_err(|err| format!("failed to create {} '{}': {err}", names.dir_label, log_dir.display()))?;
    let last_path = log_dir.join(names.last);
    let previous_path = log_dir.join(names.previous);

    match fs::remove_file(&previous_path) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!("failed to remove previous {} '{}': {err}", names.file_label, previous_path.display()));
        }
    }

    if last_path.is_file() {
        fs::rename(&last_path, &previous_path).map_err(|err| {
            format!("failed to rotate {} '{}' -> '{}': {err}", names.file_label, last_path.display(), previous_path.display())
        })?;
    }

    File::create(&last_path).map_err(|err| format!("failed to create '{}': {err}", last_path.display()))?;
    Ok(last_path)
}

/// Spawns the writer thread `thread_name` (through `ms_thread`: a Web Worker on wasm) that runs
/// `run_line_writer` on `last_path`, and returns the sender feeding it. The thread ends when
/// every sender is dropped.
///
/// # Errors
/// The OS error of the thread spawn; the caller words the message.
pub(crate) fn spawn_line_writer(last_path: PathBuf, thread_name: &str) -> io::Result<Sender<String>> {
    let (tx, rx) = mpsc::channel::<String>();
    ms_thread::Builder::new().name(thread_name.to_string()).spawn(move || run_line_writer(&last_path, &rx))?;
    Ok(tx)
}

/// Appends every message of `rx` to `path` followed by a newline, flushing after each one, until
/// the channel disconnects. Best effort (see the file header): an open or write failure ends the
/// writer silently, a flush failure is ignored.
pub(crate) fn run_line_writer(path: &Path, rx: &Receiver<String>) {
    let Ok(file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let mut writer = BufWriter::new(file);
    while let Ok(line) = rx.recv() {
        if writeln!(writer, "{line}").is_err() {
            break;
        }
        // Ignored by contract (file header): a failed flush keeps the line buffered and the next
        // write or flush retries it; a log must not stop the program it describes.
        let _ = writer.flush();
    }
}

/// Test helpers shared by the modules of this crate.
#[cfg(test)]
pub(crate) mod test_support {
    use std::fs;
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use web_time::{SystemTime, UNIX_EPOCH};

    /// Unique scratch directory under the system temp dir, removed on drop.
    pub(crate) struct TempDir(pub(crate) PathBuf);

    impl TempDir {
        /// A fresh, not yet created path; `tag` names the test in the directory name.
        pub(crate) fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            Self(std::env::temp_dir().join(format!("ms-log-test-{tag}-{}-{nanos}-{n}", std::process::id())))
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.0)
                && err.kind() != ErrorKind::NotFound
            {
                eprintln!("ms-log test: failed to remove '{}': {err}", self.0.display());
            }
        }
    }

    /// Reads a whole file, panicking with the path on failure (test-only).
    pub(crate) fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_else(|err| panic!("read '{}': {err}", path.display()))
    }
}
