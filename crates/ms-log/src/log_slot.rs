/*
File: crates/ms-log/src/log_slot.rs

Purpose:
The one owner of "which log files belong to THIS process" when several app processes share one
log directory. Every process takes one log slot, an exclusive OS file lock on a per-slot lock
file in the log directory, held for the whole process lifetime. Slot 1 owns the unsuffixed
names (`last.log`, `trace-last.log`, `memory-last.log`, their `previous` files); slot N > 1 owns
the same names with `.N` before the extension (`last.2.log`, `previous.2.log`, ...). A process
rotates or appends only the files of its own slot, so a second process never rotates the first
one's logs. Consequently "previous" means the previous run IN THE SAME SLOT: a run that
overlapped another one leaves its log in `last.N.log` / `previous.N.log`, not in
`previous.log`. A process continuing the same session in a new process (the unix
`--continue-update`) waits a bounded time for slot 1 (`acquire_waiting_for_main`) so that
case does not land in slot 2.

Key items:
- `MAX_LOG_SLOTS`: the slot cap; past it the file logs of the process are unavailable.
- `LogSlot`: a held slot (index, directory, lock handle); `LogSlot::acquire` takes the first
  free one, `LogSlot::acquire_waiting_for_main` first waits a bounded time for slot 1;
  `file_name` / `file_path` map a base name onto the slot.
- `slot_file_name`: the pure suffix rule.
- `LogFiles`: the paths of one opened pair, reported by each log module.
- `acquire_process_slot` / `acquire_process_slot_waiting_for_main` / `process_slot`: the
  process-global slot every `init_*` of this crate
  shares (acquired by the first init, kept until the process exits).

Implementation notes:
- The lock is std's `File::try_lock` (`flock(LOCK_EX | LOCK_NB)` on unix, `LockFileEx` with
  `LOCKFILE_FAIL_IMMEDIATELY` on Windows). The OS releases it when the process ends, crash
  included, so nothing goes stale (unlike a PID file). Both conflict between two handles of the
  same process too, which is what lets the tests simulate two processes.
- Lock files are never deleted: removing one while another process opens it would give the two
  processes two different files and both would "own" the slot (unix unlink semantics).
- The lock file stays empty; nothing reads or writes it (a Windows byte-range lock would refuse
  such I/O from another process anyway).
*/

use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use web_time::Instant;

/// The most log slots one log directory offers. Eight concurrent app processes on one data
/// directory is far beyond any real use (the main window plus a few service runs); a process
/// that finds all of them held runs without file logs and says so on stderr.
pub const MAX_LOG_SLOTS: u32 = 8;

/// How often [`LogSlot::acquire_waiting_for_main`] retries slot 1.
pub const MAIN_SLOT_POLL: Duration = Duration::from_millis(100);

/// Base name of the per-slot lock file; slot N > 1 uses `log-instance.N.lock`.
const LOCK_FILE_BASE: &str = "log-instance.lock";

/// One held log slot of a log directory. The lock is released when the value is dropped (for
/// the process slot: when the process ends).
#[derive(Debug)]
pub struct LogSlot {
    /// 1 for the unsuffixed names, 2..=[`MAX_LOG_SLOTS`] for the suffixed ones.
    index: u32,
    /// The log directory the slot belongs to (as given by the caller, not canonicalized).
    log_dir: PathBuf,
    /// The locked handle. `None` only for the degraded slot 1 of a file system without file
    /// locks (see [`LogSlot::lock_warning`]).
    _lock: Option<File>,
    /// Why slot 1 is held WITHOUT a lock, when locking failed with an error other than
    /// "held by someone else".
    lock_warning: Option<String>,
}

