/*
File: crates/ms-telemetry/src/worker.rs

Purpose:
The one background worker of the launch counter: the first `start` of the process spawns it,
it decides the static gates once (logging the closed one), waits 90 s, then runs a check every
hour while the process lives. A check runs only while a session is active (a main window is
open), holds the cross-process `telemetry.lock`, sends the due events one by one and records
each right after its `204`.

Key items:
- TelemetryConfig : what the root passes in (program version, `--no-telemetry`)
- start()         : activate the session; spawn the detached worker on the FIRST call only
- SessionGuard    : returned by `start`; dropping it ends the session (checks pause)
- run_check()     : one check over an injected transport, files and date (tested)
- CheckFiles      : the user-config document and the lock file of a check
- CheckEnd        : how a check ended, which decides whether the loop goes on

Notes:
- The worker is detached and only sleeps between checks: the process exit never waits for it,
  and a kill during a check is harmless (a record write is one atomic `user_config` update; an
  unrecorded `204` costs one extra count in the next process).
- Failure policy per check: transport error or `429` / `503` / unexpected status -> stop this
  check, nothing recorded, retry next hour; `400` / `413` / `415` -> warn once and stop the
  worker for this process; a failed record write -> stop the worker too (sending again in this
  process would count the same event twice).
- The user switch AND the session flag are read before every check and between events, so
  unticking the box stops the sending at once even if its save failed, and a process that
  outlives its window (Android keeps a cached process alive; a desktop update window runs
  after the main window) counts no day it was not used.
- Once per process: Android may run `android_main` -> `run_main_window` again for a re-created
  Activity; that `start` only re-activates the session and reuses the running worker.
- Cross-process: two copies sharing a data directory (a double launch, two "Open with" opens)
  would send the same due events at aligned ticks. The whole check (read -> send -> record)
  holds a non-blocking exclusive lock on `<data_dir>/telemetry.lock` (`File::try_lock`;
  created on first use, never deleted, empty); a busy lock skips that check. The static gates
  run first, so a source checkout never creates the file.
*/

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use chrono::{NaiveDate, Utc};
use ms_config::telemetry;
use ms_log::runtime_log;

use crate::gates::StaticGates;
use crate::payload::{self, Ping};
use crate::schedule::{self, Event};
use crate::transport::{PING_URL, PingAnswer, Transport, UreqTransport, classify};

/// Delay before the first check: keeps start-up network-quiet and lets a first-run user untick
/// the switch before anything is sent.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(90);
/// Interval between checks, so a session that spans days or months is still counted.
const CHECK_INTERVAL: Duration = Duration::from_hours(1);
/// File name, in `ms_config::data_dir()`, of the cross-process check lock (runtime artefact,
/// never in a release package; the root `.gitignore` allowlist leaves it untracked).
const LOCK_FILE_NAME: &str = "telemetry.lock";

/// The worker was spawned in this process (set by the first [`start`], never cleared).
static WORKER_STARTED: AtomicBool = AtomicBool::new(false);
/// A main window session is running: set by [`start`], cleared when its [`SessionGuard`] drops.
static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// What the root hands the counter.
#[derive(Debug, Clone, Copy)]
pub struct TelemetryConfig {
    /// The program version (`MS_APP_VERSION`; library crates cannot read it themselves).
    pub app_version: &'static str,
    /// `--no-telemetry` was given.
    pub no_telemetry_flag: bool,
}

/// How one check ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckEnd {
    /// Every due event was counted and recorded, or nothing was due, or the switch is off.
    Done,
    /// A transport failure or a retryable status stopped the check; nothing more was sent.
    RetryNextCheck,
    /// A client-side problem (request rejected as invalid, a count that could not be recorded)
    /// stops the counter for the rest of this process. An unreadable record is NOT one: that
    /// check is skipped ([`CheckEnd::RetryNextCheck`]).
    StopForProcess,
}

/// Marks a main-window session as running for the lifetime of the value: dropping it pauses
/// the counter's checks until the next [`start`]. The root holds it across `shell::run`.
#[derive(Debug)]
#[must_use = "dropping the guard ends the telemetry session at once"]
pub struct SessionGuard(());

impl Drop for SessionGuard {
    fn drop(&mut self) {
        SESSION_ACTIVE.store(false, Ordering::Relaxed);
    }
}

/// Starts a counted session: activates the session flag and, on the FIRST call of the process,
/// spawns the counter's worker (a later call, e.g. a re-created Android Activity, reuses it with
/// the first call's `config`). Returns at once: the gates are probed on the worker. A failed
/// thread spawn is logged and the counter stays off; nothing is reported to the user.
pub fn start(config: TelemetryConfig) -> SessionGuard {
    if begin_session(&WORKER_STARTED, &SESSION_ACTIVE) {
        let spawned = thread::Builder::new().name("telemetry".to_owned()).spawn(move || run_worker(config));
        if let Err(err) = spawned {
            runtime_log::log_warn(format!("[telemetry] worker thread could not be started, launch statistics are off for this session: {err}"));
        }
    } else {
        // `ms_log` has no debug level; one info line per re-entry is cheap.
        runtime_log::log_info("[telemetry] session re-activated; the worker of this process keeps running");
    }
    SessionGuard(())
}

