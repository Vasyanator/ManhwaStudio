/*
File: cleaning/tools/region_edit_v2/engine_settings_file.rs

Purpose:
The engine-agnostic rules of a hosted engine's own JSON settings file: read it on a worker and
MOVE A DAMAGED ONE ASIDE instead of ever overwriting it, write it back atomically, debounce and
retry the writes, and flush the last owed value at teardown. The engine owns its document type,
its path, its migrations and every user-visible sentence; this file owns only what is the same
for all of them. Used by every engine of both region-edit tools (the «ИИ-редактор области»
engines under `ai_editor/engines/`, re-exported there through `shared`, and the cloud engine of
`ai_api_editor/`).

Main responsibilities:
- read a settings file into the engine's document (`read_settings_file`): missing -> first
  run, damaged -> quarantined to the first FREE `<stem>.malformed-<unix_secs>[-<n>].json`
  (reserved with `create_new`, never replacing an earlier copy) and defaults, unreadable or
  unquarantinable -> defaults with saving BLOCKED (`SettingsProblem`);
- write a document as pretty JSON, creating the directory, and replace the file ATOMICALLY
  through `ms_atomic_file` (unique sibling temp `.<name>.<pid>.<n>.tmp`, synced, renamed over
  it; `write_settings_json`, typed `SettingsWriteError`);
- drive the save from an engine's `poll`: at most one writer, never before the load landed,
  never while blocked, only after `SETTINGS_SAVE_DEBOUNCE` (700 ms) without a change (detected
  by value), a failed write restores `dirty` and retries after 2 s doubling to 60 s, and the
  GUI is woken per `wake_after` (`SettingsSaver`, `save_retry_delay`);
- take an engine's settings-load answer (`take_settings_load`): non-blocking every frame, and at
  teardown waiting (bounded, `teardown_load_wait`) for a load still in flight while an edit is
  owed, so an edit made before the load landed goes through the engine's edit-wins rule and is
  flushed instead of being dropped by a saver that refuses to write before the load (the wait is
  at most 5 s; a load that does not answer leaves the edit unwritten, logged, because the file
  was never read); the post-process store takes its load the same way;
- flush the value still owed at teardown SYNCHRONOUSLY on the studio's teardown worker
  (`SettingsSaver::flush_blocking`, reached through `AiEngine::flush_settings_blocking`,
  `CleaningTool::flush_settings_blocking` and the tab's
  `StudioTab::flush_debounced_stores_blocking`; it waits at most 5 s for a write in flight), so an
  edit of the last 0.7 s survives an immediate process exit;
- own the ONE test-process latch of the cleaning crate's user data
  (`user_data_suppressed_by_tests`: `cfg!(test)` OR the sticky latch armed by
  `suppress_settings_files_for_tests`): a test process neither reads (nor quarantines) nor
  writes the settings files, and the engines build no model-download controller (whose
  automatic adoption would mark real model files). Every real-path settings loader and writer of
  the crate asks it. The crate root re-exports the arming door as
  `suppress_settings_persistence_for_tests` behind `test-support`; another crate's test that
  builds `CleaningTabState` arms it first;
- as a last resort, flush a value still owed when the saver is dropped without that call, on a
  detached worker that first waits for the write in flight (`impl Drop for SettingsSaver`).

Key structures:
- `SettingsProblem`, `SettingsFileRead`, `SettingsWriteError`, `SettingsSaver`, `SaveGate`,
  `SettingsLoadAnswer`

Key functions:
- `read_settings_file()`, `malformed_aside_path()`, `write_settings_json()`, `unix_now_secs()`,
  `save_retry_delay()`, `SettingsSaver::{poll, wake_after, flush_blocking}`,
  `take_settings_load()`, `teardown_load_wait()`, `user_data_suppressed_by_tests()`,
  `suppress_settings_files_for_tests()`

Notes:
Every function that touches the disk runs on a worker thread (`ms_thread::spawn` in the engine,
in `SettingsSaver::poll` or in its `Drop`, or the studio teardown worker for `flush_blocking`
and a waiting `take_settings_load`); nothing here blocks the GUI thread. The save gate itself is
`region_edit_v2::engine_settings::settings_save_due`, shared by every hosted engine.
*/

use crate::tools::region_edit_v2::engine_settings::settings_save_due;
use ms_thread as thread;
use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use web_time::{Duration, Instant};

/// Why the settings file could not be used as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools) enum SettingsProblem {
    /// The file was damaged and has been moved aside to this path; defaults are in use and
    /// saving is allowed (the damaged copy survives under its new name).
    MovedAside(PathBuf),
    /// The file was damaged or unreadable and could NOT be moved aside. Defaults are in use
    /// and SAVING IS BLOCKED, so the file is never overwritten; the I/O reason.
    SaveBlocked(String),
}

/// What reading a settings file produced: the parsed document (`None` = use the engine's
/// defaults: a first run, or a damaged file) and what was wrong with the file, if anything.
#[derive(Debug, Clone)]
pub(in crate::tools) struct SettingsFileRead<D> {
    pub(in crate::tools) document: Option<D>,
    pub(in crate::tools) problem: Option<SettingsProblem>,
}