impl LogSlot {
    /// Takes the first free slot of `log_dir` (created if missing): tries slot 1, 2, ... up to
    /// [`MAX_LOG_SLOTS`] and returns the first one whose lock file it could lock exclusively.
    /// Race-free: the lock itself is the decision, two concurrent callers never get one slot.
    ///
    /// Degraded case: if slot 1 cannot be locked for a reason other than another holder (the
    /// file system has no file locks, the lock file cannot be opened), slot 1 is returned
    /// UNLOCKED with [`LogSlot::lock_warning`] set: the logs keep working as without slots,
    /// and the caller logs the warning, instead of the process losing every file log.
    ///
    /// # Errors
    /// A message naming the path when `log_dir` cannot be created, when every slot is held
    /// by another process, or when a slot after the first fails with an error other than
    /// "held" (using it unlocked could write into another process's files).
    pub fn acquire(log_dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(log_dir).map_err(|err| format!("failed to create log dir '{}': {err}", log_dir.display()))?;
        for index in 1..=MAX_LOG_SLOTS {
            let lock_path = log_dir.join(slot_file_name(LOCK_FILE_BASE, index));
            match try_lock_file(&lock_path) {
                Ok(Some(file)) => return Ok(Self { index, log_dir: log_dir.to_path_buf(), _lock: Some(file), lock_warning: None }),
                Ok(None) => {}
                Err(err) if index == 1 => {
                    let warning = format!("cannot lock '{}' ({err}); another app process on this data directory may rotate these logs", lock_path.display());
                    return Ok(Self { index, log_dir: log_dir.to_path_buf(), _lock: None, lock_warning: Some(warning) });
                }
                Err(err) => return Err(format!("failed to lock log slot file '{}': {err}", lock_path.display())),
            }
        }
        Err(format!("all {MAX_LOG_SLOTS} log slots in '{}' are held by other running app processes", log_dir.display()))
    }

    /// Like [`LogSlot::acquire`], but first waits up to `wait` for slot 1, polling its lock
    /// every [`MAIN_SLOT_POLL`]: for a process that is the SAME session continued by a new
    /// process (the unix self-update's `--continue-update` is spawned while the old process
    /// still exits), so it takes over the main names instead of landing in slot 2. Blocks the
    /// calling thread for at most `wait`; call it only before any window exists. A slot-1 lock
    /// error other than "held" ends the wait at once (the normal acquisition then degrades).
    ///
    /// # Errors
    /// As [`LogSlot::acquire`], which runs once the wait is over.
    pub fn acquire_waiting_for_main(log_dir: &Path, wait: Duration) -> Result<Self, String> {
        fs::create_dir_all(log_dir).map_err(|err| format!("failed to create log dir '{}': {err}", log_dir.display()))?;
        let lock_path = log_dir.join(LOCK_FILE_BASE);
        let deadline = Instant::now() + wait;
        loop {
            match try_lock_file(&lock_path) {
                // Kept locked and returned at once: releasing it for `acquire` to re-take would
                // let another process slip in between.
                Ok(Some(file)) => return Ok(Self { index: 1, log_dir: log_dir.to_path_buf(), _lock: Some(file), lock_warning: None }),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(MAIN_SLOT_POLL),
                // Still held after the wait, or a lock error: the normal order decides (next
                // free slot, or the degraded slot 1 with its warning).
                Ok(None) | Err(_) => return Self::acquire(log_dir),
            }
        }
    }

    /// The slot number: 1 owns the unsuffixed file names, N > 1 the `.N` ones.
    #[must_use]
    pub fn index(&self) -> u32 {
        self.index
    }

    /// The log directory this slot belongs to.
    #[must_use]
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    /// Why this slot is held without a lock (slot 1 on a file system without file locks);
    /// `None` for a properly locked slot. The caller should log it once.
    #[must_use]
    pub fn lock_warning(&self) -> Option<&str> {
        self.lock_warning.as_deref()
    }

    /// `base_name` (e.g. `last.log`) as this slot's file name ([`slot_file_name`]).
    #[must_use]
    pub fn file_name(&self, base_name: &str) -> String {
        slot_file_name(base_name, self.index)
    }

    /// `base_name` as this slot's file inside its log directory.
    #[must_use]
    pub fn file_path(&self, base_name: &str) -> PathBuf {
        self.log_dir.join(self.file_name(base_name))
    }
}

/// The file name of `base_name` in slot `index`: unchanged for slot 1 (and for 0, which no
/// slot has), otherwise `.N` inserted before the last extension (`last.log` -> `last.2.log`),
/// or appended when the name has none.
#[must_use]
pub fn slot_file_name(base_name: &str, index: u32) -> String {
    if index <= 1 {
        return base_name.to_string();
    }
    match base_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}.{index}.{ext}"),
        _ => format!("{base_name}.{index}"),
    }
}

/// Opens (creating, never truncating) `path` and tries to lock it exclusively without
/// waiting: `Ok(Some(file))` holds the lock, `Ok(None)` means another holder has it.
///
/// # Errors
/// The open error, or a lock error other than "would block" (e.g. no file locks on this file
/// system).
fn try_lock_file(path: &Path) -> std::io::Result<Option<File>> {
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// The two files of one pair in the process's slot, as opened by its `init_*`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogFiles {
    /// The file this process writes (`last.log`, `last.2.log`, ...).
    pub last: PathBuf,
    /// The pair's previous-run file in the same slot (`previous.log`, `previous.2.log`, ...).
    pub previous: PathBuf,
}

