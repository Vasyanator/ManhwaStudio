/*
File: crates/ms-log/src/rotating.rs

Purpose:
The one owner of the rotating-log mechanics shared by every log file pair of this crate
(`last.log` / `previous.log`, `trace-last.log` / `trace-previous.log`,
`memory-last.log` / `memory-previous.log`): the per-process rotation and the background
line writer, always on the files of the process's log slot (`log_slot`: slot 1 owns the
unsuffixed names, a second app process on the same directory gets `.2`). Callers own their
statics, base file names, thread names and line formats.

Key items:
- `RotationNames`: the two file names of one pair plus the labels of its error texts.
- `rotate_pair`: remove `previous`, rename `last` -> `previous`, create an empty `last`.
- `open_last_for_append`: the non-rotating open of `last` for a process that joins the
  current session's file instead of starting a new one (service run modes).
- `open_in_process_slot` / `PairOpen` / `open_pair`: the init path of every pair: take this
  process's log slot (`log_slot`), then rotate or append the pair's files of that slot (an
  append in a secondary slot rotates once its `last` exceeds `SECONDARY_APPEND_ROTATE_BYTES`).
- `spawn_line_writer` / `run_line_writer`: one named writer thread per pair that appends
  one line per channel message and flushes after each line.
- `report_to_stderr`: the one stderr line a failing writer leaves behind.

Contract (best effort, deliberate): a log must never stop or slow the program it describes.
A writer that cannot open its file, or whose write fails, ends and every later message is
dropped; a failed flush keeps the line buffered for the next write or flush. The FIRST such
failure of a writer is reported once on stderr (the file log itself is what failed), never
retried in a loop and never a panic. The rotation returns its errors, so the caller can say
at startup that a file log is unavailable.
*/

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Write};
use crate::log_slot::{self, LogFiles, slot_file_name};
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

/// Rotates the pair of log slot `slot` in `log_dir` (created if missing; file names per
/// `log_slot::slot_file_name`, so slot 1 is the unsuffixed pair): removes `previous`, renames an
/// existing `last` to `previous` (contents kept), then creates an empty `last` and returns its
/// path. Without a `last` file no `previous` appears. The caller must hold that slot
/// (`log_slot`), or another process's files may be rotated.
///
/// # Errors
/// A human-readable message naming the path when the directory cannot be created, the old
/// `previous` cannot be removed (a missing one is fine), the rename fails or `last` cannot be
/// created.
pub(crate) fn rotate_pair(log_dir: &Path, names: &RotationNames, slot: u32) -> Result<PathBuf, String> {
    fs::create_dir_all(log_dir).map_err(|err| format!("failed to create {} '{}': {err}", names.dir_label, log_dir.display()))?;
    let last_path = log_dir.join(slot_file_name(names.last, slot));
    let previous_path = log_dir.join(slot_file_name(names.previous, slot));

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

/// Prepares appending to the CURRENT `last` file of the pair of log slot `slot` in `log_dir`
/// without rotating it:
/// creates the directory if missing, opens `last` for appending (creating an empty one if
/// absent; existing contents are kept) to prove it is writable, and returns its path for
/// [`spawn_line_writer`]. `previous` is never touched.
///
/// # Errors
/// A human-readable message naming the path when the directory cannot be created or `last`
/// cannot be opened for appending.
pub(crate) fn open_last_for_append(log_dir: &Path, names: &RotationNames, slot: u32) -> Result<PathBuf, String> {
    fs::create_dir_all(log_dir).map_err(|err| format!("failed to create {} '{}': {err}", names.dir_label, log_dir.display()))?;
    let last_path = log_dir.join(slot_file_name(names.last, slot));
    // The probe handle is dropped at once; the writer thread opens its own in the same mode.
    OpenOptions::new().create(true).append(true).open(&last_path).map_err(|err| format!("failed to open '{}' for appending: {err}", last_path.display()))?;
    Ok(last_path)
}

/// How a process opens its pair: a new session rotates, a service run appends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PairOpen {
    /// [`rotate_pair`]: the previous run of this slot moves to `previous`.
    Rotate,
    /// [`open_last_for_append`]: join the current `last` of this slot, rotate nothing.
    Append,
}

/// Opens the pair `names` in THIS process's log slot of `log_dir`
/// (`log_slot::acquire_process_slot`, taken by the first open of any pair) as `how` says, and
/// returns the pair's paths in that slot (`last` is what the writer appends to).
///
/// # Errors
/// The slot acquisition's message (no free slot, a different directory than the process slot's,
/// an unlockable later slot), or the rotation's / append open's message.
pub(crate) fn open_in_process_slot(log_dir: &Path, names: &RotationNames, how: PairOpen) -> Result<LogFiles, String> {
    let slot = log_slot::acquire_process_slot(log_dir)?;
    let last = open_pair(slot.log_dir(), names, slot.index(), how)?;
    Ok(LogFiles { last, previous: slot.file_path(names.previous) })
}

