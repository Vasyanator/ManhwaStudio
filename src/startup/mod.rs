/*
FILE OVERVIEW: src/startup/mod.rs
Native process startup of the `manhwastudio_rs` package (the whole module is compiled out on
wasm32; `lib.rs` declares it behind one `cfg(not(target_arch = "wasm32"))`). `lib.rs::native_main`
(desktop binary and the Android `android_main`) calls `run_native`, which runs the startup
sequence below in this exact order. Every `eframe::NativeOptions` built under this module sets
`android_app` from `window_geometry::android_app::current()` on Android (compiled out elsewhere).

Main flow (`run_native`): parse -> `mode::decide` (the ONE run-mode decision, pure and
table-tested) -> match on the `RunMode`:
- Usage error (`service_flags.rs`), the elevated system-registration helper and the
  Stable-Diffusion.cpp worker process (`--sdcpp-worker`, `ms_sdcpp::worker`; no session log)
  exit before any other side effect; a self-update refused for lack of `InstalledCopyManagement` only reports and
  returns. Their localized report runs the storage-mode probe first (the process's first document
  access, `services::init_full` rule (a)), then reads `user_config` for the UI language.
- Every other mode first runs `init_minimal` (startup workers from `os_integration.rs`: the stale
  single-image scratch sweep and, unless `--ignore-installed`, the Linux desktop entry; IPC
  version, isolated backend socket, trace). The Windows service flags (Start Menu shortcut,
  uninstall) then run and return.
- `--check-venv` and the main run then run `services::init_full`, the ONE owner of the
  startup-order contract: the process-global settings (storage mode first, locale, UI scale,
  autosave policy, secondary windows; config seeds in `seed.rs`), returning `ProcessServices`.
  `--check-venv` is terminal.
- The main run (`run_main`): `--continue-update` / `--update` windows first, then either
  `--test-launcher` (the main window in test mode, own title / app id; any exit quits) or the
  default: the AI backend supervisor with the process's `LocalAiAvailability` (`--no-ai`
  switches off the Python backend and native ONNX), the images another app delivered at startup
  (Android Share / "Open with", `shell::incoming::cold_start_target`, pre-window),
  `resolve_start` (`routing.rs`), the anonymous launch counter's worker (`ms_telemetry::start`,
  `--no-telemetry` passed in), then `shell::run` — the ONE main window (`src/shell/`) on the
  launcher or the studio. Once `shell::run` returns (the window is closed) the background
  settings writes are waited for, bounded (`wait_for_settings_writes_after_window`). A launcher
  "Update" request runs the update window after the main window has closed.

Key items: `run_native`, `init_minimal`, `run_main`, `HOST_VERSION`, `launcher_host` and the
one file-log init (`init_startup_logging_best_effort`, right after the mode decision: rotation in
the main run only, appending in the other service modes, nothing for the helper and the worker;
the trace log in `init_minimal` follows the same decision). Every file log of the process lives
in its `ms_log::log_slot` (a second process on the same data directory writes `last.2.log` & co.).

Submodules: `mode` (the run-mode decision), `routing` (where the main window starts, update
routing), `service_flags` (usage-error report, the registration helper, `--check-venv`),
`prompts` (pre-window prompt windows and the startup error box), `seed` (config-driven
process-global seeds), `services` (`ProcessServices`, `init_full` and the startup-order
contract), `os_integration` (startup workers touching OS state). See `MODULE_README.md` for the startup-order contract.
*/

mod mode;
mod os_integration;
mod prompts;
mod routing;
mod seed;
mod service_flags;
mod services;

#[cfg(target_os = "linux")]
use os_integration::install_linux_desktop_integration_async;
use os_integration::spawn_stale_scratch_sweep;
use routing::{installed_copy_management_available, resolve_start, run_launcher_requested_update, update_check_enabled};
use mode::{MainMode, MainRun, PlatformFacts, RunMode, ServiceMode, StartupLogging, UpdatePrelude, decide, startup_logging};
use service_flags::{exit_with_usage_error, report_self_update_refused, run_check_venv_flow, run_system_registration_helper};
use services::{ProcessServices, init_full};

use crate::args::Cli;
#[cfg(target_os = "windows")]
use crate::installer::install as launcher_install;
use crate::installer::update::UpdateWindowOutcome;
use crate::{backend_ipc, config, installer, launcher, runtime_log, shell, trace, trace_log};
use clap::Parser;
#[cfg(target_os = "windows")]
use std::path::Path;