/// The current Unix time in seconds, the stamp of a quarantined file's aside name; `0` on a
/// clock before the epoch (the name then still is unique through its attempt suffix).
#[must_use]
pub(in crate::tools) fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Reads the settings file at `path` into the engine's document. Runs on a worker thread.
///
/// A missing file is the normal first run (`document: None`, no problem). A file that is not
/// a readable settings document — not UTF-8, not JSON, or refused by `parse` — is NEVER
/// silently replaced: it is moved aside to the first free
/// `<stem>.malformed-<unix_secs>[-<n>].json` beside it and defaults load; if that fails — or
/// the file exists but cannot be read at all — defaults load with saving BLOCKED, so the next
/// save cannot overwrite it. Both cases are logged (under `log_label`, e.g. `"FLUX.2 klein"`)
/// and reported in [`SettingsFileRead::problem`] for the panel.
pub(in crate::tools) fn read_settings_file<D>(
    path: &Path,
    unix_secs: u64,
    log_label: &str,
    parse: impl FnOnce(&Value) -> Result<D, serde_json::Error>,
) -> SettingsFileRead<D> {
    let defaults = |problem| SettingsFileRead { document: None, problem };
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return defaults(None),
        Err(err) => {
            ms_log::runtime_log::log_error(format!(
                "[cleaning] {log_label} settings {} exist but cannot be read ({err}); defaults are in use and saving is blocked so the file is not overwritten",
                path.display()
            ));
            return defaults(Some(SettingsProblem::SaveBlocked(err.to_string())));
        }
    };
    // Not UTF-8 is as damaged as not JSON: it is moved aside like any other bad document.
    let parsed = std::str::from_utf8(&bytes)
        .map_err(|err| err.to_string())
        .and_then(|raw| serde_json::from_str::<Value>(raw).map_err(|err| err.to_string()))
        .and_then(|value| parse(&value).map_err(|err| err.to_string()));
    match parsed {
        Ok(document) => SettingsFileRead { document: Some(document), problem: None },
        Err(problem) => match quarantine_settings_file(path, &bytes, unix_secs) {
            Ok(aside) => {
                ms_log::runtime_log::log_warn(format!(
                    "[cleaning] {log_label} settings {} are damaged ({problem}); moved aside to {} and defaults loaded",
                    path.display(),
                    aside.display()
                ));
                defaults(Some(SettingsProblem::MovedAside(aside)))
            }
            Err(err) => {
                ms_log::runtime_log::log_error(format!(
                    "[cleaning] {log_label} settings {} are damaged ({problem}) and could not be moved aside ({err}); defaults are in use and saving is blocked",
                    path.display()
                ));
                defaults(Some(SettingsProblem::SaveBlocked(err.to_string())))
            }
        },
    }
}

/// The `attempt`-th candidate name of a damaged settings file's aside copy:
/// `<dir>/<stem>.malformed-<unix_secs>.json`, then `…-<unix_secs>-<attempt>.json`. A path
/// without a file stem (not a real settings path) uses the stem `settings`.
#[must_use]
pub(in crate::tools) fn malformed_aside_path(path: &Path, unix_secs: u64, attempt: u32) -> PathBuf {
    let stem = path.file_stem().map_or_else(|| "settings".into(), |stem| stem.to_string_lossy());
    if attempt == 0 {
        path.with_file_name(format!("{stem}.malformed-{unix_secs}.json"))
    } else {
        path.with_file_name(format!("{stem}.malformed-{unix_secs}-{attempt}.json"))
    }
}

/// How many aside names are tried before quarantine gives up (and saving is blocked).
const MALFORMED_ASIDE_ATTEMPTS: u32 = 1000;

/// Moves the damaged settings file at `path` (whose content is `bytes`) aside WITHOUT EVER
/// REPLACING AN EXISTING FILE, and returns where it went.
///
/// A rename onto an existing name replaces it on every platform `std` supports, so two
/// quarantines in the same second would destroy the first copy. Instead the aside name is
/// RESERVED atomically with `create_new` (the first free one of `malformed_aside_path`'s
/// candidates), the bytes are written and synced there, and only then is the original
/// removed.
///
/// # Errors
/// The I/O error when no free name was found, the copy could not be written (the partial
/// copy is removed), or the original could not be removed (the copy is kept: it is a
/// faithful duplicate). The caller then blocks saving.
fn quarantine_settings_file(path: &Path, bytes: &[u8], unix_secs: u64) -> std::io::Result<PathBuf> {
    use std::io::Write;
    for attempt in 0..MALFORMED_ASIDE_ATTEMPTS {
        let aside = malformed_aside_path(path, unix_secs, attempt);
        let mut file = match fs::OpenOptions::new().write(true).create_new(true).open(&aside) {
            Ok(file) => file,
            // Taken (a file, a directory, anything): try the next name, never replace it.
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            if let Err(cleanup) = fs::remove_file(&aside) {
                ms_log::runtime_log::log_warn(format!(
                    "[cleaning] could not remove the partial aside copy {} ({cleanup})",
                    aside.display()
                ));
            }
            return Err(err);
        }
        fs::remove_file(path)?;
        return Ok(aside);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("no free aside name after {MALFORMED_ASIDE_ATTEMPTS} attempts"),
    ))
}

/// Why a settings write failed. The engine turns it into its own user-facing sentence.
#[derive(Debug, thiserror::Error)]
pub(in crate::tools) enum SettingsWriteError {
    /// The directory the file lives in could not be created.
    #[error("{0}")]
    CreateDir(std::io::Error),
    /// The document could not be serialized.
    #[error("{0}")]
    Serialize(serde_json::Error),
    /// The file could not be written.
    #[error("{0}")]
    Write(std::io::Error),
}

/// Writes `document` to `path` as pretty JSON, creating the parent directory first, and
/// REPLACES the file atomically through `ms_atomic_file`: the bytes go to a sibling temp file
/// whose name is unique to this call (`.<name>.<pid>.<serial>.tmp`, opened with `create_new`,
/// because two engines or an exit flush behind a write may target one path without a shared
/// lock), are synced, and only then is the temp renamed over `path` (retried on Windows
/// sharing violations). A crash or a full disk mid-write therefore leaves the previous complete
/// file (or the new complete one), never a truncated document the next load would have to
/// quarantine. A file that already holds exactly these bytes is kept (fsynced, not rewritten).
/// Runs on a worker thread.
///
/// The temp name can never be taken for a settings document or a quarantine copy: settings
/// files are opened by their exact name, aside copies are `<stem>.malformed-*.json`, and the
/// temp starts with a dot and ends in `.tmp`. The directory entry itself is not synced: after
/// a power loss either the old or the new complete file is there, both readable.
///
/// # Errors
/// [`SettingsWriteError`] naming the step that failed. On a failed write, sync or rename the
/// temp file is removed and `path` is left exactly as it was.
pub(in crate::tools) fn write_settings_json<T: Serialize>(path: &Path, document: &T) -> Result<(), SettingsWriteError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(SettingsWriteError::CreateDir)?;
    }
    let raw = serde_json::to_string_pretty(document).map_err(SettingsWriteError::Serialize)?;
    let options = ms_atomic_file::AtomicWriteOptions { unique_temp: true, ..ms_atomic_file::AtomicWriteOptions::new(ms_atomic_file::Durability::Contents) };
    ms_atomic_file::write_atomic_with(path, raw.as_bytes(), &options).map_err(|err| SettingsWriteError::Write(err.into()))
}