/// The process's slot, set by the first successful [`acquire_process_slot`].
static PROCESS_SLOT: OnceLock<LogSlot> = OnceLock::new();
/// Serializes the first acquisition, so two concurrent `init_*` calls take one slot, not two.
static ACQUIRE_LOCK: Mutex<()> = Mutex::new(());

/// The slot of this process in `log_dir`: acquired by the first call ([`LogSlot::acquire`]) and
/// kept for the process lifetime; later calls return the same slot. Every `init_*` of this crate
/// goes through it, so the session, trace and memory logs of one process share one slot. A
/// failed acquisition is not remembered (a later call tries again).
///
/// # Errors
/// [`LogSlot::acquire`]'s errors, or a later call naming a different `log_dir` than the one the
/// slot was taken in (one process logs into one directory).
pub fn acquire_process_slot(log_dir: &Path) -> Result<&'static LogSlot, String> {
    process_slot_with(log_dir, LogSlot::acquire)
}

/// [`acquire_process_slot`] whose FIRST acquisition waits up to `wait` for slot 1
/// ([`LogSlot::acquire_waiting_for_main`]); a no-op returning the slot when the process already
/// has one. For a process continuing the previous process's session (self-update), called
/// before any `init_*` and before any window exists.
///
/// # Errors
/// As [`acquire_process_slot`].
pub fn acquire_process_slot_waiting_for_main(log_dir: &Path, wait: Duration) -> Result<&'static LogSlot, String> {
    process_slot_with(log_dir, |dir| LogSlot::acquire_waiting_for_main(dir, wait))
}

/// The shared body: `acquire` runs only when the process has no slot yet.
fn process_slot_with(log_dir: &Path, acquire: impl FnOnce(&Path) -> Result<LogSlot, String>) -> Result<&'static LogSlot, String> {
    let _guard = match ACQUIRE_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if PROCESS_SLOT.get().is_none() {
        let acquired = acquire(log_dir)?;
        // Cannot be occupied (ACQUIRE_LOCK is held and the slot was empty above); reported
        // rather than assumed, the rejected value would only release its fresh lock.
        if PROCESS_SLOT.set(acquired).is_err() {
            return Err("log slot was stored concurrently".to_string());
        }
    }
    let slot = PROCESS_SLOT.get().ok_or_else(|| "log slot missing right after it was stored".to_string())?;
    if slot.log_dir != log_dir {
        return Err(format!("this process already logs into '{}', not '{}'", slot.log_dir.display(), log_dir.display()));
    }
    Ok(slot)
}