/// The application's own version, handed to `ms-installer` at its entry points.
///
/// It cannot be read inside that crate: `MS_APP_VERSION` is a `rustc-env` that `build.rs`
/// emits for this crate only (and `env!("CARGO_PKG_VERSION")` compiled there would yield the
/// LIBRARY's version). It is the one program version — displayed, compared against release
/// tags and handed to other processes (`crates/ms-config/src/version_format.rs` file header).
const HOST_VERSION: ms_installer::HostVersion = ms_installer::HostVersion { version: env!("MS_APP_VERSION") };

/// The process facts the launcher needs from startup: `--ignore-installed` (the System
/// registration tab is read-only and its warnings silent) and this build's version, which a
/// written Uninstall entry carries as `DisplayVersion`.
fn launcher_host(ignore_installed: bool) -> launcher::state::LauncherHost {
    launcher::state::LauncherHost { ignore_installed, version_core: HOST_VERSION.version }
}

/// The whole native startup sequence, called only by `lib.rs::native_main`, which logs how it
/// ended: parse the command line, decide the run mode ONCE (`mode::decide`, pure and
/// table-tested), then run that mode. Each match arm performs exactly the process-wide side
/// effects its mode needs, in the contract order (see `MODULE_README.md`): only the storage-mode
/// probe (inside their report, `service_flags::install_early_diagnostic_locale`) for the usage
/// error, the registration helper and the refused self-update, `init_minimal` for the Windows
/// service flags,
/// `init_minimal` + `init_full` for `--check-venv` and the main run. Service flags may end the
/// process directly (`std::process::exit`) with their own exit code instead of returning.
///
/// # Errors
/// A fatal startup error: an invalid CLI open target, a failed installer / update / prompt
/// window, unreadable user settings, or a main-window failure.
pub(crate) fn run_native() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let mode = decide(&cli, PlatformFacts::current());
    // The file logs are opened once, right after the (pure) mode decision, per
    // `mode::startup_logging`:
    // - The elevated system-registration helper never opens a file log: it runs while the
    //   launcher that started it still writes `last.log` (on Windows it also holds the file
    //   open). It reports every outcome in its result file and the launcher logs them
    //   (`runtime_log` lines are dropped before init). The sd.cpp worker (`--sdcpp-worker`)
    //   skips it for the same reason: it runs next to the app that started it, and its
    //   diagnostics reach the app's log through its stderr. The skip is keyed on the flags
    //   themselves, so a usage error that includes one also runs without the file log.
    // - Every other service mode APPENDS to the current `last.log` and rotates nothing: it is
    //   no session of its own, and a rotation would push the previous session's `last.log` /
    //   `memory-last.log` away (run-dev runs `--check-venv` before every start).
    // - Only the main run (update preludes, test launcher, main window) rotates.
    // The CLI is parsed before this; a clap usage error exits there without touching the logs.
    // Every log of this process (session, memory, trace) goes to the files of its log slot
    // (`ms_log::log_slot`): a second app process on the same data directory gets
    // `last.2.log` / `trace-last.2.log` / ... instead of rotating the first one's files.
    let logging = startup_logging(&cli, &mode);
    let waited_for_main_slot = take_main_log_slot_for_continued_update(&cli, logging);
    init_startup_logging_best_effort(logging);
    if let Some(waited) = waited_for_main_slot
        && let Some(slot) = ms_log::log_slot::process_slot()
        && slot.index() > 1
    {
        runtime_log::log_info(format!(
            "[startup] --continue-update: the main log slot was still held after waiting {} ms for the previous process to exit; this session logs into slot {}",
            waited.as_millis(),
            slot.index()
        ));
    }
    match mode {
        // Decided FIRST (top of the precedence): several service flags below (Start Menu
        // shortcut, uninstall, update continuation) act on an installed copy immediately, so an
        // impossible combination must be rejected before any of them can run.
        RunMode::Service(ServiceMode::UsageError(conflicts)) => exit_with_usage_error(&conflicts),
        // The elevated system-registration helper (a short-lived admin process the launcher
        // starts through UAC) does its batch and exits here, BEFORE every other startup side
        // effect (scratch sweep, desktop entry, backend socket): an elevated process must do
        // nothing else.
        RunMode::Service(ServiceMode::RegistrationHelper) => std::process::exit(run_system_registration_helper(&cli)),
        // The Stable-Diffusion.cpp worker: a child process of the app that loads the sd.cpp
        // library (so a library abort never takes the editor down) and serves frames on its
        // stdin / stdout. Like the helper it runs before every other startup side effect.
        #[cfg(not(target_os = "android"))]
        RunMode::Service(ServiceMode::SdCppWorker) => std::process::exit(ms_sdcpp::worker::run_worker_main()),
        // Android builds do not link `ms-sdcpp` (no sd.cpp runtime there); nothing starts a
        // worker on Android, so the flag is a broken contract, reported instead of panicking.
        #[cfg(target_os = "android")]
        RunMode::Service(ServiceMode::SdCppWorker) => anyhow::bail!("the Stable-Diffusion.cpp worker is not available on Android"),
        #[cfg(target_os = "windows")]
        RunMode::Service(ServiceMode::WindowsStartMenuShortcut { install_dir, continuation }) => {
            init_minimal(&cli, logging);
            run_windows_start_menu_shortcut(&install_dir, continuation)
        }
        #[cfg(target_os = "windows")]
        RunMode::Service(ServiceMode::WindowsUninstall { continuation, signal_file }) => {
            init_minimal(&cli, logging);
            run_windows_uninstall(continuation, signal_file.as_deref())
        }
        // Off Windows `decide` turns every Windows-only flag into a usage error, so these modes
        // cannot be decided here; the arm only keeps the match exhaustive and reports a broken
        // contract instead of panicking.
        #[cfg(not(target_os = "windows"))]
        RunMode::Service(mode @ (ServiceMode::WindowsStartMenuShortcut { .. } | ServiceMode::WindowsUninstall { .. })) => {
            anyhow::bail!("internal error: the Windows-only startup mode {mode:?} was decided on a non-Windows build")
        }
        // Environment check mode terminates the process: it must never fall through into the
        // launcher, the studio, or the AI backend supervisor. `process::exit` is used instead
        // of returning, because callers (run-dev scripts) branch on an EXACT code and an
        // `anyhow` error return would collapse every outcome into the generic failure exit
        // plus a printed backtrace-style message. It runs after the full seeding on purpose:
        // `venv_check` reads `General.ai_install_type`, which the startup auto-detection fills.
        RunMode::Service(ServiceMode::CheckVenv) => {
            init_minimal(&cli, logging);
            init_full(&cli)?;
            std::process::exit(run_check_venv_flow(&config::program_dir()));
        }
        // Refused like a launcher-requested update on such a build
        // (`routing::run_launcher_requested_update`): logged (plus one stderr line for the CLI
        // user), no window, a normal return. Only the storage-mode probe of its localized report
        // runs; no other process-wide state is set up for it.
        RunMode::Service(ServiceMode::SelfUpdateRefused) => {
            report_self_update_refused(&cli);
            Ok(())
        }
        RunMode::Main(run) => {
            init_minimal(&cli, logging);
            let services = init_full(&cli)?;
            run_main(&cli, run, services)
        }
    }
}