/// `true` once this process has been identified as a TEST process; never cleared.
///
/// Why a runtime latch and not `cfg!(test)` alone: `cfg!(test)` holds only while THIS crate is
/// its own test target. Another crate's test binary that builds the cleaning tab (the app's:
/// `CleaningTabState::default()` builds every hosted engine, and each starts its settings load)
/// links this crate as a plain dependency, where `cfg!(test)` is false, and its loads would read
/// — and quarantine, i.e. MOVE — the developer's real settings files and its saves write them. A
/// `test-support` feature gate on the I/O itself would not do either (`cargo build
/// --all-targets` unifies dev-dependency features into the runnable binary), so the feature only
/// exposes the door ([`suppress_settings_files_for_tests`]) and the door arms this latch at
/// runtime. The pattern of `ms-tab-typing/src/panel/font_settings_store.rs`.
static TEST_PROCESS_LATCH: AtomicBool = AtomicBool::new(false);

/// Marks this process as a test process: from now on no cleaning tool or region-edit engine
/// reads or writes its settings file in the user's data directory. Sticky. For tests only:
/// this crate's own and, through the `test-support` feature enabled from a `[dev-dependencies]`
/// entry, any other crate's test that builds the cleaning tab (re-exported at the crate root as
/// `suppress_settings_persistence_for_tests`). Call it before the tab is built: a load already
/// started reads the real file.
#[cfg(any(test, feature = "test-support"))]
pub fn suppress_settings_files_for_tests() {
    TEST_PROCESS_LATCH.store(true, Ordering::Release);
}

/// Whether this process runs tests, so the user's data the cleaning tab owns or touches must
/// be left alone: `cfg!(test)` for this crate's own tests, the latch
/// ([`suppress_settings_files_for_tests`]) for every other crate's.
///
/// The ONE answer this crate asks before touching user data from a test-reachable path. Every
/// engine that downloads through the app's catalog builds NO `OcrModelDownloadController` when
/// it holds (its automatic adoption would hash and mark the developer's real model files). Every
/// real-path settings loader and writer asks it too: a loader then
/// answers what a missing file answers (defaults, no problem, nothing owed) without touching
/// the disk, and a writer writes nothing and returns `Ok` (the saver reads `Ok` as "nothing
/// owed any more"). Functions that take an explicit path (`read_settings_file`,
/// `write_settings_json`, the `*_from` loaders) never ask: tests drive them on temp paths.
#[must_use]
pub(in crate::tools) fn user_data_suppressed_by_tests() -> bool {
    cfg!(test) || TEST_PROCESS_LATCH.load(Ordering::Acquire)
}

/// How long a teardown flush waits for a settings load still in flight
/// ([`teardown_load_wait`]). A load reads one small JSON file and lands in milliseconds; the
/// bound only keeps a hung disk from stalling the whole teardown.
pub(in crate::tools) const SETTINGS_LOAD_TEARDOWN_WAIT: Duration = Duration::from_secs(5);

/// The wait a teardown flush passes to [`take_settings_load`]: [`SETTINGS_LOAD_TEARDOWN_WAIT`]
/// while an edit is owed (`dirty`), none otherwise.
///
/// Why the teardown must wait: the saver writes nothing before the load landed (it could
/// overwrite a file whose contents, or whose damage, are not known yet), so an edit made before
/// the load landed is lost at teardown unless the load is taken first. With nothing owed there
/// is nothing to protect, and the teardown does not wait.
#[must_use]
pub(in crate::tools) fn teardown_load_wait(dirty: bool) -> Option<Duration> {
    dirty.then_some(SETTINGS_LOAD_TEARDOWN_WAIT)
}

/// What a settings load channel answered when it was asked ([`take_settings_load`]).
#[derive(Debug)]
pub(in crate::tools) enum SettingsLoadAnswer<D> {
    /// The load has not answered (yet, or within the wait): the caller keeps its channel.
    Pending,
    /// The load answered with this document.
    Landed(D),
    /// The loader ended without answering (it panicked or was dropped).
    Lost,
}

/// Takes the answer of an engine's settings load from `rx`: without blocking when `wait` is
/// `None` (every frame's poll), or blocking at most `wait` (the teardown flush, with
/// [`teardown_load_wait`]; never on the GUI thread). A wait that ends without an answer is
/// logged under `log_label` and answers [`SettingsLoadAnswer::Pending`]: the edit owed then
/// stays unwritten, because the file it would replace was never read.
///
/// The ONE place that decides how a load is taken; what a landed document means (the
/// edit-wins rule, a problem, a save block) stays with the engine that owns the document.
pub(in crate::tools) fn take_settings_load<D>(rx: &Receiver<D>, wait: Option<Duration>, log_label: &str) -> SettingsLoadAnswer<D> {
    match wait {
        None => match rx.try_recv() {
            Ok(document) => SettingsLoadAnswer::Landed(document),
            Err(TryRecvError::Empty) => SettingsLoadAnswer::Pending,
            Err(TryRecvError::Disconnected) => SettingsLoadAnswer::Lost,
        },
        Some(wait) => match rx.recv_timeout(wait) {
            Ok(document) => SettingsLoadAnswer::Landed(document),
            Err(RecvTimeoutError::Disconnected) => SettingsLoadAnswer::Lost,
            Err(RecvTimeoutError::Timeout) => {
                ms_log::runtime_log::log_warn(format!(
                    "[cleaning] the {log_label} settings load did not answer within {} s at teardown; the unsaved edit is not written because the file it would replace was never read",
                    wait.as_secs()
                ));
                SettingsLoadAnswer::Pending
            }
        },
    }
}

/// How long to wait before retrying the settings write after `failures` consecutive
/// failures (`>= 1`): 2 s, doubling, capped at 60 s.
#[must_use]
pub(in crate::tools) fn save_retry_delay(failures: u32) -> Duration {
    let exponent = failures.saturating_sub(1).min(5);
    Duration::from_secs((2_u64 << exponent).min(60))
}

/// What the save gate reads from the engine for one poll.
#[derive(Debug)]
pub(in crate::tools) struct SaveGate<'a> {
    /// Raised by every parameter change; cleared when a write starts, restored when it fails.
    pub(in crate::tools) dirty: &'a mut bool,
    /// The initial load has landed: writing before it would overwrite the user's file with
    /// the in-memory defaults.
    pub(in crate::tools) loaded: bool,
    /// The file could not be read or moved aside: it is NEVER written this session.
    pub(in crate::tools) blocked: bool,
}