/// The process slot when one was acquired ([`acquire_process_slot`]), else `None` (no file
/// log was opened in this process).
#[must_use]
pub fn process_slot() -> Option<&'static LogSlot> {
    PROCESS_SLOT.get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotating::test_support::{TempDir, read};
    use crate::rotating::{RotationNames, open_last_for_append, rotate_pair};

    const SESSION: RotationNames = RotationNames { last: "last.log", previous: "previous.log", dir_label: "log dir", file_label: "log" };

    fn acquire(dir: &Path) -> LogSlot {
        LogSlot::acquire(dir).unwrap_or_else(|err| panic!("{err}"))
    }

    #[test]
    fn suffix_goes_before_the_last_extension() {
        assert_eq!(slot_file_name("last.log", 1), "last.log");
        assert_eq!(slot_file_name("last.log", 2), "last.2.log");
        assert_eq!(slot_file_name("memory-previous.log", 8), "memory-previous.8.log");
        assert_eq!(slot_file_name("log-instance.lock", 3), "log-instance.3.lock");
        assert_eq!(slot_file_name("noext", 2), "noext.2");
        assert_eq!(slot_file_name(".hidden", 2), ".hidden.2");
    }

    /// The first holder owns the main names; a second "process" (a second lock holder) gets
    /// slot 2 and its rotation leaves the first one's files untouched.
    #[test]
    fn second_holder_gets_slot_two_and_leaves_the_first_pair_alone() {
        let tmp = TempDir::new("slot-two");
        let first = acquire(&tmp.0);
        assert_eq!(first.index(), 1);
        assert!(first.lock_warning().is_none());
        let first_last = rotate_pair(first.log_dir(), &SESSION, first.index()).unwrap_or_else(|err| panic!("{err}"));
        fs::write(&first_last, "first process\n").unwrap_or_else(|err| panic!("{err}"));
        fs::write(tmp.0.join("previous.log"), "first previous\n").unwrap_or_else(|err| panic!("{err}"));

        let second = acquire(&tmp.0);
        assert_eq!(second.index(), 2);
        assert_eq!(second.file_path("last.log"), tmp.0.join("last.2.log"));
        let second_last = rotate_pair(second.log_dir(), &SESSION, second.index()).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(second_last, tmp.0.join("last.2.log"));
        fs::write(&second_last, "second process\n").unwrap_or_else(|err| panic!("{err}"));
        rotate_pair(second.log_dir(), &SESSION, second.index()).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(read(&tmp.0.join("previous.2.log")), "second process\n");

        assert_eq!(read(&tmp.0.join("last.log")), "first process\n");
        assert_eq!(read(&tmp.0.join("previous.log")), "first previous\n");
        drop(first);
    }

    /// A released slot is free again: the next start owns the main names.
    #[test]
    fn released_lock_gives_the_main_names_back() {
        let tmp = TempDir::new("slot-release");
        let first = acquire(&tmp.0);
        let second = acquire(&tmp.0);
        assert_eq!((first.index(), second.index()), (1, 2));
        drop(first);
        let next = acquire(&tmp.0);
        assert_eq!(next.index(), 1);
        let third = acquire(&tmp.0);
        assert_eq!(third.index(), 3);
        drop(second);
    }

    /// Two secondaries never share a slot; appending in a slot touches only that slot's file.
    #[test]
    fn appending_holder_uses_its_own_slot_file() {
        let tmp = TempDir::new("slot-append");
        let main = acquire(&tmp.0);
        fs::write(main.file_path("last.log"), "main session\n").unwrap_or_else(|err| panic!("{err}"));
        let service = acquire(&tmp.0);
        let path = open_last_for_append(service.log_dir(), &SESSION, service.index()).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(path, tmp.0.join("last.2.log"));
        assert_eq!(read(&tmp.0.join("last.log")), "main session\n");
        drop(main);
    }

    /// The waiting acquisition takes slot 1 once its holder lets go within the wait.
    #[test]
    fn waiting_acquisition_takes_the_main_slot_released_in_time() {
        let tmp = TempDir::new("slot-wait");
        let old = acquire(&tmp.0);
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            drop(old);
        });
        let slot = LogSlot::acquire_waiting_for_main(&tmp.0, Duration::from_secs(10)).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(slot.index(), 1);
        releaser.join().unwrap_or_else(|_| panic!("releaser thread panicked"));
    }

    /// A slot 1 still held when the wait is over: the next free slot, after about `wait`.
    #[test]
    fn waiting_acquisition_falls_back_after_the_wait() {
        let tmp = TempDir::new("slot-wait-out");
        let held = acquire(&tmp.0);
        let start = Instant::now();
        let slot = LogSlot::acquire_waiting_for_main(&tmp.0, Duration::from_millis(300)).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!(slot.index(), 2);
        assert!(start.elapsed() >= Duration::from_millis(300));
        drop(held);
    }

    /// Past the cap there is no slot, and the error says so.
    #[test]
    fn every_slot_held_is_an_error() {
        let tmp = TempDir::new("slot-cap");
        let held: Vec<LogSlot> = (0..MAX_LOG_SLOTS).map(|_| acquire(&tmp.0)).collect();
        assert_eq!(held.iter().map(LogSlot::index).collect::<Vec<_>>(), (1..=MAX_LOG_SLOTS).collect::<Vec<_>>());
        let err = LogSlot::acquire(&tmp.0).err().unwrap_or_default();
        assert!(err.starts_with("all 8 log slots in '"), "{err}");
    }

    #[test]
    fn unopenable_lock_file_of_slot_one_degrades_with_a_warning() {
        let tmp = TempDir::new("slot-degraded");
        // A directory where the lock file should be cannot be opened as a file.
        fs::create_dir_all(tmp.0.join("log-instance.lock")).unwrap_or_else(|err| panic!("{err}"));
        let slot = acquire(&tmp.0);
        assert_eq!(slot.index(), 1);
        assert!(slot.lock_warning().is_some_and(|warning| warning.contains("log-instance.lock")), "{:?}", slot.lock_warning());
    }

    #[test]
    fn unopenable_lock_file_of_a_later_slot_is_an_error() {
        let tmp = TempDir::new("slot-later-error");
        let first = acquire(&tmp.0);
        fs::create_dir_all(tmp.0.join("log-instance.2.lock")).unwrap_or_else(|err| panic!("{err}"));
        let err = LogSlot::acquire(&tmp.0).err().unwrap_or_default();
        assert!(err.starts_with("failed to lock log slot file '"), "{err}");
        drop(first);
    }
}