/// The process-wide side effects every mode past the registration helper needs, in order:
/// stale scratch sweep (worker), Linux desktop entry (worker, not under `--ignore-installed`),
/// the IPC studio version, the isolated backend socket name (`--ignore-installed`), trace init.
/// The trace log follows `logging` like the session log: rotated in the main run, appended in
/// a service run, never opened for `Skip`. Touches no owned document.
fn init_minimal(cli: &Cli, logging: StartupLogging) {
    // Deletes single-image scratch sessions left behind by crashed runs. Lock-guarded, so a
    // session of another running instance is never touched; fire-and-forget on a worker.
    spawn_stale_scratch_sweep();
    // Desktop integration writes into the user's shared XDG data tree. It creates the entry
    // when missing and refreshes only an entry of THIS copy (another copy's entry is never
    // taken over); a run from a source checkout (`--ignore-installed`) does not touch it at
    // all, so this runs only after the CLI is known.
    #[cfg(target_os = "linux")]
    if !cli.ignore_installed {
        install_linux_desktop_integration_async();
    }
    // Hand the IPC crate this program's version (`MS_APP_VERSION`). It cannot read it itself —
    // that env var exists only for the root crate, and `env!("CARGO_PKG_VERSION")` compiled
    // inside `ms-backend-ipc` yields that crate's `0.1.0` — and the
    // handshake log line exists precisely to make a mixed installation visible in
    // `last.log`, so a wrong number there defeats its only purpose. Diagnostic only: it
    // never reaches the wire. Seeded before any backend client exists; read-only afterwards.
    backend_ipc::set_studio_version(HOST_VERSION.version);
    // Give this copy its own backend socket so a dev build and an installed copy can run
    // side by side without adopting each other's Python backend. Seeded before any
    // backend client or supervisor exists; read-only afterwards.
    if cli.ignore_installed {
        let socket_name = backend_ipc::seed_isolated_backend_socket_name(&config::program_dir());
        runtime_log::log_info(format!(
            "[startup] --ignore-installed: isolated backend socket name '{socket_name}'"
        ));
    }
    let trace_init = match logging {
        StartupLogging::Rotate => trace::init_trace(&config::data_dir(), cli.trace),
        // A service run is no session of its own: rotating would push the running session's
        // `trace-last.log` into `trace-previous.log`.
        StartupLogging::Append => trace::init_trace_appending(&config::data_dir(), cli.trace),
        // No mode that reaches here skips its file logs today (the helper and the sd.cpp worker
        // exit before `init_minimal`); a skipped run opens no trace file either.
        StartupLogging::Skip if cli.trace => Err("this run opens no file log".to_string()),
        StartupLogging::Skip => Ok(()),
    };
    if let Err(err) = trace_init {
        eprintln!("failed to initialize tracing: {err}");
    }
    if let Some(files) = trace::trace_log_files() {
        runtime_log::log_info(format!("trace log file: last='{}'", files.last.display()));
    }
    trace_log!(
        trace::cat::STARTUP,
        "tracing enabled, args: project={:?} images={:?} no_ai={} update={} test_launcher={} trace={}",
        cli.project,
        cli.image_args(),
        cli.no_ai,
        cli.update,
        cli.test_launcher,
        cli.trace
    );
}