/// The quiet time a settings change must survive before its write starts: a dragged dial
/// changes the settings on every frame, and only the value it settles on is worth a disk
/// write. The same 700 ms as `ms_config::config_saver`'s private `SAVE_DEBOUNCE`, which a
/// drag of a GUI-driven config section waits for.
pub(in crate::tools) const SETTINGS_SAVE_DEBOUNCE: Duration = Duration::from_millis(700);

/// How often the GUI is woken while a write is in flight, so its outcome (and a newer change
/// waiting behind it) is picked up without user input. A write of a small JSON file lands
/// well within it.
const SAVE_IN_FLIGHT_POLL: Duration = Duration::from_millis(100);

/// How long the teardown flush ([`SettingsSaver::flush_blocking`]) waits for a write already in
/// flight. A small JSON write lands in milliseconds; the bound only keeps a hung disk from
/// stalling the whole teardown (the value then falls back to the detached drop flush).
const FLUSH_IN_FLIGHT_WAIT: Duration = Duration::from_secs(5);

/// The settings writer of one engine: the change waiting out its quiet time, the write in
/// flight and the failure state.
///
/// A change is detected BY VALUE: while the engine's `dirty` is set, every poll compares the
/// settings with the last value it saw ([`Self::pending`]); a difference restarts the quiet
/// time ([`SETTINGS_SAVE_DEBOUNCE`]). So every place that raises `dirty` gets the debounce
/// without telling the saver anything.
///
/// At teardown the studio calls [`Self::flush_blocking`] (through
/// `AiEngine::flush_settings_blocking`) on its teardown worker: the write in flight is awaited
/// and the owed value written on that thread, so it is on disk before the process may exit.
/// Dropping the saver with a value STILL owed (no teardown flush ran, or it gave up on a write
/// in flight) writes that value on a detached worker thread — after the in-flight write ended,
/// so the newest value is renamed last — and logs a failure; the dropping thread never waits.
///
/// `write` is the function that writes the file — the engine's own saver in the product; a
/// test injects a failing or recording one (it must never write the user's real file).
pub(in crate::tools) struct SettingsSaver<T: Clone + PartialEq + Send + 'static> {
    /// The settings write in flight; answers whether it succeeded.
    pub(in crate::tools) rx: Option<Receiver<Result<(), String>>>,
    pub(in crate::tools) write: fn(&T) -> Result<(), String>,
    /// Names the engine in the log lines (e.g. `"FLUX.2 klein"`).
    log_label: &'static str,
    /// The last failure, as the engine described it, shown at the top of the panel
    /// until a write succeeds.
    pub(in crate::tools) error: Option<String>,
    /// When a failed write may be retried; `None` when nothing failed. Bounded backoff, so a
    /// read-only disk costs one attempt per interval, not one per frame.
    pub(in crate::tools) retry_at: Option<Instant>,
    /// Consecutive failed writes; drives the backoff ([`save_retry_delay`]).
    pub(in crate::tools) failures: u32,
    /// The value owed to the file: the settings as last seen while dirty, loaded and not
    /// blocked; `None` when nothing is owed. Moved into the write when it starts, and the
    /// payload of the teardown flush.
    pending: Option<T>,
    /// When [`Self::pending`] last changed: the start of its quiet time.
    changed_at: Option<Instant>,
}