/// Above this size an APPENDING process in a secondary slot (N > 1) rotates instead. Slot 1's
/// `last` is bounded by the main run, which nearly always takes slot 1 and always rotates; a
/// secondary slot may see only service runs for a long time, so its `last` would otherwise
/// grow without bound.
pub(crate) const SECONDARY_APPEND_ROTATE_BYTES: u64 = 4 * 1024 * 1024;

/// Opens the pair of `slot` in `log_dir` as `how` says, except that an append in a secondary
/// slot whose `last` exceeds [`SECONDARY_APPEND_ROTATE_BYTES`] rotates first (that file is an
/// older secondary run's, never a running session's: a running session holds its own slot).
///
/// # Errors
/// [`rotate_pair`]'s or [`open_last_for_append`]'s message.
pub(crate) fn open_pair(log_dir: &Path, names: &RotationNames, slot: u32, how: PairOpen) -> Result<PathBuf, String> {
    match how {
        PairOpen::Rotate => rotate_pair(log_dir, names, slot),
        PairOpen::Append if slot > 1 && last_exceeds(&log_dir.join(slot_file_name(names.last, slot)), SECONDARY_APPEND_ROTATE_BYTES) => rotate_pair(log_dir, names, slot),
        PairOpen::Append => open_last_for_append(log_dir, names, slot),
    }
}

/// Whether `path` is a file larger than `limit` bytes; a missing or unreadable one is not (the
/// append open then creates it or reports the error).
fn last_exceeds(path: &Path, limit: u64) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > limit)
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
/// writer, a flush failure does not; the first failure is reported once on stderr.
pub(crate) fn run_line_writer(path: &Path, rx: &Receiver<String>) {
    run_line_writer_reporting(path, rx, &mut report_to_stderr);
}

/// Writes `message` as one stderr line: the last channel left when a log file failed. A failed
/// stderr write is ignored on purpose, because there is nowhere further to report it, and
/// `eprintln!` is avoided since it panics when stderr is unwritable.
fn report_to_stderr(message: &str) {
    let mut stderr = io::stderr().lock();
    if writeln!(stderr, "{message}").is_err() {
        // Nothing to do: stderr was the last place a log failure could be reported.
    }
}

/// [`run_line_writer`] with the failure report injected (`report` is called at most once).
fn run_line_writer_reporting(path: &Path, rx: &Receiver<String>, report: &mut dyn FnMut(&str)) {
    match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => write_lines(BufWriter::new(file), path, rx, report),
        Err(err) => report(&format!("[ms-log] cannot open log file '{}': {err}; its messages of this session are dropped", path.display())),
    }
}