/// `--create-start-menu-shortcut-install-dir` (Windows): creates the all-users Start Menu
/// shortcut of the copy in `install_dir`, relaunching elevated unless `continuation`.
///
/// # Errors
/// The installer's localized failure text.
#[cfg(target_os = "windows")]
fn run_windows_start_menu_shortcut(install_dir: &Path, continuation: bool) -> anyhow::Result<()> {
    launcher_install::run_windows_create_start_menu_shortcut_for_install(install_dir, continuation).map_err(anyhow::Error::msg)
}

/// `--uninstall` (Windows): uninstalls the running copy, relaunching elevated unless
/// `continuation`; the outcome is also written to `signal_file` when given.
///
/// # Errors
/// The installer's localized failure text.
#[cfg(target_os = "windows")]
fn run_windows_uninstall(continuation: bool, signal_file: Option<&Path>) -> anyhow::Result<()> {
    launcher_install::run_windows_uninstall_from_current_exe(continuation, signal_file).map_err(anyhow::Error::msg)
}

/// The main run after the full seeding: each update-window prelude in order (an `Exit` outcome
/// ends the process, any other falls through), then the test launcher or the main window.
///
/// # Errors
/// A failed update window, test-launcher or main window, an invalid CLI open target, or a
/// failed startup prompt (`resolve_start`).
fn run_main(cli: &Cli, run: MainRun, services: ProcessServices) -> anyhow::Result<()> {
    for prelude in run.preludes {
        // `--update` / `--continue-update` (like every other installed-copy flag) can no longer
        // arrive together with `--ignore-installed`: `decide` made that a usage error.
        let outcome = match prelude {
            UpdatePrelude::ContinueUpdate => installer::update::run_continue_update_window(HOST_VERSION),
            UpdatePrelude::Update => installer::update::run_update_window(cli.test_ver_check, HOST_VERSION),
        }
        .map_err(anyhow::Error::msg)?;
        if outcome == UpdateWindowOutcome::Exit {
            return Ok(());
        }
    }
    match run.main {
        MainMode::TestLauncher => run_test_launcher(cli, services),
        MainMode::Main => run_main_window(cli, services),
    }
}

/// `--test-launcher`: the main window in test mode with its own AI backend supervisor.
///
/// # Errors
/// A main-window failure.
fn run_test_launcher(cli: &Cli, services: ProcessServices) -> anyhow::Result<()> {
    let supervisor = services.start_ai_backend_supervisor();
    // Test mode routes nowhere: the shell quits on any launcher exit.
    let exit = shell::run(shell::ShellConfig {
        initial: shell::InitialScreen::Launcher,
        user_settings: services.user_settings,
        ai_backend: supervisor.handle(),
        host: services.host,
        test_mode: true,
        update_check: update_check_enabled(cli.ignore_installed, installed_copy_management_available()).then_some(cli.test_ver_check),
        incoming_error: None,
    });
    wait_for_settings_writes_after_window();
    let exit = exit?;
    runtime_log::log_info(format!("[startup] --test-launcher window closed ({exit:?})"));
    Ok(())
}