impl<T: Clone + PartialEq + Send + 'static> SettingsSaver<T> {
    /// A saver with nothing owed, nothing in flight and nothing failed.
    pub(in crate::tools) fn new(write: fn(&T) -> Result<(), String>, log_label: &'static str) -> Self {
        Self { rx: None, write, log_label, error: None, retry_at: None, failures: 0, pending: None, changed_at: None }
    }

    /// How long the GUI may sleep before the saver needs another poll at `now`: when the
    /// quiet time of a pending change ends, when a failed write may be retried, or shortly
    /// while a write is in flight. `None` when nothing waits (the engine then needs no
    /// wake-up for its settings). `Some(Duration::ZERO)` means "poll on the next frame".
    #[must_use]
    pub(in crate::tools) fn wake_after(&self, now: Instant) -> Option<Duration> {
        if self.rx.is_some() {
            return Some(SAVE_IN_FLIGHT_POLL);
        }
        let quiet_end = self.changed_at.filter(|_| self.pending.is_some()).map(|at| at + SETTINGS_SAVE_DEBOUNCE);
        let due = match (quiet_end, self.retry_at) {
            (Some(quiet), Some(retry)) => Some(quiet.max(retry)),
            // A retry with no pending value cannot start; nothing to wake for.
            (None, _) => None,
            (Some(quiet), None) => Some(quiet),
        };
        due.map(|at| at.saturating_duration_since(now))
    }

    /// Drains the write in flight and starts the next one when it is due.
    ///
    /// Driven from the engine's `poll` and from nowhere else, which is why the host must poll
    /// the selected engine EVERY frame, panel visible or not (and wake it per
    /// [`Self::wake_after`]). Before the load landed and while blocked nothing is owed or
    /// written (the edits stay in memory, `dirty` kept). A dirty value starts its write only
    /// once it stayed unchanged for [`SETTINGS_SAVE_DEBOUNCE`], no write is in flight and no
    /// retry backoff runs. A FAILED write is not success: `dirty` is restored,
    /// `describe(err)` becomes the shown [`Self::error`], and the next attempt waits
    /// [`save_retry_delay`]. A successful write clears all of it. `settings` is cloned only
    /// when it differs from the value already owed.
    pub(in crate::tools) fn poll(
        &mut self,
        now: Instant,
        gate: SaveGate<'_>,
        settings: &T,
        describe: impl FnOnce(&str) -> String,
    ) {
        let SaveGate { dirty, loaded, blocked } = gate;
        if let Some(rx) = self.rx.as_ref() {
            let outcome = match rx.try_recv() {
                Ok(outcome) => Some(outcome),
                Err(TryRecvError::Disconnected) => Some(Err(t!("cleaning.mask_editor.processing_thread_crashed_error").to_string())),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(outcome) = outcome {
                self.rx = None;
                self.finish_write(now, outcome, dirty, describe);
            }
        }
        if blocked || !loaded {
            // Never owed: an exit flush must not write a blocked file, nor the in-memory
            // defaults over a file whose load has not landed.
            self.pending = None;
            self.changed_at = None;
            return;
        }
        if !*dirty {
            self.pending = None;
            self.changed_at = None;
            return;
        }
        if self.pending.as_ref() != Some(settings) {
            self.pending = Some(settings.clone());
            self.changed_at = Some(now);
        }
        if self.rx.is_some() || self.retry_at.is_some_and(|at| now < at) {
            return;
        }
        if self.changed_at.is_some_and(|at| now.saturating_duration_since(at) < SETTINGS_SAVE_DEBOUNCE) {
            return;
        }
        if !settings_save_due(*dirty, loaded, self.rx.is_some()) {
            return;
        }
        let Some(settings) = self.pending.take() else {
            return;
        };
        *dirty = false;
        self.changed_at = None;
        let write = self.write;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        thread::spawn(move || {
            // A failed send means the engine was dropped meanwhile: nobody waits for it.
            let _ = tx.send(write(&settings));
        });
    }

    /// Applies the outcome of the write that just ended (see [`Self::poll`]).
    fn finish_write(&mut self, now: Instant, outcome: Result<(), String>, dirty: &mut bool, describe: impl FnOnce(&str) -> String) {
        match outcome {
            Ok(()) => {
                self.error = None;
                self.retry_at = None;
                self.failures = 0;
            }
            Err(err) => {
                *dirty = true;
                self.failures = self.failures.saturating_add(1);
                let delay = save_retry_delay(self.failures);
                self.retry_at = Some(now + delay);
                ms_log::runtime_log::log_warn(format!(
                    "[cleaning] failed to save {} settings (attempt {}): {err}; retrying in {} s",
                    self.log_label,
                    self.failures,
                    delay.as_secs()
                ));
                self.error = Some(describe(&err));
            }
        }
    }

    /// Teardown only: writes the value owed to the file ON THE CALLING THREAD and returns once
    /// it is on disk (or failed), so a process exit right after cannot lose it. Blocks: call it
    /// from the studio's teardown worker, never from the GUI thread.
    ///
    /// The owed value is decided from `gate` and `settings` directly, not from the last poll,
    /// so an edit made in the very frame the close arrived in (drawn, never polled) is
    /// included; as in [`Self::poll`], nothing is written before the load landed or while the
    /// file is blocked. A write in flight is awaited first, at most [`FLUSH_IN_FLIGHT_WAIT`]:
    /// its answer is applied like a poll would (a failure makes its value owed again), and if
    /// it does not answer in time the owed value is left to the drop flush, which writes it
    /// after that write ended, so an older value is never renamed over a newer one. A failed
    /// write is logged and not retried (the drop then has nothing left to write). Idempotent:
    /// a second call finds nothing owed.
    pub(in crate::tools) fn flush_blocking(&mut self, gate: SaveGate<'_>, settings: &T) {
        let SaveGate { dirty, loaded, blocked } = gate;
        if let Some(rx) = self.rx.take() {
            let outcome = match rx.recv_timeout(FLUSH_IN_FLIGHT_WAIT) {
                Ok(outcome) => outcome,
                Err(RecvTimeoutError::Disconnected) => Err(t!("cleaning.mask_editor.processing_thread_crashed_error").to_string()),
                Err(RecvTimeoutError::Timeout) => {
                    ms_log::runtime_log::log_warn(format!(
                        "[cleaning] the {} settings write in flight did not answer within {} s at teardown; the owed value is left to the drop flush",
                        self.log_label,
                        FLUSH_IN_FLIGHT_WAIT.as_secs()
                    ));
                    self.rx = Some(rx);
                    if loaded && !blocked && *dirty {
                        self.pending = Some(settings.clone());
                    }
                    return;
                }
            };
            self.finish_write(Instant::now(), outcome, dirty, |err| err.to_string());
        }
        self.pending = None;
        self.changed_at = None;
        if blocked || !loaded || !*dirty {
            return;
        }
        match (self.write)(settings) {
            Ok(()) => {
                *dirty = false;
                self.error = None;
                self.retry_at = None;
                self.failures = 0;
                ms_log::runtime_log::log_info(format!("[cleaning] wrote the unsaved {} settings at teardown", self.log_label));
            }
            Err(err) => {
                ms_log::runtime_log::log_error(format!("[cleaning] failed to write the unsaved {} settings at teardown: {err}", self.log_label));
                self.error = Some(err);
            }
        }
    }
}