/// The writer loop over any `writer` (`path` only names it in the report). Ends on a write
/// failure or when `rx` disconnects; a flush failure keeps going, the buffered line is retried
/// by the next write or flush. `report` receives the first failure only.
fn write_lines(mut writer: impl Write, path: &Path, rx: &Receiver<String>, report: &mut dyn FnMut(&str)) {
    let mut reported = false;
    while let Ok(line) = rx.recv() {
        if let Err(err) = writeln!(writer, "{line}") {
            if !reported {
                report(&format!("[ms-log] writing log file '{}' failed: {err}; its later messages of this session are dropped", path.display()));
            }
            break;
        }
        if let Err(err) = writer.flush()
            && !reported
        {
            reported = true;
            report(&format!("[ms-log] flushing log file '{}' failed: {err}; its messages may be incomplete", path.display()));
        }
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

#[cfg(test)]
mod tests {
    use super::test_support::{TempDir, read};
    use super::*;

    /// A writer whose writes or flushes fail on demand.
    struct FailingWriter {
        fail_write: bool,
        fail_flush: bool,
        written: Vec<u8>,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail_write {
                return Err(io::Error::other("write refused"));
            }
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush { Err(io::Error::other("flush refused")) } else { Ok(()) }
        }
    }

    /// A channel already holding `lines`, its sender dropped so the writer loop ends.
    fn channel_with(lines: &[&str]) -> Receiver<String> {
        let (tx, rx) = mpsc::channel::<String>();
        for line in lines {
            tx.send((*line).to_string()).unwrap_or_else(|err| panic!("{err}"));
        }
        rx
    }

    /// An unopenable file (its directory is missing) is reported once, naming the path.
    #[test]
    fn open_failure_is_reported_once() {
        let tmp = TempDir::new("writer-open");
        let path = tmp.0.join("missing-dir").join("last.log");
        let rx = channel_with(&["alpha", "beta"]);
        let mut reports = Vec::new();
        run_line_writer_reporting(&path, &rx, &mut |msg: &str| reports.push(msg.to_string()));
        assert_eq!(reports.len(), 1);
        assert!(reports[0].contains("cannot open log file"), "{}", reports[0]);
        assert!(reports[0].contains("last.log"), "{}", reports[0]);
        assert!(!path.exists());
    }

    /// A failed write ends the writer with one report; the remaining messages are dropped.
    #[test]
    fn write_failure_ends_the_writer_with_one_report() {
        let rx = channel_with(&["alpha", "beta", "gamma"]);
        let mut reports = Vec::new();
        let writer = FailingWriter { fail_write: true, fail_flush: false, written: Vec::new() };
        write_lines(writer, Path::new("/home/u/ms/last.log"), &rx, &mut |msg: &str| reports.push(msg.to_string()));
        assert_eq!(reports.len(), 1);
        assert!(reports[0].contains("writing log file '/home/u/ms/last.log' failed"), "{}", reports[0]);
        // The writer stopped at the first message: the rest are still queued, never written.
        assert_eq!(rx.try_iter().count(), 2);
    }

    /// Failed flushes keep the writer going and are reported only once.
    #[test]
    fn flush_failures_keep_writing_and_report_once() {
        let rx = channel_with(&["alpha", "beta"]);
        let mut reports = Vec::new();
        let mut writer = FailingWriter { fail_write: false, fail_flush: true, written: Vec::new() };
        write_lines(&mut writer, Path::new("/home/u/ms/last.log"), &rx, &mut |msg: &str| reports.push(msg.to_string()));
        assert_eq!(reports.len(), 1);
        assert!(reports[0].contains("flushing log file"), "{}", reports[0]);
        assert_eq!(writer.written, b"alpha\nbeta\n");
    }

    /// The append open keeps both files of the pair as they are and creates a missing `last`.
    #[test]
    fn append_open_keeps_the_pair_untouched() {
        let tmp = TempDir::new("append-open");
        let names = RotationNames { last: "last.log", previous: "previous.log", dir_label: "log dir", file_label: "log" };
        let fresh = open_last_for_append(&tmp.0.join("nested"), &names, 1).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(read(&fresh), "");
        fs::write(tmp.0.join("previous.log"), "older run\n").unwrap_or_else(|err| panic!("{err}"));
        fs::write(tmp.0.join("last.log"), "running session\n").unwrap_or_else(|err| panic!("{err}"));
        let last = open_last_for_append(&tmp.0, &names, 1).unwrap_or_else(|err| panic!("{err}"));
        let rx = channel_with(&["service line"]);
        run_line_writer(&last, &rx);
        assert_eq!(read(&tmp.0.join("last.log")), "running session\nservice line\n");
        assert_eq!(read(&tmp.0.join("previous.log")), "older run\n");
    }

    /// A `last` that cannot be opened (a directory of that name) is an init error.
    #[test]
    fn append_open_reports_an_unopenable_last() {
        let tmp = TempDir::new("append-blocked");
        fs::create_dir_all(tmp.0.join("last.log")).unwrap_or_else(|err| panic!("{err}"));
        let names = RotationNames { last: "last.log", previous: "previous.log", dir_label: "log dir", file_label: "log" };
        let err = open_last_for_append(&tmp.0, &names, 1).err().unwrap_or_default();
        assert!(err.starts_with("failed to open '"), "{err}");
    }

    const SESSION: RotationNames = RotationNames { last: "last.log", previous: "previous.log", dir_label: "log dir", file_label: "log" };

    /// An append in a secondary slot rotates an oversized `last`; under the cap, or in slot 1,
    /// it appends.
    #[test]
    fn secondary_append_rotates_only_past_the_size_cap() {
        let tmp = TempDir::new("append-cap");
        fs::create_dir_all(&tmp.0).unwrap_or_else(|err| panic!("{err}"));
        let big = vec![b'x'; usize::try_from(SECONDARY_APPEND_ROTATE_BYTES + 1).unwrap_or(usize::MAX)];
        fs::write(tmp.0.join("last.2.log"), &big).unwrap_or_else(|err| panic!("{err}"));
        fs::write(tmp.0.join("last.3.log"), "small\n").unwrap_or_else(|err| panic!("{err}"));
        fs::write(tmp.0.join("last.log"), &big).unwrap_or_else(|err| panic!("{err}"));

        let rotated = open_pair(&tmp.0, &SESSION, 2, PairOpen::Append).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(read(&rotated), "");
        assert_eq!(fs::metadata(tmp.0.join("previous.2.log")).map(|m| m.len()).unwrap_or(0), SECONDARY_APPEND_ROTATE_BYTES + 1);

        open_pair(&tmp.0, &SESSION, 3, PairOpen::Append).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(read(&tmp.0.join("last.3.log")), "small\n");
        assert!(!tmp.0.join("previous.3.log").exists());

        open_pair(&tmp.0, &SESSION, 1, PairOpen::Append).unwrap_or_else(|err| panic!("{err}"));
        assert!(!tmp.0.join("previous.log").exists(), "slot 1 never rotates in append mode");
    }

    /// A healthy file reports nothing and gets one line per message.
    #[test]
    fn healthy_writer_reports_nothing() {
        let tmp = TempDir::new("writer-ok");
        let path = rotate_pair(&tmp.0, &RotationNames { last: "last.log", previous: "previous.log", dir_label: "log dir", file_label: "log" }, 1).unwrap_or_else(|err| panic!("{err}"));
        let rx = channel_with(&["alpha", "beta"]);
        let mut reports = Vec::new();
        run_line_writer_reporting(&path, &rx, &mut |msg: &str| reports.push(msg.to_string()));
        assert!(reports.is_empty(), "{reports:?}");
        assert_eq!(read(&path), "alpha\nbeta\n");
    }
}