/// The default mode: AI backend supervisor, cold-start delivered images, the startup prompts
/// (`resolve_start`), the ONE main window, then a launcher-requested update window.
///
/// # Errors
/// An invalid CLI open target, a failed startup prompt or installer window, a main-window
/// failure, or a failed launcher-requested update.
fn run_main_window(cli: &Cli, services: ProcessServices) -> anyhow::Result<()> {
    // The single Python AI backend is owned here, above the main window, so it starts with the
    // launcher (per the autostart toggle) and survives every switch between the launcher and the
    // studio. Dropped (which stops the process + probe) on any return.
    let ai_backend_supervisor = services.start_ai_backend_supervisor();
    let ai_backend = ai_backend_supervisor.handle();
    let ProcessServices { user_settings, host, .. } = services;

    // Images another app handed over before (or by) starting the process (Android Share / "Open
    // with"): taken once, before the main window exists — the documented pre-window exception to
    // "no JNI on the GUI thread" (`ms_platform::incoming::init`). It also binds the warm-delivery
    // wake-up the main window polls. Nothing outside Android.
    let (incoming_target, incoming_error) = shell::incoming::cold_start_target();
    // The startup prompts (installer continuation, missing environment, Windows existing
    // install) run ONCE here, as their own windows, before the main window exists.
    let Some(start) = resolve_start(cli, incoming_target)? else {
        return Ok(());
    };
    // The anonymous launch counter: only a run that reaches the main window counts, never the
    // service modes, `--check-venv` or a start the prompts ended. Its worker decides the static
    // gates and waits before its first check, so this returns at once. The guard keeps the
    // session active while the main window lives and is dropped right after it closed (an error
    // from `shell::run` included), so a process that outlives its window (the update window
    // after it, a cached Android process) counts nothing more. A re-created Android Activity
    // comes back through here and re-activates the same worker.
    let telemetry_session = ms_telemetry::start(ms_telemetry::TelemetryConfig { app_version: env!("MS_APP_VERSION"), no_telemetry_flag: cli.no_telemetry });
    // The ONE main window: launcher and studio are its screens, switched in place. The launcher
    // shows the storage reconciliation's progress; a direct `--project` or image start defers it
    // to the studio screen, after the load.
    let exit = shell::run(shell::ShellConfig {
        initial: start.initial,
        user_settings,
        ai_backend,
        host,
        test_mode: false,
        update_check: start.update_check.then_some(cli.test_ver_check),
        incoming_error,
    });
    drop(telemetry_session);
    wait_for_settings_writes_after_window();
    let exit = exit?;
    match exit {
        shell::ShellExit::Quit => Ok(()),
        shell::ShellExit::StartUpdate => run_launcher_requested_update(cli),
    }
}

/// Upper bound of the exit wait for queued background `user_config` writes. A write is one small
/// locked read-modify-write; the bound only stops a stuck disk from hanging the exit.
const SETTINGS_WRITES_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Waits (bounded, [`SETTINGS_WRITES_EXIT_WAIT`]) for the settings writes the screens handed to
/// background threads (`ms_settings_ui::pending_config_writes`: General pane, launcher last
/// selection) once the main window has CLOSED, on every return of `shell::run`. Blocking here is
/// the documented exception to the GUI-thread rule: the window and its event loop are gone, no
/// frame is left to keep responsive, and returning first would let the process exit with those
/// writes unwritten. A timeout is logged by the wait itself.
fn wait_for_settings_writes_after_window() {
    // The result only says whether all landed; a timeout is already logged and the exit goes on.
    ms_settings_ui::pending_config_writes::wait_for_pending_config_writes(SETTINGS_WRITES_EXIT_WAIT);
}