impl<T: Clone + PartialEq + Send + 'static> Drop for SettingsSaver<T> {
    /// The last-resort flush, for a saver dropped while a value is still owed (no
    /// [`SettingsSaver::flush_blocking`] ran, or it left the value behind a write that did not
    /// answer in time): the value is written on a detached worker, never on the dropping
    /// (possibly GUI) thread, so it can still be lost to an immediate process exit. A write in
    /// flight is waited for ON THAT WORKER first, so the two renames cannot land out of order.
    fn drop(&mut self) {
        let Some(settings) = self.pending.take() else {
            return;
        };
        let in_flight = self.rx.take();
        let write = self.write;
        let log_label = self.log_label;
        ms_log::runtime_log::log_info(format!("[cleaning] writing the unsaved {log_label} settings on teardown"));
        thread::spawn(move || {
            // Only the ORDER matters here: whatever the earlier write answered (or a writer
            // that died without answering), the flushed value replaces it.
            if let Some(rx) = in_flight
                && rx.recv().is_err()
            {
                ms_log::runtime_log::log_warn(format!("[cleaning] the previous {log_label} settings writer ended without an answer; flushing anyway"));
            }
            if let Err(err) = write(&settings) {
                ms_log::runtime_log::log_error(format!("[cleaning] failed to write the unsaved {log_label} settings on teardown: {err}"));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A document type for the tests: any JSON object with an optional `steps` number.
    fn parse_steps(value: &Value) -> Result<u64, serde_json::Error> {
        #[derive(serde::Deserialize)]
        struct Doc {
            #[serde(default)]
            steps: u64,
        }
        serde_json::from_value::<Doc>(value.clone()).map(|doc| doc.steps)
    }

    /// A damaged file is MOVED ASIDE, never overwritten; a missing one is a first run; a
    /// readable one loads. Scratch files live under the OS temp dir.
    #[test]
    fn a_damaged_settings_file_is_moved_aside() {
        let dir = std::env::temp_dir().join(format!("ms_engine_settings_file_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the scratch dir");
        let path = dir.join("flux2_klein_settings.json");

        let missing = read_settings_file(&path, 7, "test", parse_steps);
        assert!(missing.problem.is_none() && missing.document.is_none());

        for damaged in ["{ not json", "", "[1, 2]", "{\"steps\": \"many\"}"] {
            std::fs::write(&path, damaged).expect("write the damaged file");
            let read = read_settings_file(&path, 42, "test", parse_steps);
            let aside = malformed_aside_path(&path, 42, 0);
            assert_eq!(read.problem, Some(SettingsProblem::MovedAside(aside.clone())), "{damaged:?}");
            assert!(read.document.is_none());
            assert!(!path.exists(), "the damaged file left its place");
            assert_eq!(std::fs::read_to_string(&aside).expect("the aside copy"), damaged, "kept byte for byte");
            std::fs::remove_file(&aside).expect("remove the aside copy");
        }
        assert_eq!(malformed_aside_path(&path, 42, 0).file_name().and_then(|n| n.to_str()), Some("flux2_klein_settings.malformed-42.json"));
        assert_eq!(malformed_aside_path(&path, 42, 3).file_name().and_then(|n| n.to_str()), Some("flux2_klein_settings.malformed-42-3.json"));

        std::fs::write(&path, r#"{ "steps": 6 }"#).expect("write a valid file");
        let valid = read_settings_file(&path, 1, "test", parse_steps);
        assert!(valid.problem.is_none());
        assert_eq!(valid.document, Some(6));
        std::fs::remove_file(&path).expect("remove the valid file");

        std::fs::remove_dir_all(&dir).expect("remove the scratch dir");
    }

    /// Two quarantines in the same second: the earlier aside copy (a REGULAR FILE at the exact
    /// first name) survives byte for byte, and the new one gets the next free name.
    #[test]
    fn a_quarantine_never_replaces_an_earlier_aside_copy() {
        let dir = std::env::temp_dir().join(format!("ms_engine_settings_file_collision_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the scratch dir");
        let path = dir.join("flux2_klein_settings.json");
        let first = malformed_aside_path(&path, 9, 0);
        std::fs::write(&first, "the earlier damaged file").expect("pre-create the first aside");
        std::fs::write(&path, "{ broken now").expect("write the damaged file");

        let read = read_settings_file(&path, 9, "test", parse_steps);
        let second = malformed_aside_path(&path, 9, 1);
        assert_eq!(read.problem, Some(SettingsProblem::MovedAside(second.clone())));
        assert_eq!(std::fs::read_to_string(&first).expect("the earlier copy"), "the earlier damaged file");
        assert_eq!(std::fs::read_to_string(&second).expect("the new copy"), "{ broken now");
        assert!(!path.exists());

        // A settings "file" that cannot be read at all (here a directory) blocks saving.
        std::fs::create_dir_all(&path).expect("occupy the settings name with a directory");
        let blocked = read_settings_file(&path, 9, "test", parse_steps);
        assert!(matches!(blocked.problem, Some(SettingsProblem::SaveBlocked(_))), "{:?}", blocked.problem);
        assert!(path.is_dir(), "nothing touched it");
        std::fs::remove_dir_all(&dir).expect("remove the scratch dir");
    }

    #[test]
    fn the_save_retry_backs_off_and_is_bounded() {
        assert_eq!(save_retry_delay(1), Duration::from_secs(2));
        assert_eq!(save_retry_delay(2), Duration::from_secs(4));
        assert_eq!(save_retry_delay(5), Duration::from_secs(32));
        assert_eq!(save_retry_delay(6), Duration::from_secs(60));
        assert_eq!(save_retry_delay(u32::MAX), Duration::from_secs(60));
    }

    /// The written document reads back, the directory is created on the way, an existing
    /// file is replaced, and no temp file is left beside it.
    #[test]
    fn a_written_document_reads_back() {
        let dir = std::env::temp_dir().join(format!("ms_engine_settings_file_write_{}", std::process::id()));
        let path = dir.join("nested").join("engine_settings.json");
        write_settings_json(&path, &serde_json::json!({ "steps": 3 })).expect("the write succeeds");
        assert_eq!(read_settings_file(&path, 1, "test", parse_steps).document, Some(3));
        write_settings_json(&path, &serde_json::json!({ "steps": 4 })).expect("the rewrite succeeds");
        assert_eq!(read_settings_file(&path, 1, "test", parse_steps).document, Some(4), "replaced");
        let entries: Vec<_> = std::fs::read_dir(dir.join("nested")).expect("list the dir").map(|entry| entry.expect("an entry").file_name()).collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("engine_settings.json")], "no temp file left behind");
        std::fs::remove_dir_all(&dir).expect("remove the scratch dir");
    }

    /// A failed replacement leaves the target exactly as it was and no temp behind: here the
    /// rename fails because the target name is a non-empty directory (portable failure).
    #[test]
    fn a_failed_rename_leaves_the_target_and_no_temp() {
        let dir = std::env::temp_dir().join(format!("ms_engine_settings_file_rename_{}", std::process::id()));
        let path = dir.join("engine_settings.json");
        std::fs::create_dir_all(&path).expect("occupy the target with a directory");
        std::fs::write(path.join("keep.txt"), "kept").expect("make it non-empty");
        let err = write_settings_json(&path, &serde_json::json!({ "steps": 3 })).expect_err("a directory cannot be replaced");
        assert!(matches!(err, SettingsWriteError::Write(_)), "{err:?}");
        assert_eq!(std::fs::read_to_string(path.join("keep.txt")).expect("the target is intact"), "kept");
        let entries: Vec<_> = std::fs::read_dir(&dir).expect("list the dir").map(|entry| entry.expect("an entry").file_name()).collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("engine_settings.json")], "the temp file was removed");
        std::fs::remove_dir_all(&dir).expect("remove the scratch dir");
    }

    /// A temp file that cannot even be created (a read-only directory) fails the write and
    /// leaves the old file intact. Skipped when the process can write there anyway (root).
    #[cfg(unix)]
    #[test]
    fn a_read_only_directory_fails_the_write_and_keeps_the_old_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ms_engine_settings_file_readonly_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the scratch dir");
        let path = dir.join("engine_settings.json");
        std::fs::write(&path, r#"{ "steps": 1 }"#).expect("the old file");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).expect("make the dir read-only");
        let probe = dir.join("probe");
        let skip = std::fs::write(&probe, "x").is_ok();
        let result = if skip { None } else { Some(write_settings_json(&path, &serde_json::json!({ "steps": 3 }))) };
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).expect("restore the permissions");
        match result {
            None => eprintln!("skipped: the read-only directory is writable for this user"),
            Some(result) => {
                assert!(matches!(result, Err(SettingsWriteError::Write(_))), "{result:?}");
                assert_eq!(read_settings_file(&path, 1, "test", parse_steps).document, Some(1), "the old file is intact");
                assert_eq!(std::fs::read_dir(&dir).expect("list the dir").count(), 1, "no temp file left behind");
            }
        }
        std::fs::remove_dir_all(&dir).expect("remove the scratch dir");
    }

    /// A frame's poll never blocks: nothing yet is `Pending`, an answer is `Landed`, a loader
    /// that ended without answering is `Lost`.
    #[test]
    fn a_poll_takes_the_load_without_blocking() {
        let (tx, rx) = mpsc::channel::<u32>();
        assert!(matches!(take_settings_load(&rx, None, "test"), SettingsLoadAnswer::Pending));
        tx.send(4).expect("the receiver is alive");
        assert!(matches!(take_settings_load(&rx, None, "test"), SettingsLoadAnswer::Landed(4)));
        drop(tx);
        assert!(matches!(take_settings_load(&rx, None, "test"), SettingsLoadAnswer::Lost));
    }

    /// The teardown wait takes a load that lands AFTER the wait began; a load that never
    /// answers within the bound stays `Pending` (the edit is then not written over an unread
    /// file); a lost loader is `Lost` at once.
    #[test]
    fn the_teardown_wait_takes_a_late_load_and_is_bounded() {
        let (tx, rx) = mpsc::channel::<u32>();
        let late_loader = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            tx.send(9).is_ok()
        });
        assert!(matches!(take_settings_load(&rx, teardown_load_wait(true), "test"), SettingsLoadAnswer::Landed(9)));
        assert!(late_loader.join().expect("the late loader thread ran"));

        let (hung_tx, hung_rx) = mpsc::channel::<u32>();
        assert!(matches!(take_settings_load(&hung_rx, Some(Duration::from_millis(20)), "test"), SettingsLoadAnswer::Pending));
        drop(hung_tx);
        assert!(matches!(take_settings_load(&hung_rx, teardown_load_wait(true), "test"), SettingsLoadAnswer::Lost));
    }

    /// Only an owed edit makes the teardown wait for the load: with nothing owed there is
    /// nothing a late load could protect.
    #[test]
    fn the_teardown_waits_only_while_an_edit_is_owed() {
        assert_eq!(teardown_load_wait(true), Some(SETTINGS_LOAD_TEARDOWN_WAIT));
        assert_eq!(teardown_load_wait(false), None);
    }

    /// This crate's own tests are a test process without the latch (`cfg!(test)`), and the
    /// test-only door arms the sticky latch another crate's test binary relies on, where
    /// `cfg!(test)` is false.
    #[test]
    fn a_test_process_never_touches_the_real_settings_files() {
        assert!(user_data_suppressed_by_tests());
        suppress_settings_files_for_tests();
        assert!(TEST_PROCESS_LATCH.load(Ordering::Acquire));
        assert!(user_data_suppressed_by_tests());
    }

    /// Polls `saver` at `now` until its write in flight answered (bounded).
    fn drain(saver: &mut SettingsSaver<u32>, now: Instant, dirty: &mut bool, settings: u32) {
        for _ in 0..2000 {
            saver.poll(now, SaveGate { dirty: &mut *dirty, loaded: true, blocked: false }, &settings, |err| err.to_string());
            if saver.rx.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("the settings writer never answered");
    }

    /// Waits (bounded) until `log` holds `expected`; a detached flush writes on its own.
    fn await_writes(log: &std::sync::Mutex<Vec<u32>>, expected: &[u32]) {
        for _ in 0..2000 {
            if log.lock().expect("the test log").as_slice() == expected {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(log.lock().expect("the test log").as_slice(), expected);
    }

    /// No write inside the quiet time; a change during it restarts it; a burst costs ONE
    /// write of the value it settled on; the wake-up names the end of the quiet time.
    #[test]
    fn a_burst_of_changes_is_written_once_after_the_quiet_time() {
        static WRITES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        fn record(value: &u32) -> Result<(), String> {
            WRITES.lock().map_err(|err| err.to_string())?.push(*value);
            Ok(())
        }
        let mut saver = SettingsSaver::new(record, "test");
        let mut dirty = true;
        let t0 = Instant::now();
        let half = SETTINGS_SAVE_DEBOUNCE / 2;
        fn gate(dirty: &mut bool) -> SaveGate<'_> {
            SaveGate { dirty, loaded: true, blocked: false }
        }
        assert_eq!(saver.wake_after(t0), None, "nothing seen yet");

        saver.poll(t0, gate(&mut dirty), &1, |err| err.to_string());
        assert!(saver.rx.is_none() && dirty, "no write inside the quiet time");
        assert_eq!(saver.wake_after(t0), Some(SETTINGS_SAVE_DEBOUNCE));

        // The dial moves on before the quiet time ended: it restarts.
        saver.poll(t0 + half, gate(&mut dirty), &2, |err| err.to_string());
        saver.poll(t0 + SETTINGS_SAVE_DEBOUNCE, gate(&mut dirty), &2, |err| err.to_string());
        assert!(saver.rx.is_none(), "the change restarted the quiet time");
        assert_eq!(saver.wake_after(t0 + SETTINGS_SAVE_DEBOUNCE), Some(half));

        let settled = t0 + half + SETTINGS_SAVE_DEBOUNCE;
        saver.poll(settled, gate(&mut dirty), &2, |err| err.to_string());
        assert!(saver.rx.is_some() && !dirty, "the settled value is written");
        assert_eq!(saver.wake_after(settled), Some(SAVE_IN_FLIGHT_POLL), "the GUI is woken for the answer");
        drain(&mut saver, settled, &mut dirty, 2);
        assert_eq!(WRITES.lock().expect("the test log").as_slice(), &[2], "one write, of the last value");
        assert_eq!(saver.wake_after(settled), None, "nothing waits any more");
        drop(saver);
        assert_eq!(WRITES.lock().expect("the test log").as_slice(), &[2], "nothing owed: no teardown write");
    }

    /// A failed write still retries after its backoff (not sooner, and the wake-up says so).
    #[test]
    fn a_failed_write_retries_after_the_backoff() {
        fn failing(_: &u32) -> Result<(), String> {
            Err("disk full".to_string())
        }
        let mut saver = SettingsSaver::new(failing, "test");
        let mut dirty = true;
        let t0 = Instant::now();
        let settled = t0 + SETTINGS_SAVE_DEBOUNCE;
        saver.poll(t0, SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &5, |err| err.to_string());
        saver.poll(settled, SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &5, |err| err.to_string());
        assert!(saver.rx.is_some());
        drain(&mut saver, settled, &mut dirty, 5);
        assert!(dirty && saver.failures == 1 && saver.error.as_deref() == Some("disk full"));
        assert_eq!(saver.wake_after(settled), Some(save_retry_delay(1)), "woken when the retry may run");
        saver.poll(settled + Duration::from_secs(1), SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &5, |err| err.to_string());
        assert!(saver.rx.is_none(), "no retry before the backoff");
        let retry = settled + save_retry_delay(1);
        saver.poll(retry, SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &5, |err| err.to_string());
        assert!(saver.rx.is_some(), "retried after the backoff");
        drain(&mut saver, retry, &mut dirty, 5);
        // Owed again after the second failure: the drop flush calls `failing`, which writes nothing.
    }

    /// Before the load and while blocked nothing is owed: no write, no wake-up, no flush.
    #[test]
    fn nothing_is_owed_before_the_load_or_while_blocked() {
        static WRITES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        fn record(value: &u32) -> Result<(), String> {
            WRITES.lock().map_err(|err| err.to_string())?.push(*value);
            Ok(())
        }
        let t0 = Instant::now();
        for (loaded, blocked) in [(false, false), (true, true)] {
            let mut saver = SettingsSaver::new(record, "test");
            let mut dirty = true;
            saver.poll(t0, SaveGate { dirty: &mut dirty, loaded, blocked }, &9, |err| err.to_string());
            saver.poll(t0 + SETTINGS_SAVE_DEBOUNCE, SaveGate { dirty: &mut dirty, loaded, blocked }, &9, |err| err.to_string());
            assert!(saver.rx.is_none() && dirty, "kept in memory, never written");
            assert_eq!(saver.wake_after(t0), None, "no wake-up loop for a write that cannot run");
        }
        // Every saver above was dropped; give a (wrong) detached flush time to show up.
        std::thread::sleep(Duration::from_millis(50));
        assert!(WRITES.lock().expect("the test log").is_empty());
    }

    /// Teardown flush: a value waiting out its quiet time is written after the drop, and one
    /// changed while a write was in flight lands AFTER that write.
    #[test]
    fn a_dropped_saver_flushes_the_value_it_still_owes() {
        static WRITES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        fn slow_record(value: &u32) -> Result<(), String> {
            // Slow enough that the drop below happens while this write is in flight.
            std::thread::sleep(Duration::from_millis(50));
            WRITES.lock().map_err(|err| err.to_string())?.push(*value);
            Ok(())
        }
        let t0 = Instant::now();
        let mut saver = SettingsSaver::new(slow_record, "test");
        let mut dirty = true;
        saver.poll(t0, SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &1, |err| err.to_string());
        drop(saver);
        await_writes(&WRITES, &[1]);

        let mut saver = SettingsSaver::new(slow_record, "test");
        let mut dirty = true;
        let settled = t0 + SETTINGS_SAVE_DEBOUNCE;
        saver.poll(t0, SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &2, |err| err.to_string());
        saver.poll(settled, SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &2, |err| err.to_string());
        assert!(saver.rx.is_some(), "the write of 2 is in flight");
        dirty = true;
        saver.poll(settled, SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &3, |err| err.to_string());
        drop(saver);
        await_writes(&WRITES, &[1, 2, 3]);
    }

    /// The teardown flush writes the owed value BEFORE it returns — also an edit no poll has
    /// seen yet — and leaves nothing for the drop; a second call finds nothing owed.
    #[test]
    fn the_teardown_flush_writes_the_owed_value_before_returning() {
        static WRITES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        fn record(value: &u32) -> Result<(), String> {
            WRITES.lock().map_err(|err| err.to_string())?.push(*value);
            Ok(())
        }
        let mut saver = SettingsSaver::new(record, "test");
        let mut dirty = true;
        saver.poll(Instant::now(), SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &1, |err| err.to_string());
        // The dial moved again in the close frame: drawn, never polled.
        saver.flush_blocking(SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &2);
        assert_eq!(WRITES.lock().expect("the test log").as_slice(), &[2], "the newest value, written synchronously");
        assert!(!dirty);
        saver.flush_blocking(SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &2);
        drop(saver);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(WRITES.lock().expect("the test log").as_slice(), &[2], "nothing owed any more: no second write");
    }

    /// A write in flight is awaited first, so the flushed value is renamed LAST.
    #[test]
    fn the_teardown_flush_waits_for_the_write_in_flight() {
        static WRITES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        fn slow_record(value: &u32) -> Result<(), String> {
            std::thread::sleep(Duration::from_millis(50));
            WRITES.lock().map_err(|err| err.to_string())?.push(*value);
            Ok(())
        }
        let t0 = Instant::now();
        let mut saver = SettingsSaver::new(slow_record, "test");
        let mut dirty = true;
        saver.poll(t0, SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &1, |err| err.to_string());
        saver.poll(t0 + SETTINGS_SAVE_DEBOUNCE, SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &1, |err| err.to_string());
        assert!(saver.rx.is_some(), "the write of 1 is in flight");
        dirty = true;
        saver.flush_blocking(SaveGate { dirty: &mut dirty, loaded: true, blocked: false }, &2);
        assert_eq!(WRITES.lock().expect("the test log").as_slice(), &[1, 2]);
        assert!(saver.rx.is_none() && !dirty);
    }

    /// Before the load landed and while blocked the teardown flush writes nothing.
    #[test]
    fn the_teardown_flush_respects_the_load_and_the_block() {
        static WRITES: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
        fn record(value: &u32) -> Result<(), String> {
            WRITES.lock().map_err(|err| err.to_string())?.push(*value);
            Ok(())
        }
        for (loaded, blocked) in [(false, false), (true, true)] {
            let mut saver = SettingsSaver::new(record, "test");
            let mut dirty = true;
            saver.flush_blocking(SaveGate { dirty: &mut dirty, loaded, blocked }, &7);
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(WRITES.lock().expect("the test log").is_empty());
    }
}