/// Activates `active` and claims `started`: `true` when this call is the first one and must
/// spawn the worker. Atomic, so two racing callers never both spawn.
fn begin_session(started: &AtomicBool, active: &AtomicBool) -> bool {
    active.store(true, Ordering::Relaxed);
    !started.swap(true, Ordering::AcqRel)
}

/// Whether a main-window session is running (see [`SessionGuard`]).
fn session_active() -> bool {
    SESSION_ACTIVE.load(Ordering::Relaxed)
}

/// The worker body: gate decision, then the delayed hourly loop until the process ends or a
/// check says [`CheckEnd::StopForProcess`].
fn run_worker(config: TelemetryConfig) {
    let gates = StaticGates::probe(config.no_telemetry_flag, config.app_version);
    if let Some(reason) = gates.disabled_by() {
        runtime_log::log_info(format!("[telemetry] launch statistics are off for this process: {reason}"));
        if gates.platform_available && !gates.version_valid {
            runtime_log::log_warn(format!("[telemetry] program version '{}' does not match the counting server's grammar; nothing will be sent", config.app_version));
        }
        return;
    }
    if telemetry::current() {
        runtime_log::log_info(format!("[telemetry] launch statistics are on; first check in {} s", FIRST_CHECK_DELAY.as_secs()));
    } else {
        runtime_log::log_info("[telemetry] launch statistics are off by the user setting (Settings > General); checks continue in case it is turned on");
    }
    let transport = UreqTransport::new();
    let user_config = ms_config::user_config_path();
    let lock = ms_config::data_dir().join(LOCK_FILE_NAME);
    let files = CheckFiles { user_config: &user_config, lock: &lock };
    let may_send = || session_active() && telemetry::current();
    thread::sleep(FIRST_CHECK_DELAY);
    loop {
        let today = Utc::now().date_naive();
        match run_check(&files, config.app_version, today, &transport, &may_send) {
            CheckEnd::Done | CheckEnd::RetryNextCheck => {}
            CheckEnd::StopForProcess => return,
        }
        thread::sleep(CHECK_INTERVAL);
    }
}

/// The files one check touches.
#[derive(Debug, Clone, Copy)]
pub struct CheckFiles<'a> {
    /// The user-config document holding the `Telemetry` record.
    pub user_config: &'a Path,
    /// The cross-process lock file (created if missing, never deleted).
    pub lock: &'a Path,
}

/// One check: when `switch_on()` is true, takes the exclusive lock on `files.lock` without
/// waiting (busy: another process is checking, so this check is skipped), reads the
/// counted-event record from `files.user_config`, sends every event due on `today` (UTC) through
/// `transport` and records each right after the server counted it; the lock is held until the
/// check returns. `switch_on` is asked again before every event. `version` must already be valid
/// ([`payload::is_valid_version`]). Logs every failure with the event and its cause.
pub fn run_check(files: &CheckFiles<'_>, version: &str, today: NaiveDate, transport: &dyn Transport, switch_on: &dyn Fn() -> bool) -> CheckEnd {
    if !switch_on() {
        return CheckEnd::Done;
    }
    let Some(os) = payload::os_name() else {
        // Unreachable after the start gates; kept as a typed refusal instead of a panic.
        return CheckEnd::StopForProcess;
    };
    // Held (not read) until this function returns; closing the file releases the lock.
    let _lock = match try_lock_check(files.lock) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            // `ms_log` has no debug level; a busy lock means another copy is checking right now.
            runtime_log::log_info("[telemetry] check skipped: another process holds the telemetry lock");
            return CheckEnd::RetryNextCheck;
        }
        Err(err) => {
            runtime_log::log_info(format!("[telemetry] check skipped: the lock file {} could not be opened or locked: {err}", files.lock.display()));
            return CheckEnd::RetryNextCheck;
        }
    };
    let state = match telemetry::read_state(files.user_config) {
        Ok(state) => state,
        Err(err) => {
            // A malformed or unreadable config is the user's to fix; retrying later is safe.
            runtime_log::log_info(format!("[telemetry] check skipped: the counted-event record could not be read: {err:#}"));
            return CheckEnd::RetryNextCheck;
        }
    };
    for event in schedule::due_events(&state, today) {
        if !switch_on() {
            return CheckEnd::Done;
        }
        match send_one(transport, event, version, os) {
            SendResult::Counted => {}
            SendResult::Failed(end) => return end,
        }
        if let Err(err) = telemetry::persist_sent_mark(files.user_config, &schedule::sent_mark(event, today)) {
            runtime_log::log_warn(format!("[telemetry] the '{}' event was counted but could not be recorded; launch statistics stop for this session to avoid counting it twice: {err:#}", event.wire_name()));
            return CheckEnd::StopForProcess;
        }
    }
    CheckEnd::Done
}