/// Opens the file logs as `logging` says ([`StartupLogging`], decided by
/// `mode::startup_logging`), and logs where their files are. Called ONCE per process, by
/// `run_native` right after the mode decision, so no later window re-opens or re-announces them.
/// The files are those of this process's log slot (`ms_log::log_slot`, taken by the first init):
/// slot 1 owns `last.log` & co.; while another app process holds it, this one writes
/// `last.2.log` & co. (each slot rotates only its own pair).
/// - `Rotate` (main run): the session log (`last.log` -> `previous.log`) and the memory log
///   (`memory-last.log` -> `memory-previous.log`) of the slot.
/// - `Append` (other service modes): only the session log, appended to the slot's current
///   `last.log`; the memory log stays closed (no service mode runs a large model) and untouched.
/// - `Skip`: nothing, and the runtime root is not resolved here either.
///
/// A session-log failure (including "every log slot is held by another process") is printed
/// to stderr and startup continues without any file log (the memory log is then not opened
/// either); a memory-log failure is a WARN in `last.log` and only the memory entries are lost.
fn init_startup_logging_best_effort(logging: StartupLogging) {
    match logging {
        StartupLogging::Skip => return,
        StartupLogging::Append => {
            let log_dir = config::data_dir();
            if let Err(err) = runtime_log::init_session_logs_appending(&log_dir) {
                eprintln!("[runtime-log] failed to initialize logging: {err}");
                return;
            }
            if let Some(files) = runtime_log::session_log_files() {
                runtime_log::log_info(format!("session log file (service run, appending, no rotation): last='{}'", files.last.display()));
            }
        }
        StartupLogging::Rotate => {
            let log_dir = config::data_dir();
            if let Err(err) = runtime_log::init_session_logs(&log_dir) {
                eprintln!("[runtime-log] failed to initialize logging: {err}");
                return;
            }
            if let Err(err) = ms_log::memory_log::init_memory_log(&log_dir) {
                runtime_log::log_warn(format!("[startup] memory log unavailable, memory forecast entries are dropped this session: {err}"));
            }
            if let Some(session) = runtime_log::session_log_files() {
                let memory = ms_log::memory_log::memory_log_files();
                runtime_log::log_info(format!(
                    "session log files: last='{}', previous='{}', memory last='{}', memory previous='{}'",
                    session.last.display(),
                    session.previous.display(),
                    memory.map_or_else(|| "-".to_string(), |files| files.last.display().to_string()),
                    memory.map_or_else(|| "-".to_string(), |files| files.previous.display().to_string())
                ));
            }
        }
    }
    log_slot_facts();
}

/// How long `--continue-update` waits for the previous process to release the main log slot.
const CONTINUE_UPDATE_MAIN_SLOT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// For `--continue-update` (the same session continued by a new process: on unix the old process
/// spawns it and then exits), takes this process's log slot waiting up to
/// [`CONTINUE_UPDATE_MAIN_SLOT_WAIT`] for slot 1, so the session keeps `last.log` instead of
/// landing in `last.2.log` because the old process is still exiting. Runs in `run_native` before
/// any window exists, so the bounded block delays no frame. Returns the wait bound when it
/// applied (for the INFO line after logging is open), `None` otherwise. A failure is only
/// printed: the normal log init that follows retries and reports it.
fn take_main_log_slot_for_continued_update(cli: &Cli, logging: StartupLogging) -> Option<std::time::Duration> {
    match logging {
        StartupLogging::Skip => return None,
        StartupLogging::Append | StartupLogging::Rotate => {}
    }
    if !cli.continue_update {
        return None;
    }
    if let Err(err) = ms_log::log_slot::acquire_process_slot_waiting_for_main(&config::data_dir(), CONTINUE_UPDATE_MAIN_SLOT_WAIT) {
        eprintln!("[runtime-log] failed to take a log slot: {err}");
    }
    Some(CONTINUE_UPDATE_MAIN_SLOT_WAIT)
}

/// Logs the facts of this process's log slot that a reader of the files needs: that another app
/// process holds the main names (this one writes the `.N` files), or that the slot is held
/// WITHOUT a lock (a file system without file locks), in which case two processes may rotate
/// each other's logs again.
fn log_slot_facts() {
    let Some(slot) = ms_log::log_slot::process_slot() else {
        return;
    };
    if slot.index() > 1 {
        runtime_log::log_info(format!(
            "[startup] another app process is writing the logs in '{}'; this process writes its own files with the suffix '.{}' (log slot {} of {})",
            slot.log_dir().display(),
            slot.index(),
            slot.index(),
            ms_log::log_slot::MAX_LOG_SLOTS
        ));
    }
    if let Some(warning) = slot.lock_warning() {
        runtime_log::log_warn(format!("[startup] log slot lock unavailable: {warning}"));
    }
}