/// Opens (creating it if missing, never truncating) the lock file and takes its exclusive lock
/// without waiting: `Ok(Some(file))` holds the lock until dropped, `Ok(None)` means another
/// holder has it.
///
/// # Errors
/// The file cannot be opened, or locking failed for another reason than contention.
fn try_lock_check(path: &Path) -> std::io::Result<Option<File>> {
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// The outcome of one ping.
enum SendResult {
    /// `204`.
    Counted,
    /// Anything else, already logged, with how the check ends.
    Failed(CheckEnd),
}

/// Sends one ping and logs any failure (event and status or error; no body, no URL query).
fn send_one(transport: &dyn Transport, event: Event, version: &str, os: &'static str) -> SendResult {
    let ping = Ping { event: event.wire_name(), version, os, arch: payload::arch_name() };
    let body = match ping.to_json() {
        Ok(body) => body,
        Err(err) => {
            runtime_log::log_warn(format!("[telemetry] the '{}' ping could not be serialized; launch statistics stop for this session: {err}", event.wire_name()));
            return SendResult::Failed(CheckEnd::StopForProcess);
        }
    };
    let status = match transport.post_json(PING_URL, &body) {
        Ok(status) => status,
        Err(err) => {
            runtime_log::log_info(format!("[telemetry] '{}' not sent, retrying at the next hourly check: {err}", event.wire_name()));
            return SendResult::Failed(CheckEnd::RetryNextCheck);
        }
    };
    match classify(status) {
        PingAnswer::Counted => SendResult::Counted,
        PingAnswer::RetryLater => {
            runtime_log::log_info(format!("[telemetry] '{}' not counted (HTTP {status}), retrying at the next hourly check", event.wire_name()));
            SendResult::Failed(CheckEnd::RetryNextCheck)
        }
        PingAnswer::Permanent => {
            runtime_log::log_warn(format!("[telemetry] the counting server rejected the '{}' ping (HTTP {status}); launch statistics stop for this session", event.wire_name()));
            SendResult::Failed(CheckEnd::StopForProcess)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::TransportError;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    /// A scripted transport: answers from a queue, records every body.
    struct Scripted {
        answers: RefCell<VecDeque<Result<u16, TransportError>>>,
        sent: RefCell<Vec<String>>,
    }

    impl Scripted {
        fn new(answers: Vec<Result<u16, TransportError>>) -> Self {
            Self { answers: RefCell::new(answers.into()), sent: RefCell::new(Vec::new()) }
        }

        fn events(&self) -> Vec<String> {
            self.sent
                .borrow()
                .iter()
                .filter_map(|body| serde_json::from_str::<serde_json::Value>(body).ok())
                .filter_map(|value| value["event"].as_str().map(str::to_owned))
                .collect()
        }
    }

    impl Transport for Scripted {
        fn post_json(&self, url: &str, body: &str) -> Result<u16, TransportError> {
            assert_eq!(url, PING_URL);
            self.sent.borrow_mut().push(body.to_owned());
            self.answers.borrow_mut().pop_front().unwrap_or(Err(TransportError { message: "script exhausted".into() }))
        }
    }

    /// No ping sent (typed, so a failing assertion prints what was sent).
    const NONE_SENT: [&str; 0] = [];

    fn today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 10).unwrap_or(NaiveDate::MIN)
    }

    /// A scratch directory with the paths of its user-config document and lock file.
    fn scratch_config() -> std::io::Result<(tempfile::TempDir, std::path::PathBuf, std::path::PathBuf)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(ms_config::USER_CONFIG_FILE);
        let lock = dir.path().join(LOCK_FILE_NAME);
        Ok((dir, path, lock))
    }

    fn on() -> bool {
        true
    }

    #[test]
    fn first_check_sends_all_three_and_records_them() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, path, lock) = scratch_config()?;
        let transport = Scripted::new(vec![Ok(204), Ok(204), Ok(204)]);
        assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &transport, &on), CheckEnd::Done);
        assert_eq!(transport.events(), ["install", "monthly", "daily"]);
        let body: serde_json::Value = serde_json::from_str(&transport.sent.borrow()[0])?;
        assert_eq!(body, serde_json::json!({"event": "install", "version": "367", "os": payload::os_name(), "arch": payload::arch_name()}));
        let state = telemetry::read_state(&path)?;
        assert!(state.install_sent);
        assert_eq!(state.last_daily.as_deref(), Some("2026-11-10"));
        assert_eq!(state.last_monthly.as_deref(), Some("2026-11"));
        // The same day again: nothing is due, nothing is sent.
        let again = Scripted::new(vec![]);
        assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &again, &on), CheckEnd::Done);
        assert_eq!(again.events(), NONE_SENT);
        Ok(())
    }

    #[test]
    fn a_retryable_answer_stops_the_check_and_keeps_the_event_unrecorded() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, path, lock) = scratch_config()?;
        let transport = Scripted::new(vec![Ok(204), Ok(429)]);
        assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &transport, &on), CheckEnd::RetryNextCheck);
        assert_eq!(transport.events(), ["install", "monthly"]);
        let state = telemetry::read_state(&path)?;
        assert!(state.install_sent);
        assert_eq!(state.last_monthly, None);
        assert_eq!(state.last_daily, None);
        // Next hour: the server is back; only what was not counted is sent.
        let later = Scripted::new(vec![Ok(204), Ok(204)]);
        assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &later, &on), CheckEnd::Done);
        assert_eq!(later.events(), ["monthly", "daily"]);
        Ok(())
    }

    #[test]
    fn transport_errors_and_503_retry_later() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, path, lock) = scratch_config()?;
        let offline = Scripted::new(vec![Err(TransportError { message: "connection refused".into() })]);
        assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &offline, &on), CheckEnd::RetryNextCheck);
        let down = Scripted::new(vec![Ok(503)]);
        assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &down, &on), CheckEnd::RetryNextCheck);
        assert_eq!(telemetry::read_state(&path)?, telemetry::TelemetryState::default());
        Ok(())
    }

    #[test]
    fn a_rejected_request_stops_the_counter_for_the_process() -> Result<(), Box<dyn std::error::Error>> {
        for status in [400, 413, 415] {
            let (_dir, path, lock) = scratch_config()?;
            let transport = Scripted::new(vec![Ok(status)]);
            assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &transport, &on), CheckEnd::StopForProcess, "{status}");
            assert_eq!(transport.events(), ["install"]);
            assert_eq!(telemetry::read_state(&path)?, telemetry::TelemetryState::default());
        }
        Ok(())
    }

    #[test]
    fn the_switch_is_obeyed_before_and_during_a_check() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, path, lock) = scratch_config()?;
        let off = || false;
        let transport = Scripted::new(vec![Ok(204)]);
        assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &transport, &off), CheckEnd::Done);
        assert_eq!(transport.events(), NONE_SENT);
        // Unticked after the first event: the rest is not sent.
        let asked = Cell::new(0_u32);
        let flips = || {
            asked.set(asked.get() + 1);
            asked.get() <= 2
        };
        let transport = Scripted::new(vec![Ok(204), Ok(204), Ok(204)]);
        assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &transport, &flips), CheckEnd::Done);
        assert_eq!(transport.events(), ["install"]);
        Ok(())
    }

    #[test]
    fn a_held_lock_skips_the_check_and_is_released_afterwards() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, path, lock) = scratch_config()?;
        // Another holder (a second open file description, as another process would have).
        let other = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock)?;
        other.try_lock()?;
        let transport = Scripted::new(vec![Ok(204)]);
        assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &transport, &on), CheckEnd::RetryNextCheck);
        assert_eq!(transport.events(), NONE_SENT);
        other.unlock()?;
        // The check releases its own lock when it returns.
        let transport = Scripted::new(vec![Ok(204), Ok(204), Ok(204)]);
        assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &transport, &on), CheckEnd::Done);
        assert_eq!(transport.events(), ["install", "monthly", "daily"]);
        assert!(other.try_lock().is_ok(), "run_check must release the lock when it returns");
        Ok(())
    }

    #[test]
    fn only_the_first_session_spawns_the_worker() {
        let started = AtomicBool::new(false);
        let active = AtomicBool::new(false);
        assert!(begin_session(&started, &active));
        assert!(active.load(Ordering::Relaxed));
        // The session ended (guard dropped), then a re-created Activity starts again.
        active.store(false, Ordering::Relaxed);
        assert!(!begin_session(&started, &active));
        assert!(active.load(Ordering::Relaxed));
    }

    #[test]
    fn an_unreadable_record_skips_the_check_without_sending() -> Result<(), Box<dyn std::error::Error>> {
        let (_dir, path, lock) = scratch_config()?;
        std::fs::write(&path, "{ not json")?;
        let transport = Scripted::new(vec![Ok(204)]);
        assert_eq!(run_check(&CheckFiles { user_config: &path, lock: &lock }, "367", today(), &transport, &on), CheckEnd::RetryNextCheck);
        assert_eq!(transport.events(), NONE_SENT);
        // The malformed document was not touched.
        assert_eq!(std::fs::read_to_string(&path)?, "{ not json");
        Ok(())
    }
}
