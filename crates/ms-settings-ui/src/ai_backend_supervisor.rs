/*
FILE OVERVIEW: crates/ms-settings-ui/src/ai_backend_supervisor.rs
App-global supervisor that owns the lifecycle of the single Python AI backend
process (`ai_backend.py`) and the shared health/device probe.

Why this lives above launcher and studio:
the launcher and the studio are screens of one main window (`src/shell/`) whose screens are
built and dropped on every switch, and the startup prompt windows run before it. Owned by a
screen, the backend would die on every studio->launcher switch and could never be used from
the launcher. The supervisor is created once in `run_main()` before the main window and shut
down only when the whole app exits, so the backend persists across switches and both UIs
can drive it through a cloneable [`AiBackendHandle`].

Main types:
- `AiBackendProcessSnapshot`: thread-safe process state (running/status/logs/autostart).
- `AiBackendProcessCommand`: control messages for the process worker thread.
- `AiBackendHandle`: cloneable handle the launcher and studio settings UIs talk to
  (process control + health snapshot + device-probe commands), carrying the process's
  `LocalAiAvailability` (`local_ai`: `--no-ai` switches off the backend and native ONNX; the
  platform decides independently). An off backend gets no worker and no probe, only the fixed
  `AiBackendHealthSnapshot::unavailable` snapshot.
- `AiBackendSupervisor`: owns the worker thread + probe thread; built once in `run_main`
  (`start_with_autostart_gate` there, so autostart waits for storage-mode conversions).
- `AutostartGate` / `AutostartDeferral`: the one-shot, gate-deferred autostart polled on the
  worker tick; a user Start/Restart/Stop or autostart-off cancels it.
- `settle_start_watch`: the process worker's "backend starting" fact
  (`ai_backend_capabilities::set_backend_starting`): an armed autostart, or a launch until the
  first connect the health snapshot reports after it, a failed launch, an exit, a Stop or
  `BACKEND_START_WATCH_DEADLINE` (180 s).
- `check_backend_spawnable` / `BackendSpawnBlocker` (native-only): the spawn preconditions
  (platform has a Python backend first, then the disk checks),
  silent, shared by the spawn and by inspection callers (settings checks).
- Maintenance lease (types and pure state in `ai_backend_maintenance.rs`):
  `AiBackendHandle::acquire_maintenance` stops the own backend and holds every Start / Restart /
  autostart until the lease drops; the worker enforces it (`maintenance_refuses`,
  `apply_acquire_maintenance`, `apply_release_maintenance`) and mirrors the holder into the
  snapshot, which `AiBackendHandle::start_refusal` reads for the UI.

Notes:
- The backend speaks the framed multiplexed IPC protocol over a per-platform
  transport (see `backend_ipc::transport`):
    * unix: AF_UNIX socket from `backend_ipc::backend_socket_path()`; the worker
      launches `ai_backend.py` with `--socket <path>` and the client dials the
      same path.
    * windows: loopback WebSocket. The worker mints a random token and launches
      the backend with `--transport ws --ws-port 0 --ws-token <token>`; the child
      binds an ephemeral 127.0.0.1 port and prints exactly one
      `MS_BACKEND_WS_PORT=<port>` line to stdout. The stdout reader parses that
      line and publishes the endpoint via `backend_ipc::set_ws_endpoint(port,
      token)`, which `current_backend_endpoint()` then hands to the client. The
      token is never written to any log.
- `start_ai_backend_process` is the single spawn point; its preconditions (script present,
  payload with `docstore.py` per KG-017, a resolvable interpreter) are owned by
  `check_backend_spawnable` / `BackendSpawnBlocker`, which inspection callers also use.
- Process manager/status/output lines are mirrored into runtime file logs via
  `ms_log::runtime_log`.
- Backend log forwarding: the supervisor installs the process-wide remote-log sink of
  `ms_backend_ipc` at start and mints a fresh launch id before every spawn (`--launch-id`), so
  the client's `hello` tells the backend whether it is OUR child. A backend the app did not
  spawn — started by hand or left over — forwards its `logging` records over IPC into a bounded
  drop-oldest sink (`REMOTE_LOG_BUFFER_CAPACITY`); the process worker drains it each tick into
  `append_process_log` as `[remote] …` lines, including a line for the records the sink had to
  drop. The feature is platform-neutral code but effectively unix/macOS: on Windows the endpoint
  (port + token) is published only by our own child, so an external backend cannot be reached at
  all.
*/

use ms_backend_ipc as backend_ipc;
use ms_config as config;
// The Python backend PROCESS (spawn/stop via `std::process` + `python_manager`) is
// native-only; the handle/snapshot types and autostart persistence stay
// target-neutral so shared UI/launcher call sites compile on wasm.
#[cfg(not(target_arch = "wasm32"))]
use ms_sysprobe::python_manager;
#[cfg(not(target_arch = "wasm32"))]
use ms_sysprobe::python_manager::ManagedPythonChild;
use ms_log::runtime_log;
use ms_local_ai::backend_health::{
    AiBackendHealthSnapshot, AiBackendProbeCommand, spawn_ai_backend_probe,
};
use ms_local_ai::local_ai::{AiRouteKind, LocalAiAvailability, LocalAiOff, LocalAiOffReason, LocalRuntime};
use crate::ai_backend_maintenance::{self as maintenance, BackendStartRefusal, LeaseToken, MaintenanceHolder, MaintenanceLease, MaintenanceRefusal, MaintenanceRequest};
#[cfg(not(target_arch = "wasm32"))]
use crate::ai_backend_maintenance::{AcquireDecision, MaintenanceState, ReleaseDecision};
use serde_json::Value;
use std::collections::VecDeque;
#[cfg(not(target_arch = "wasm32"))]
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use ms_thread::{self as thread, JoinHandle};
use web_time::{Duration, Instant};

/// Process-wide handle to the app-global backend, published once the supervisor
/// starts. Lets code far from `run_main` (e.g. the launcher's browser downloader)
/// request a backend start without threading the handle through every call site.
static GLOBAL_HANDLE: OnceLock<AiBackendHandle> = OnceLock::new();

/// The app-global backend handle, if the supervisor has started. `None` only
/// before `AiBackendSupervisor::start` runs (or in tooling that never starts it).
pub fn global_handle() -> Option<AiBackendHandle> {
    GLOBAL_HANDLE.get().cloned()
}

pub const AI_BACKEND_LOG_LIMIT: usize = 400;
pub const AI_BACKEND_WORKER_TICK: Duration = Duration::from_millis(150);
pub const AI_BACKEND_AUTOSTART_KEY: &str = "ai_backend_autostart";

#[derive(Debug, Clone)]
pub struct AiBackendProcessSnapshot {
    running: bool,
    status: String,
    auto_start: bool,
    updated_at: Option<Instant>,
    logs: VecDeque<String>,
    /// The holder of the active maintenance lease, mirrored by the process worker (`None`: no
    /// lease). Read by [`AiBackendHandle::start_refusal`].
    maintenance: Option<MaintenanceHolder>,
}

impl AiBackendProcessSnapshot {
    pub fn new(auto_start: bool) -> Self {
        Self {
            running: false,
            status: t!("ai_backend.supervisor.process_not_started").to_string(),
            auto_start,
            updated_at: None,
            logs: VecDeque::new(),
            maintenance: None,
        }
    }

    /// The fixed snapshot of a process whose backend is off: `status` names the real reason
    /// (`--no-ai`, or a platform without the backend). No process worker ever updates it.
    pub fn unavailable(auto_start: bool, off: LocalAiOff) -> Self {
        Self {
            running: false,
            status: off.user_message(),
            auto_start,
            updated_at: None,
            logs: VecDeque::new(),
            maintenance: None,
        }
    }

    pub fn running(&self) -> bool {
        self.running
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn auto_start(&self) -> bool {
        self.auto_start
    }

    pub fn updated_at(&self) -> Option<Instant> {
        self.updated_at
    }

    pub fn logs(&self) -> &VecDeque<String> {
        &self.logs
    }

    /// The job holding the backend maintenance lease right now (`None`: no lease).
    #[must_use]
    pub fn maintenance(&self) -> Option<MaintenanceHolder> {
        self.maintenance
    }
}

#[derive(Debug)]
struct AiBackendProcessRuntime {
    tx: Sender<AiBackendProcessCommand>,
    thread: JoinHandle<()>,
}

/// Control messages for the process worker. `Start` / `Restart` are refused while a maintenance
/// lease is held. The two maintenance variants carry opaque payloads that only
/// `ai_backend_maintenance` can build: a lease is acquired through
/// [`AiBackendHandle::acquire_maintenance`] and released by dropping it.
#[derive(Debug, Clone)]
pub enum AiBackendProcessCommand {
    Start,
    Stop,
    Restart,
    SetAutoStart(bool),
    Shutdown,
    /// Stop the own backend and hold every start until the matching release.
    AcquireMaintenance(MaintenanceRequest),
    /// End the lease of this token (ignored unless it is the active one).
    ReleaseMaintenance(LeaseToken),
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
enum AiBackendOutputEvent {
    Stdout(String),
    Stderr(String),
    StreamError(&'static str, String),
    /// The backend printed a `MS_BACKEND_WS_PORT=` line whose value did not parse
    /// as a port. Carries the offending raw line (never the auth token) so the
    /// worker can log a structured warning without aborting the process.
    WsPortParseError(String),
}

/// Describes how the just-spawned backend is reached, computed once at the spawn
/// site so the argv and the stdout-parsing hookup stay in sync.
///
/// The variants are platform-gated because the two supported targets use
/// different transports: AF_UNIX on unix, loopback WebSocket on windows.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
enum BackendLaunch {
    /// Launched with `--socket <socket_arg>`; the client dials the same AF_UNIX
    /// path. No stdout port line is expected on this transport.
    #[cfg(unix)]
    Unix { socket_arg: String },
    /// Launched with `--transport ws --ws-port 0 --ws-token <token>`; the client
    /// dials the ephemeral port parsed from the child's `MS_BACKEND_WS_PORT=` line.
    #[cfg(windows)]
    Ws { token: String },
}

/// Result of scanning one backend stdout line for the loopback-WS port marker.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, PartialEq, Eq)]
enum WsPortLine {
    /// The line is not a `MS_BACKEND_WS_PORT=` marker line.
    NotPortLine,
    /// The marker is present but its value is not a valid `u16` port.
    Malformed,
    /// A valid loopback port parsed from the marker line.
    Port(u16),
}

/// Parses one backend stdout line for the `MS_BACKEND_WS_PORT=<digits>` marker the
/// Python backend prints exactly once when its loopback WebSocket server is
/// listening.
///
/// Returns [`WsPortLine::NotPortLine`] for any line without the marker prefix,
/// [`WsPortLine::Malformed`] when the marker is present but the value does not
/// parse as a `u16`, and [`WsPortLine::Port`] with the parsed port otherwise.
/// Uses checked `str::parse` (no lossy casts) and never panics.
#[cfg(not(target_arch = "wasm32"))]
fn parse_ws_port_line(line: &str) -> WsPortLine {
    const MARKER: &str = "MS_BACKEND_WS_PORT=";
    let Some(value) = line.strip_prefix(MARKER) else {
        return WsPortLine::NotPortLine;
    };
    match value.trim().parse::<u16>() {
        Ok(port) => WsPortLine::Port(port),
        Err(_) => WsPortLine::Malformed,
    }
}

/// Cloneable handle the launcher and studio settings UIs use to observe and drive
/// the app-global backend. Cloning shares the same underlying snapshots/channels.
#[derive(Debug, Clone)]
pub struct AiBackendHandle {
    /// Which local AI runtimes this process may use (`--no-ai` + platform). The backend half
    /// decides whether this supervisor runs a process worker and probe at all; the studio
    /// tabs gate their local-runtime routes on it. Cloud AI API is never gated by it.
    pub local_ai: LocalAiAvailability,
    pub health: Arc<Mutex<AiBackendHealthSnapshot>>,
    pub probe_tx: Option<Sender<AiBackendProbeCommand>>,
    pub process_snapshot: Arc<Mutex<AiBackendProcessSnapshot>>,
    pub process_tx: Option<Sender<AiBackendProcessCommand>>,
}

impl AiBackendHandle {
    /// An inert handle (web entry, tests, default contexts): no worker, no probe, every local
    /// runtime off as under `--no-ai` — the platform reason wins where the platform lacks the
    /// runtime (`LocalAiAvailability::for_process`).
    pub fn disabled() -> Self {
        let local_ai = LocalAiAvailability::for_process(true);
        let off = backend_off_or_flag(local_ai);
        Self {
            local_ai,
            health: Arc::new(Mutex::new(AiBackendHealthSnapshot::unavailable(off))),
            probe_tx: None,
            process_snapshot: Arc::new(Mutex::new(AiBackendProcessSnapshot::unavailable(false, off))),
            process_tx: None,
        }
    }

    /// Sends `command` to the health / device probe thread (non-blocking). Without a probe
    /// (backend unavailable for this process) it is a no-op; a probe thread that is gone is
    /// logged with the lost command, and the health snapshot simply stops refreshing.
    pub fn send_probe(&self, command: AiBackendProbeCommand) {
        if let Some(tx) = self.probe_tx.as_ref()
            && let Err(err) = tx.send(command)
        {
            runtime_log::log_warn(format!("[ai-backend] probe command {:?} not delivered: the probe thread is gone", err.0));
        }
    }

    /// Sends `command` to the backend process thread (non-blocking). Without one it is a no-op;
    /// a process thread that is gone is logged with the lost command (the backend then cannot
    /// be started, stopped or restarted from this process).
    pub fn send_process(&self, command: AiBackendProcessCommand) {
        if let Some(tx) = self.process_tx.as_ref()
            && let Err(err) = tx.send(command)
        {
            runtime_log::log_error(format!("[ai-backend] process command {:?} not delivered: the process thread is gone", err.0));
        }
    }

    pub fn process_snapshot(&self) -> AiBackendProcessSnapshot {
        match self.process_snapshot.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    pub fn health_snapshot(&self) -> AiBackendHealthSnapshot {
        match self.health.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Acquires the backend maintenance lease for `holder`: the process worker stops the backend
    /// it spawned (waiting for the exit) and refuses every Start / Restart / autostart until the
    /// returned lease drops; then it restarts the backend if it ran before and the user did not
    /// press Stop meanwhile. After the grant, a backend this app did NOT spawn is probed for on
    /// the backend socket (unix only; undetectable on Windows, see `ai_backend_maintenance`).
    /// Without a process worker (`--no-ai`, a platform without the backend) the lease is inert
    /// and only the probe runs. BLOCKING (up to [`maintenance::MAINTENANCE_ACQUIRE_TIMEOUT`] plus
    /// the probe): worker threads only, never the GUI thread.
    ///
    /// # Errors
    /// A [`MaintenanceRefusal`]: another job holds the lease, the worker is gone, it did not
    /// answer in time, or a foreign backend is reachable. Nothing stays held on error.
    pub fn acquire_maintenance(&self, holder: MaintenanceHolder) -> Result<MaintenanceLease, MaintenanceRefusal> {
        maintenance::acquire_with(self.process_tx.as_ref(), holder, maintenance::MAINTENANCE_ACQUIRE_TIMEOUT, maintenance::external_backend_reachable)
    }

    /// Why a backend Start / Restart would be refused right now (`None`: it would not be).
    /// One short lock on the process snapshot: GUI-safe.
    #[must_use]
    pub fn start_refusal(&self) -> Option<BackendStartRefusal> {
        let guard = self.process_snapshot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.maintenance.map(BackendStartRefusal::Maintenance)
    }
}

/// The backend's off reason of an inert handle; `DisabledByFlag` when `local_ai` (built with
/// the flag set) somehow allows the backend, so the inert handle never claims it can run.
fn backend_off_or_flag(local_ai: LocalAiAvailability) -> LocalAiOff {
    local_ai
        .backend
        .err()
        .unwrap_or(LocalAiOff { runtime: LocalRuntime::PythonBackend, reason: LocalAiOffReason::DisabledByFlag })
}

/// Owns the worker + probe threads. Built once in `run_main()` and torn down via
/// [`AiBackendSupervisor::shutdown`] when the whole app exits.
pub struct AiBackendSupervisor {
    handle: AiBackendHandle,
    process_runtime: Option<AiBackendProcessRuntime>,
    probe_thread: Option<JoinHandle<()>>,
}

impl AiBackendSupervisor {
    /// Starts the supervisor for `local_ai`. When the backend is allowed
    /// (`local_ai.backend` is `Ok`), spawns the process worker (auto-starting the backend if
    /// the persisted autostart toggle is on) and the health/device probe. When it is off
    /// (`--no-ai`, or a platform without the Python backend) no worker and no probe start:
    /// the health snapshot is the fixed [`AiBackendHealthSnapshot::unavailable`] (checked,
    /// not connected, naming the reason), so backend routes are refused, not tried.
    ///
    /// Also primes the process-global AI capability hints: backend / torch / backend-ORT are
    /// `None` (unknown until the first health snapshot) when the backend is allowed, else
    /// `Some(false)`; native-ORT is `None` (the tab's route-inputs refresh publishes it) when
    /// native ONNX is allowed, else `Some(false)`; the sd.cpp route slot is
    /// `AiRouteKind::SdCpp.availability`, and an open route starts one sd.cpp status refresh.
    /// `--no-ai` switches off the LOCAL runtimes only (backend, native ONNX, sd.cpp); cloud AI
    /// API features are not capability-gated here.
    pub fn start(local_ai: LocalAiAvailability) -> Self {
        Self::start_with_autostart_gate(local_ai, None)
    }

    /// [`Self::start`] with a deferred-autostart gate. When the persisted autostart toggle
    /// is on, the worker starts the backend on the FIRST worker tick
    /// ([`AI_BACKEND_WORKER_TICK`]) on which `gate` returns `true` (immediately when `gate`
    /// is `None` or already true). The gate runs on the worker thread, never on the GUI
    /// thread, and must be cheap and non-blocking. A user Start/Restart/Stop (or turning
    /// autostart off) while the autostart is still deferred cancels it: user intent wins.
    ///
    /// With the backend allowed it also installs the process-wide remote-log sink before the
    /// process worker exists (see [`spawn_ai_backend_process_worker`]), so a backend this app
    /// did NOT spawn has its records forwarded into `last.log` and the panel.
    pub fn start_with_autostart_gate(local_ai: LocalAiAvailability, gate: Option<AutostartGate>) -> Self {
        // Prime the global capability hints: unknown until the first honest signal, or
        // known-unavailable for a runtime this process may not use.
        let backend_primed = if local_ai.backend.is_ok() { None } else { Some(false) };
        let native_primed = if local_ai.native_onnx.is_ok() { None } else { Some(false) };
        ms_sysprobe::ai_backend_capabilities::set_torch_available(backend_primed);
        ms_sysprobe::ai_backend_capabilities::set_backend_available(backend_primed);
        ms_sysprobe::ai_backend_capabilities::set_backend_ort_available(backend_primed);
        ms_sysprobe::ai_backend_capabilities::set_native_ort_available(native_primed);
        // The sd.cpp route answer comes from the route owner, never re-derived here. When the
        // route is open, one non-blocking status refresh makes "is sd.cpp installed" known at
        // startup, so `AiButton`s gated on sd.cpp do not stay unknown until a settings visit.
        let sdcpp_route = AiRouteKind::SdCpp.availability(&local_ai);
        ms_sysprobe::ai_backend_capabilities::set_sdcpp_route_allowed(Some(sdcpp_route.is_ok()));
        #[cfg(not(target_arch = "wasm32"))]
        if sdcpp_route.is_ok() {
            ms_sdcpp::request_refresh();
        }
        if let Err(off) = local_ai.backend {
            runtime_log::log_info(format!(
                "[ai-backend] supervisor inert: Python backend off ({:?}); native ONNX: {:?}",
                off.reason, local_ai.native_onnx
            ));
        }

        let user_settings_file = config::user_config_path();
        let auto_start = load_ai_backend_autostart(&user_settings_file);
        // An armed autostart is a start underway from the first frame on; the process worker
        // keeps the flag current from here (`settle_start_watch`). Nothing starts on wasm or with
        // the backend off.
        ms_sysprobe::ai_backend_capabilities::set_backend_starting(cfg!(not(target_arch = "wasm32")) && local_ai.backend.is_ok() && auto_start);

        let health = Arc::new(Mutex::new(match local_ai.backend {
            Ok(()) => AiBackendHealthSnapshot::default(),
            Err(off) => AiBackendHealthSnapshot::unavailable(off),
        }));
        let process_snapshot = Arc::new(Mutex::new(match local_ai.backend {
            Ok(()) => AiBackendProcessSnapshot::new(auto_start),
            Err(off) => AiBackendProcessSnapshot::unavailable(auto_start, off),
        }));

        let (probe_tx, probe_thread, process_runtime) = if local_ai.backend.is_ok() {
            let (probe_tx, probe_thread) = spawn_ai_backend_probe(Arc::clone(&health));
            // The OS backend process is native-only. On web there is no process to
            // spawn (the whole AI backend is compiled out), so the supervisor keeps a
            // probe channel but no process runtime.
            #[cfg(not(target_arch = "wasm32"))]
            let process_runtime = {
                // One sink for the process, installed before the worker exists: from the first
                // `hello` on, every backend connection asks for log forwarding. A backend this
                // app spawned answers "own" (its stderr already reaches `last.log`); any other
                // backend forwards its records, drained on the worker's tick below. The sink is
                // bounded and drop-oldest, so a logging storm costs a bounded buffer and a
                // reported drop count instead of unbounded memory or a stalled IPC reader.
                let remote_log = Arc::new(backend_ipc::RemoteLogBuffer::new(REMOTE_LOG_BUFFER_CAPACITY));
                backend_ipc::set_remote_log_sink(Arc::clone(&remote_log));
                Some(spawn_ai_backend_process_worker(
                    Arc::clone(&process_snapshot),
                    Arc::clone(&health),
                    user_settings_file,
                    AutostartDeferral::new(auto_start, gate),
                    remote_log,
                ))
            };
            #[cfg(target_arch = "wasm32")]
            let process_runtime: Option<AiBackendProcessRuntime> = {
                // Touch the otherwise-native inputs so they are not flagged unused.
                let _ = (&process_snapshot, &user_settings_file, auto_start, gate);
                None
            };
            (Some(probe_tx), Some(probe_thread), process_runtime)
        } else {
            (None, None, None)
        };

        let handle = AiBackendHandle {
            local_ai,
            health,
            probe_tx,
            process_snapshot,
            process_tx: process_runtime.as_ref().map(|runtime| runtime.tx.clone()),
        };

        // Publish the handle process-wide (first start wins; ignored on re-entry).
        let _ = GLOBAL_HANDLE.set(handle.clone());

        Self {
            handle,
            process_runtime,
            probe_thread,
        }
    }

    pub fn handle(&self) -> AiBackendHandle {
        self.handle.clone()
    }
}

/// Stops the backend process, stops the probe, and joins both threads when the
/// supervisor goes out of scope (i.e. when the whole app exits). Implemented as
/// `Drop` so it runs on every `run_main` return path, including the early returns
/// inside the launcher/studio loop.
impl Drop for AiBackendSupervisor {
    /// App exit: asks the process worker to shut the backend down and the probe thread to stop,
    /// and joins both. Nothing here can be retried at exit, so every failure is logged: a
    /// refused send means that thread had already ended, a failed join that it panicked.
    fn drop(&mut self) {
        if let Some(runtime) = self.process_runtime.take() {
            if runtime.tx.send(AiBackendProcessCommand::Shutdown).is_err() {
                runtime_log::log_warn("[ai-backend] shutdown not delivered at exit: the process thread had already ended");
            }
            if runtime.thread.join().is_err() {
                runtime_log::log_error("[ai-backend] the process thread panicked before exit (the panic hook reported its message)");
            }
        }
        if let Some(tx) = self.handle.probe_tx.as_ref()
            && tx.send(AiBackendProbeCommand::Stop).is_err()
        {
            runtime_log::log_warn("[ai-backend] probe stop not delivered at exit: the probe thread had already ended");
        }
        if let Some(thread) = self.probe_thread.take()
            && thread.join().is_err()
        {
            runtime_log::log_error("[ai-backend] the probe thread panicked before exit (the panic hook reported its message)");
        }
    }
}

/// Deferred-autostart gate for [`AiBackendSupervisor::start_with_autostart_gate`]:
/// returns `true` once the backend may autostart. Polled on the supervisor worker.
pub type AutostartGate = Box<dyn Fn() -> bool + Send>;

/// What one [`AutostartDeferral::poll`] decided.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutostartPoll {
    /// Nothing to do: autostart is off, already fired, or was cancelled.
    Idle,
    /// Autostart is armed but the gate is still closed.
    Deferred,
    /// Start the backend now (returned at most once).
    Fire,
}

/// The worker's one-shot autostart decision: armed when the persisted toggle is on, fires
/// on the first poll where the gate (if any) is open, and can be cancelled by user intent.
#[cfg(not(target_arch = "wasm32"))]
struct AutostartDeferral {
    /// `true` while the autostart has neither fired nor been cancelled.
    armed: bool,
    gate: Option<AutostartGate>,
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for AutostartDeferral {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutostartDeferral").field("armed", &self.armed).field("gated", &self.gate.is_some()).finish()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl AutostartDeferral {
    /// Arms the autostart when `auto_start`; `gate == None` means "always open".
    fn new(auto_start: bool, gate: Option<AutostartGate>) -> Self {
        Self { armed: auto_start, gate }
    }

    /// Evaluates the gate; returns [`AutostartPoll::Fire`] at most once over the lifetime.
    fn poll(&mut self) -> AutostartPoll {
        if !self.armed {
            return AutostartPoll::Idle;
        }
        if self.gate.as_ref().is_none_or(|gate| gate()) {
            self.armed = false;
            // The gate is not needed any more; drop whatever it captured.
            self.gate = None;
            return AutostartPoll::Fire;
        }
        AutostartPoll::Deferred
    }

    /// Whether the autostart is still armed (neither fired nor cancelled): a start underway.
    fn is_armed(&self) -> bool {
        self.armed
    }

    /// Cancels a still-armed autostart; returns whether one was pending.
    fn cancel(&mut self) -> bool {
        let was_armed = self.armed;
        self.armed = false;
        self.gate = None;
        was_armed
    }
}

/// Whether a user command overrides a still-deferred autostart: an explicit start, restart
/// or stop decides the process state itself, and turning autostart off revokes it.
#[cfg(not(target_arch = "wasm32"))]
fn command_cancels_autostart(command: &AiBackendProcessCommand) -> bool {
    match command {
        AiBackendProcessCommand::Start | AiBackendProcessCommand::Stop | AiBackendProcessCommand::Restart => true,
        AiBackendProcessCommand::SetAutoStart(enabled) => !enabled,
        // A lease holds the autostart without revoking it: it runs after the release.
        AiBackendProcessCommand::Shutdown | AiBackendProcessCommand::AcquireMaintenance(_) | AiBackendProcessCommand::ReleaseMaintenance(_) => false,
    }
}

/// Whether the active maintenance lease refuses `command`: `Start` and `Restart` while a lease is
/// held (the worker then neither launches nor cancels a deferred autostart). Every other command
/// passes. Pure.
#[cfg(not(target_arch = "wasm32"))]
fn maintenance_refuses(command: &AiBackendProcessCommand, maintenance: &MaintenanceState) -> Option<BackendStartRefusal> {
    match command {
        AiBackendProcessCommand::Start | AiBackendProcessCommand::Restart => maintenance.on_start_like(),
        AiBackendProcessCommand::Stop
        | AiBackendProcessCommand::SetAutoStart(_)
        | AiBackendProcessCommand::Shutdown
        | AiBackendProcessCommand::AcquireMaintenance(_)
        | AiBackendProcessCommand::ReleaseMaintenance(_) => None,
    }
}

/// Whether the worker may poll the autostart this tick: not while a maintenance lease holds the
/// backend. The autostart stays armed and fires on the first poll after the release. Pure.
#[cfg(not(target_arch = "wasm32"))]
fn autostart_poll_allowed(maintenance: &MaintenanceState) -> bool {
    maintenance.holder().is_none()
}

/// Runs one autostart poll on the worker: starts the backend when the gate opened, and
/// reports the deferral once (status + log) the first time the gate is found closed. Returns
/// whether this poll launched the backend (the start watch begins then).
#[cfg(not(target_arch = "wasm32"))]
fn run_autostart_poll(
    deferral: &mut AutostartDeferral,
    deferral_reported: &mut bool,
    child: &mut Option<ManagedPythonChild>,
    snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>,
    output_tx: &Sender<AiBackendOutputEvent>,
) -> bool {
    match deferral.poll() {
        AutostartPoll::Idle => false,
        AutostartPoll::Deferred => {
            if !*deferral_reported {
                *deferral_reported = true;
                runtime_log::log_info("[ai-backend] autostart deferred: a storage-mode conversion is pending or running");
                update_process_status(snapshot, false, t!("ai_backend.supervisor.autostart_deferred_status").to_string());
                append_process_log(snapshot, t!("ai_backend.supervisor.autostart_deferred_log").to_string());
            }
            false
        }
        AutostartPoll::Fire => {
            if *deferral_reported {
                runtime_log::log_info("[ai-backend] deferred autostart released: starting the backend");
            }
            match start_ai_backend_process(child, snapshot, output_tx) {
                Ok(()) => true,
                Err(err) => {
                    update_process_status(
                        snapshot,
                        false,
                        tf!("ai_backend.supervisor.autostart_failed_status", err = err),
                    );
                    append_process_log(
                        snapshot,
                        tf!("ai_backend.supervisor.autostart_failed_log", err = err),
                    );
                    false
                }
            }
        }
    }
}

/// How long a launched backend counts as "starting" at most. A process that stays alive but
/// never reports a connect (a hung import, a refused handshake) must not hold the flag forever:
/// past this the backend counts as not starting, so a user whose Python is broken still gets the
/// sd.cpp fallback. Three minutes is well above a cold start of the backend with a CUDA / ROCm
/// torch import on a slow disk, which takes tens of seconds.
#[cfg(not(target_arch = "wasm32"))]
const BACKEND_START_WATCH_DEADLINE: Duration = Duration::from_secs(180);

/// The start watch after one worker tick: `since` is when the current launch began, stamped
/// AFTER any old process was stopped (`None`: no launch awaiting its connect). It ends when the
/// process is gone (`child_alive == false`: the launch failed, the process exited, or it was
/// stopped), when the backend reported a connect at or after the launch (`connected_at`: the
/// health snapshot's `checked_at` while it says connected — an earlier stamp belongs to the
/// previous process), or at [`BACKEND_START_WATCH_DEADLINE`] after the launch (`now`). Pure.
#[cfg(not(target_arch = "wasm32"))]
fn settle_start_watch(since: Option<Instant>, child_alive: bool, connected_at: Option<Instant>, now: Instant) -> Option<Instant> {
    let started = since?;
    let expired = now.saturating_duration_since(started) >= BACKEND_START_WATCH_DEADLINE;
    if !child_alive || expired || connected_at.is_some_and(|at| at >= started) {
        return None;
    }
    Some(started)
}

/// When the health snapshot last reported the backend connected (`None` while it says not
/// connected). One short lock; worker thread only.
#[cfg(not(target_arch = "wasm32"))]
fn connected_at(health: &Mutex<AiBackendHealthSnapshot>) -> Option<Instant> {
    let guard = health.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.connected { guard.checked_at } else { None }
}

/// The process worker: the one owner of the backend process. Besides the commands and the
/// autostart it keeps `ai_backend_capabilities::set_backend_starting` current every tick: an
/// armed autostart, or a launch (`start_since`) that has not connected yet
/// ([`settle_start_watch`] over the shared `health` snapshot).
///
/// It also drains `remote_log`, the bounded sink installed on `ms_backend_ipc` by
/// [`AiBackendSupervisor::start_with_autostart_gate`]: log records the backend forwards over
/// IPC because this app did not spawn it. They are appended through the same
/// [`append_process_log`] path as the child's stdout/stderr, so they reach both the settings
/// panel ring and `last.log` under the `AI_BACKEND` tag.
#[cfg(not(target_arch = "wasm32"))]
fn spawn_ai_backend_process_worker(
    snapshot: Arc<Mutex<AiBackendProcessSnapshot>>,
    health: Arc<Mutex<AiBackendHealthSnapshot>>,
    user_settings_file: PathBuf,
    mut autostart: AutostartDeferral,
    remote_log: Arc<backend_ipc::RemoteLogBuffer>,
) -> AiBackendProcessRuntime {
    let (tx, rx) = mpsc::channel::<AiBackendProcessCommand>();
    let thread = thread::spawn(move || {
        let (output_tx, output_rx) = mpsc::channel::<AiBackendOutputEvent>();
        let mut child: Option<ManagedPythonChild> = None;
        let mut deferral_reported = false;
        let mut start_since: Option<Instant> = None;
        let mut maintenance = MaintenanceState::default();

        let launch_at = Instant::now();
        if run_autostart_poll(&mut autostart, &mut deferral_reported, &mut child, &snapshot, &output_tx) {
            start_since = Some(launch_at);
        }

        let mut should_exit = false;
        while !should_exit {
            match rx.recv_timeout(AI_BACKEND_WORKER_TICK) {
                Ok(command) => {
                    if let Some(refusal) = maintenance_refuses(&command, &maintenance) {
                        // Refused before the autostart check: a start the lease refused is no
                        // user decision about the process, so an armed autostart stays armed.
                        report_start_refused(&snapshot, &command, refusal);
                    } else {
                        // User intent wins over a still-deferred autostart (KG-016 keeps the
                        // residual window of a manual start during a conversion).
                        if command_cancels_autostart(&command) && autostart.cancel() && deferral_reported {
                            runtime_log::log_info("[ai-backend] deferred autostart cancelled by a user command");
                            append_process_log(&snapshot, t!("ai_backend.supervisor.autostart_cancelled_log").to_string());
                        }
                        should_exit = handle_process_command(
                            command,
                            &mut child,
                            &snapshot,
                            &output_tx,
                            &user_settings_file,
                            &mut start_since,
                            &mut maintenance,
                        );
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => should_exit = true,
            }

            if !should_exit && autostart_poll_allowed(&maintenance) {
                let launch_at = Instant::now();
                if run_autostart_poll(&mut autostart, &mut deferral_reported, &mut child, &snapshot, &output_tx) {
                    start_since = Some(launch_at);
                }
            }
            drain_backend_output(&snapshot, &output_rx);
            drain_remote_log_output(&snapshot, &remote_log);
            poll_backend_exit(&snapshot, &mut child);
            start_since = settle_start_watch(start_since, child.is_some(), connected_at(&health), Instant::now());
            // An autostart held by a maintenance lease is no start underway: the backend is
            // deliberately kept down, so nothing should wait for it (e.g. the sd.cpp fallback).
            let autostart_pending = autostart.is_armed() && autostart_poll_allowed(&maintenance);
            ms_sysprobe::ai_backend_capabilities::set_backend_starting(!should_exit && (autostart_pending || start_since.is_some()));
        }

        stop_ai_backend_process(&mut child, &snapshot, t!("ai_backend.supervisor.app_closing"));
    });

    AiBackendProcessRuntime { tx, thread }
}

/// Reports a Start / Restart the maintenance lease refused: process status, panel log line and a
/// warning in `last.log`. Nothing is launched or stopped.
#[cfg(not(target_arch = "wasm32"))]
fn report_start_refused(snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>, command: &AiBackendProcessCommand, refusal: BackendStartRefusal) {
    runtime_log::log_warn(format!("[ai-backend] {command:?} refused: {refusal:?}"));
    let message = refusal.user_message();
    update_process_status(snapshot, false, message.clone());
    append_process_log(snapshot, message);
}

/// Mirrors the active lease's holder into the process snapshot (one short lock).
#[cfg(not(target_arch = "wasm32"))]
fn set_maintenance_holder(snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>, holder: Option<MaintenanceHolder>) {
    let mut guard = snapshot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.maintenance = holder;
    guard.updated_at = Some(Instant::now());
}

/// Handles `AcquireMaintenance` on the worker: on a grant, stops the own backend (when one runs),
/// ends the start watch, publishes the holder and only then answers `Ok`, so the acquirer resumes
/// with the process gone; a refusal is answered as is.
#[cfg(not(target_arch = "wasm32"))]
fn apply_acquire_maintenance(
    request: &MaintenanceRequest,
    child: &mut Option<ManagedPythonChild>,
    snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>,
    start_watch: &mut Option<Instant>,
    maintenance: &mut MaintenanceState,
) {
    // Reap a child that exited since the last tick, so "was running" is current.
    poll_backend_exit(snapshot, child);
    let holder = request.holder();
    match maintenance.on_acquire(request.token(), holder, child.is_some()) {
        AcquireDecision::Grant { stop_first } => {
            if stop_first {
                stop_ai_backend_process(child, snapshot, &tf!("ai_backend.supervisor.maintenance_stop_reason", holder = holder.label()));
            }
            *start_watch = None;
            set_maintenance_holder(snapshot, Some(holder));
            let status = tf!("ai_backend.supervisor.maintenance_started_status", holder = holder.label());
            update_process_status(snapshot, false, status.clone());
            append_process_log(snapshot, status);
            runtime_log::log_info(format!("[ai-backend] maintenance started by {holder:?}; own backend was running: {stop_first}"));
            request.answer(Ok(()));
        }
        AcquireDecision::Refuse(refusal) => {
            runtime_log::log_info(format!("[ai-backend] maintenance request of {holder:?} refused: {refusal:?}"));
            request.answer(Err(refusal));
        }
    }
}

/// Handles `ReleaseMaintenance` on the worker: the active lease's own token ends it and, when the
/// backend ran at acquisition and the user did not press Stop since, starts it again (stamping
/// the start watch). Any other token is ignored.
#[cfg(not(target_arch = "wasm32"))]
fn apply_release_maintenance(
    token: &LeaseToken,
    child: &mut Option<ManagedPythonChild>,
    snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>,
    output_tx: &Sender<AiBackendOutputEvent>,
    start_watch: &mut Option<Instant>,
    maintenance: &mut MaintenanceState,
) {
    match maintenance.on_release(token) {
        ReleaseDecision::Restore { holder, start } => {
            set_maintenance_holder(snapshot, None);
            let status = tf!("ai_backend.supervisor.maintenance_finished_status", holder = holder.label());
            update_process_status(snapshot, child.is_some(), status.clone());
            append_process_log(snapshot, status);
            runtime_log::log_info(format!("[ai-backend] maintenance by {holder:?} finished; restarting the backend: {start}"));
            if start {
                let launches = child.is_none();
                let launch_at = Instant::now();
                match start_ai_backend_process(child, snapshot, output_tx) {
                    Ok(()) => {
                        if launches {
                            *start_watch = Some(launch_at);
                        }
                    }
                    Err(err) => {
                        let message = tf!("ai_backend.supervisor.maintenance_restore_failed_status", err = err);
                        update_process_status(snapshot, false, message.clone());
                        append_process_log(snapshot, message);
                    }
                }
            }
        }
        ReleaseDecision::StaleIgnored => {
            runtime_log::log_info(format!("[ai-backend] maintenance release ignored: {token:?} is not the active lease"));
        }
    }
}

/// Executes one user command on the process worker; returns whether the worker must exit.
/// Keeps the start watch (`start_watch`, see [`settle_start_watch`]): a launching Start or a
/// Restart stamps it (a Restart only after the old process was stopped), a Stop clears it.
/// Start / Restart reach here only when [`maintenance_refuses`] let them through; a Stop also
/// cancels the restore of an active maintenance lease (user intent wins).
#[cfg(not(target_arch = "wasm32"))]
fn handle_process_command(
    command: AiBackendProcessCommand,
    child: &mut Option<ManagedPythonChild>,
    snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>,
    output_tx: &Sender<AiBackendOutputEvent>,
    user_settings_file: &Path,
    start_watch: &mut Option<Instant>,
    maintenance: &mut MaintenanceState,
) -> bool {
    match command {
        AiBackendProcessCommand::Start => {
            // A Start while a process runs launches nothing (`already_running`): no new watch.
            let launches = child.is_none();
            let launch_at = Instant::now();
            match start_ai_backend_process(child, snapshot, output_tx) {
                Ok(()) => {
                    if launches {
                        *start_watch = Some(launch_at);
                    }
                }
                Err(err) => {
                    update_process_status(snapshot, false, tf!("ai_backend.supervisor.start_failed_status", err = err));
                    append_process_log(snapshot, tf!("ai_backend.supervisor.start_failed_log", err = err));
                }
            }
            false
        }
        AiBackendProcessCommand::Stop => {
            stop_ai_backend_process(child, snapshot, t!("ai_backend.supervisor.stopped_by_user"));
            *start_watch = None;
            maintenance.on_user_stop();
            false
        }
        AiBackendProcessCommand::Restart => {
            stop_ai_backend_process(child, snapshot, t!("ai_backend.supervisor.restart_by_user"));
            // Stamped AFTER the old process is gone: a health answer of the old process that
            // completed during the stop carries an earlier `checked_at` and cannot end the new
            // watch (`settle_start_watch`).
            let launch_at = Instant::now();
            *start_watch = None;
            if let Err(err) = start_ai_backend_process(child, snapshot, output_tx) {
                update_process_status(
                    snapshot,
                    false,
                    tf!("ai_backend.supervisor.restart_failed_status", err = err),
                );
                append_process_log(
                    snapshot,
                    tf!("ai_backend.supervisor.restart_failed_log", err = err),
                );
            } else {
                *start_watch = Some(launch_at);
            }
            false
        }
        AiBackendProcessCommand::SetAutoStart(enabled) => {
            set_autostart_value(snapshot, enabled);
            match save_ai_backend_autostart(user_settings_file, enabled) {
                Ok(()) => {
                    // The state word is localized separately from the message
                    // template so both words live in the catalog as their own keys.
                    let state_word = if enabled {
                        t!("ai_backend.supervisor.autostart_enabled_word")
                    } else {
                        t!("ai_backend.supervisor.autostart_disabled_word")
                    };
                    append_process_log(
                        snapshot,
                        tf!("ai_backend.supervisor.autostart_changed_log", arg = state_word),
                    )
                }
                Err(err) => append_process_log(
                    snapshot,
                    tf!("ai_backend.supervisor.autostart_save_failed_log", enabled = enabled, err = err),
                ),
            }
            false
        }
        AiBackendProcessCommand::Shutdown => true,
        AiBackendProcessCommand::AcquireMaintenance(request) => {
            apply_acquire_maintenance(&request, child, snapshot, start_watch, maintenance);
            false
        }
        AiBackendProcessCommand::ReleaseMaintenance(token) => {
            apply_release_maintenance(&token, child, snapshot, output_tx, start_watch, maintenance);
            false
        }
    }
}

/// A file every Python payload that speaks the document-store format ships next to
/// `ai_backend.py`; its absence identifies a pre-docstore payload.
#[cfg(not(target_arch = "wasm32"))]
const BACKEND_PAYLOAD_MARKER: &str = "docstore.py";

/// Whether the Python payload in `app_dir` is new enough to be spawned: it must contain
/// [`BACKEND_PAYLOAD_MARKER`] (a pre-docstore `config.py` writes `user_config.json` on
/// import, which would collide with a `.db` user config — KG-017). Stats the disk: worker only.
#[cfg(not(target_arch = "wasm32"))]
fn backend_payload_is_current(app_dir: &Path) -> bool {
    app_dir.join(BACKEND_PAYLOAD_MARKER).is_file()
}

/// Why the Python backend cannot be spawned from a program directory. Produced by
/// [`check_backend_spawnable`], the one owner of the spawn preconditions.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendSpawnBlocker {
    /// The platform has no Python backend at all (`PlatformFeature::PythonBackend`,
    /// Android); checked before anything on disk. Its `Display` is the localized message.
    PlatformUnavailable(ms_platform::Unavailable),
    /// `ai_backend.py` is not a file in the program directory.
    ScriptMissing,
    /// The Python payload predates the document store (no `docstore.py`, KG-017).
    PayloadOutdated,
    /// No supported Python environment / interpreter was found; carries the localized
    /// message of `python_manager::resolve_python_executable`.
    PythonMissing(String),
}

/// The spawn preconditions of the backend, in the order the spawn checks them: the
/// platform has a Python backend (`ms_platform` capability table), `ai_backend.py` exists, the payload carries [`BACKEND_PAYLOAD_MARKER`]
/// ([`backend_payload_is_current`], KG-017), and `python_manager` resolves an interpreter
/// under `app_dir`. Silent (the caller decides what to log). Stats the disk: worker
/// threads only.
///
/// # Errors
/// The first failing precondition as a [`BackendSpawnBlocker`]. `Ok` carries the
/// interpreter the spawn would use.
#[cfg(not(target_arch = "wasm32"))]
pub fn check_backend_spawnable(app_dir: &Path) -> Result<PathBuf, BackendSpawnBlocker> {
    check_backend_spawnable_on(ms_platform::PlatformFeature::PythonBackend.require(), app_dir)
}

/// [`check_backend_spawnable`] with the platform answer passed in, so tests can exercise
/// the unavailable-platform order on a desktop host.
#[cfg(not(target_arch = "wasm32"))]
fn check_backend_spawnable_on(
    platform: Result<(), ms_platform::Unavailable>,
    app_dir: &Path,
) -> Result<PathBuf, BackendSpawnBlocker> {
    platform.map_err(BackendSpawnBlocker::PlatformUnavailable)?;
    if !app_dir.join("ai_backend.py").is_file() {
        return Err(BackendSpawnBlocker::ScriptMissing);
    }
    if !backend_payload_is_current(app_dir) {
        return Err(BackendSpawnBlocker::PayloadOutdated);
    }
    python_manager::resolve_python_executable(app_dir).map_err(BackendSpawnBlocker::PythonMissing)
}

/// Spawns the backend. The single spawn point: autostart, Start and Restart all route here,
/// so the spawn preconditions ([`check_backend_spawnable`]) cover every launch.
#[cfg(not(target_arch = "wasm32"))]
fn start_ai_backend_process(
    child: &mut Option<ManagedPythonChild>,
    snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>,
    output_tx: &Sender<AiBackendOutputEvent>,
) -> Result<(), String> {
    if let Some(existing) = child.as_mut() {
        match existing.try_wait() {
            Ok(None) => {
                let pid = existing.id();
                update_process_status(snapshot, true, tf!("ai_backend.supervisor.already_running", pid = pid));
                return Ok(());
            }
            Ok(Some(status)) => {
                append_process_log(
                    snapshot,
                    tf!("ai_backend.supervisor.detected_exited_log", format_exit_code = format_exit_code(status.code())),
                );
                *child = None;
            }
            Err(err) => {
                append_process_log(
                    snapshot,
                    tf!("ai_backend.supervisor.state_check_failed_log", err = err),
                );
                *child = None;
            }
        }
    }

    let app_dir = config::program_dir();
    let python = match check_backend_spawnable(&app_dir) {
        Ok(python) => python,
        Err(BackendSpawnBlocker::PlatformUnavailable(unavailable)) => {
            runtime_log::log_warn(format!("[ai-backend] refusing to start the backend: {unavailable:?}"));
            return Err(unavailable.user_message());
        }
        Err(BackendSpawnBlocker::ScriptMissing) => {
            return Err(tf!("ai_backend.supervisor.script_not_found", app_dir = app_dir.display()));
        }
        // KG-017: a payload older than the storage-mode feature (an exe-only replacement
        // keeps the old Python files) recreates `user_config.json` on import next to
        // `user_config.db`, before the IPC version check could refuse it. Refuse to spawn it
        // at all.
        Err(BackendSpawnBlocker::PayloadOutdated) => {
            runtime_log::log_error(format!(
                "[ai-backend] refusing to start the backend: the Python payload predates the document store; app_dir={}; missing={BACKEND_PAYLOAD_MARKER}; possible cause: only the executable was replaced during an update",
                app_dir.display()
            ));
            return Err(tf!("ai_backend.supervisor.payload_outdated", app_dir = app_dir.display()));
        }
        Err(BackendSpawnBlocker::PythonMissing(message)) => return Err(message),
    };
    let mut command = python_manager::build_python_command(&app_dir)?;
    command
        .current_dir(&app_dir)
        .env("PYTHONUNBUFFERED", "1")
        .arg("-u")
        .arg("ai_backend.py");

    // A FRESH per-launch id identifies this child to the backend: the client sends it in every
    // `hello`, the backend compares it with its own `--launch-id`, and answers `log_forward:
    // "own"` — its log records already reach us through the stderr pipe below, so forwarding
    // them over IPC would duplicate every line. A backend we did not spawn has a different id
    // (or none) and forwards its records instead. Published BEFORE the spawn so the first
    // connection after it cannot miss the id; a spawn that then fails leaves an id no backend
    // holds, which matches nothing and is therefore harmless.
    let launch_id = uuid::Uuid::new_v4().to_string();
    backend_ipc::set_own_backend_launch_id(Some(launch_id.clone()));
    command.arg("--launch-id").arg(&launch_id);

    // Transport differs by platform. Build the argv and remember how to reach the
    // child in one place (`BackendLaunch`), so the stdout-parsing hookup below
    // cannot drift from the arguments we actually passed.
    #[cfg(unix)]
    let launch = {
        // The backend listens on a fixed AF_UNIX socket (no free-port reservation).
        // `--socket` is optional on the Python side and defaults to the same path;
        // we pass it explicitly so a non-default build still agrees with the client.
        let socket_arg = backend_ipc::backend_socket_path()
            .to_string_lossy()
            .to_string();
        command.arg("--socket").arg(&socket_arg);
        BackendLaunch::Unix { socket_arg }
    };
    #[cfg(windows)]
    let launch = {
        // AF_UNIX is unreliable on windows here, so the backend serves the same
        // framed protocol over a loopback WebSocket. Mint a fresh random token per
        // launch; the child binds an ephemeral 127.0.0.1 port (`--ws-port 0`) and
        // reports it back on stdout. The token authenticates the client handshake
        // and is never logged.
        let token = uuid::Uuid::new_v4().to_string();
        command
            .arg("--transport")
            .arg("ws")
            .arg("--ws-port")
            .arg("0")
            .arg("--ws-token")
            .arg(&token);
        BackendLaunch::Ws { token }
    };

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    python_manager::apply_windows_no_window(&mut command);

    let mut spawned = python_manager::spawn_kill_with_parent(command).map_err(|err| {
        tf!("ai_backend.supervisor.spawn_failed", python = python.display(), err = err)
    })?;

    let pid = spawned.id();
    let stdout = spawned.stdout.take();
    let stderr = spawned.stderr.take();
    *child = Some(spawned);

    // Derive the stdout-reader token and a log-safe transport description from the
    // single `launch` value. The token is paired with the parsed port on windows;
    // the description NEVER contains the token.
    let (ws_token, transport_desc): (Option<String>, String) = match &launch {
        #[cfg(unix)]
        BackendLaunch::Unix { socket_arg } => (None, format!("socket {socket_arg}")),
        #[cfg(windows)]
        BackendLaunch::Ws { token } => (
            Some(token.clone()),
            "transport ws (loopback, ephemeral port)".to_string(),
        ),
    };

    update_process_status(snapshot, true, tf!("ai_backend.supervisor.started_status", pid = pid));
    append_process_log(
        snapshot,
        tf!("ai_backend.supervisor.starting_log", python = python.display(), app_dir = app_dir.display(), pid = pid, transport_desc = transport_desc),
    );

    if let Some(stdout) = stdout {
        // Only the stdout reader watches for the WS port line; move the token in so
        // it can publish the endpoint once the backend reports its port.
        spawn_backend_output_reader("stdout", stdout, output_tx.clone(), ws_token);
    } else {
        append_process_log(snapshot, t!("ai_backend.supervisor.stdout_unavailable_log").to_string());
    }
    if let Some(stderr) = stderr {
        spawn_backend_output_reader("stderr", stderr, output_tx.clone(), None);
    } else {
        append_process_log(snapshot, t!("ai_backend.supervisor.stderr_unavailable_log").to_string());
    }

    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn stop_ai_backend_process(
    child: &mut Option<ManagedPythonChild>,
    snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>,
    reason: &str,
) {
    let Some(mut running_child) = child.take() else {
        update_process_status(
            snapshot,
            false,
            t!("ai_backend.supervisor.already_stopped").to_string(),
        );
        return;
    };

    let pid = running_child.id();
    append_process_log(
        snapshot,
        tf!("ai_backend.supervisor.stopping_log", pid = pid, reason = reason),
    );

    if let Err(err) = running_child.kill() {
        append_process_log(
            snapshot,
            tf!("ai_backend.supervisor.kill_failed_log", pid = pid, err = err),
        );
    }

    match running_child.wait() {
        Ok(status) => {
            update_process_status(
                snapshot,
                false,
                tf!("ai_backend.supervisor.stopped_status", pid = pid, format_exit_code = format_exit_code(status.code())),
            );
        }
        Err(err) => {
            update_process_status(
                snapshot,
                false,
                tf!("ai_backend.supervisor.wait_error_status", pid = pid, err = err),
            );
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn poll_backend_exit(
    snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>,
    child: &mut Option<ManagedPythonChild>,
) {
    let Some(running_child) = child.as_mut() else {
        return;
    };

    match running_child.try_wait() {
        Ok(None) => {}
        Ok(Some(status)) => {
            let pid = running_child.id();
            update_process_status(
                snapshot,
                false,
                tf!("ai_backend.supervisor.exited_status", pid = pid, format_exit_code = format_exit_code(status.code())),
            );
            append_process_log(
                snapshot,
                tf!("ai_backend.supervisor.exited_self_log", pid = pid, format_exit_code = format_exit_code(status.code())),
            );
            *child = None;
        }
        Err(err) => {
            update_process_status(
                snapshot,
                false,
                tf!("ai_backend.supervisor.poll_error_status", err = err),
            );
            append_process_log(
                snapshot,
                tf!("ai_backend.supervisor.try_wait_error_log", err = err),
            );
            *child = None;
        }
    }
}

/// Spawns a detached reader that forwards each line of a backend stream to the
/// worker as an [`AiBackendOutputEvent`].
///
/// `ws_token` is `Some` only for the stdout reader on the loopback-WS (windows)
/// launch: when set, each stdout line is scanned for the `MS_BACKEND_WS_PORT=`
/// marker and, on a valid port, the endpoint is published via
/// [`backend_ipc::set_ws_endpoint`] using this token. The token is captured by the
/// reader closure and never sent through an event or written to a log; a malformed
/// marker line yields a [`AiBackendOutputEvent::WsPortParseError`] and does not stop
/// the reader. It is `None` for stderr and for the unix (`--socket`) launch.
#[cfg(not(target_arch = "wasm32"))]
fn spawn_backend_output_reader<R: std::io::Read + Send + 'static>(
    stream_name: &'static str,
    stream: R,
    tx: Sender<AiBackendOutputEvent>,
    ws_token: Option<String>,
) {
    let _ = thread::Builder::new()
        .name(format!("ai-backend-{stream_name}-reader"))
        .spawn(move || {
            let mut reader = BufReader::new(stream);
            let mut line_buf = Vec::with_capacity(1024);
            loop {
                line_buf.clear();
                match reader.read_until(b'\n', &mut line_buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        while matches!(line_buf.last(), Some(b'\n' | b'\r')) {
                            line_buf.pop();
                        }
                        let payload = String::from_utf8_lossy(&line_buf).into_owned();
                        // On the WS launch, watch stdout for the one-shot port line
                        // and publish the endpoint. `ws_token` is None on unix and
                        // for stderr, so this branch never runs there.
                        if let Some(token) = ws_token.as_ref() {
                            match parse_ws_port_line(&payload) {
                                WsPortLine::Port(port) => {
                                    // `token` stays local to this closure; only the
                                    // (non-secret) port is ever logged, by
                                    // `set_ws_endpoint`.
                                    backend_ipc::set_ws_endpoint(port, token.clone());
                                }
                                WsPortLine::Malformed => {
                                    let _ = tx.send(AiBackendOutputEvent::WsPortParseError(
                                        payload.clone(),
                                    ));
                                }
                                WsPortLine::NotPortLine => {}
                            }
                        }
                        let event = if stream_name == "stderr" {
                            AiBackendOutputEvent::Stderr(payload)
                        } else {
                            AiBackendOutputEvent::Stdout(payload)
                        };
                        if tx.send(event).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(AiBackendOutputEvent::StreamError(
                            stream_name,
                            err.to_string(),
                        ));
                        break;
                    }
                }
            }
        });
}

#[cfg(not(target_arch = "wasm32"))]
fn drain_backend_output(
    snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>,
    output_rx: &Receiver<AiBackendOutputEvent>,
) {
    while let Ok(event) = output_rx.try_recv() {
        match event {
            AiBackendOutputEvent::Stdout(line) => {
                append_process_log(snapshot, format!("[stdout] {line}"));
            }
            AiBackendOutputEvent::Stderr(line) => {
                append_process_log(snapshot, format!("[stderr] {line}"));
            }
            AiBackendOutputEvent::StreamError(stream, err) => {
                append_process_log(snapshot, tf!("ai_backend.supervisor.stream_read_error_log", stream = stream, err = err));
            }
            AiBackendOutputEvent::WsPortParseError(line) => {
                // The backend keeps running; the client simply cannot connect until a
                // valid port line arrives. The structured warning stays a stable literal
                // so logs remain grep-able across locales (logging policy); only the
                // UI-visible manager line (shown in the backend-output panel) is localized.
                ms_log::runtime_log::log_warn(format!(
                    "[ai_backend_supervisor] Не удалось разобрать порт WS backend из строки stdout: {line}"
                ));
                append_process_log(
                    snapshot,
                    tf!("ai_backend.supervisor.ws_port_parse_error_log", line = line),
                );
            }
        }
    }
}

/// Capacity of the process-wide remote-log sink, in records. The sink drops its OLDEST records
/// on overflow and reports the count, so this bounds the app's memory against a logging storm
/// (~2 ticks of the drain rate below; the backend's own per-connection queue holds 2000). Each
/// record is at most two texts of 64 KiB, the backend's truncation ceiling.
#[cfg(not(target_arch = "wasm32"))]
const REMOTE_LOG_BUFFER_CAPACITY: usize = 1024;

/// Upper bound on forwarded backend records drained per worker tick. The sink is bounded, so
/// this only buys fairness: a logging storm is spread over several ticks instead of delaying
/// the commands and autostart that live on the same worker thread.
#[cfg(not(target_arch = "wasm32"))]
const REMOTE_LOG_LINES_PER_TICK: usize = 512;

/// Appends the records the backend forwarded over IPC, up to [`REMOTE_LOG_LINES_PER_TICK`] per
/// tick; the rest stay queued for the next one. Records the sink had to drop arrive as one
/// leading dropped-records frame, which becomes the usual `[remote] N log records dropped`
/// line. Worker thread only.
#[cfg(not(target_arch = "wasm32"))]
fn drain_remote_log_output(
    snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>,
    remote_log: &backend_ipc::RemoteLogBuffer,
) {
    for line in remote_log.drain(REMOTE_LOG_LINES_PER_TICK) {
        for text in remote_log_lines(&line) {
            append_process_log(snapshot, text);
        }
    }
}

/// Formats one forwarded backend record into the process-log lines it becomes.
///
/// First line: `[remote] <LEVEL> <logger>: <message>`. The Python level name travels inside the
/// text — like the child's `[stderr]` lines keep theirs — because the app's file log has one
/// `AI_BACKEND` line kind and no level parameter. A record with a traceback adds one
/// `[remote] <line>` per traceback line (the panel ring is line-based, and an untagged traceback
/// would read as if the app itself printed it); a frame reporting lost records contributes
/// `[remote] <n> log records dropped` first. These are log lines, not user-facing strings, so
/// they stay English and grep-able (`dev-docs/i18n_exclusions.md`). Pure, so it is unit-tested.
#[cfg(not(target_arch = "wasm32"))]
fn remote_log_lines(line: &backend_ipc::RemoteLogLine) -> Vec<String> {
    let mut lines = Vec::new();
    if line.dropped > 0 {
        lines.push(format!("[remote] {} log records dropped", line.dropped));
    }
    if line.is_record() {
        lines.push(format!("[remote] {} {}: {}", line.level, line.logger, line.message));
        if let Some(exc_text) = line.exc_text.as_deref() {
            lines.extend(exc_text.lines().map(|text| format!("[remote] {text}")));
        }
    }
    lines
}

#[cfg(not(target_arch = "wasm32"))]
fn append_process_log(snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>, line: String) {
    let now = Instant::now();
    let file_log_line = line.clone();
    match snapshot.lock() {
        Ok(mut guard) => {
            guard.logs.push_back(line);
            while guard.logs.len() > AI_BACKEND_LOG_LIMIT {
                guard.logs.pop_front();
            }
            guard.updated_at = Some(now);
        }
        Err(mut poisoned) => {
            let guard = poisoned.get_mut();
            guard.logs.push_back(line);
            while guard.logs.len() > AI_BACKEND_LOG_LIMIT {
                guard.logs.pop_front();
            }
            guard.updated_at = Some(now);
        }
    }
    runtime_log::log_ai_backend(file_log_line);
}

#[cfg(not(target_arch = "wasm32"))]
fn update_process_status(
    snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>,
    running: bool,
    status: String,
) {
    let now = Instant::now();
    let status_for_file_log = status.clone();
    match snapshot.lock() {
        Ok(mut guard) => {
            guard.running = running;
            guard.status = status;
            guard.updated_at = Some(now);
        }
        Err(mut poisoned) => {
            let guard = poisoned.get_mut();
            guard.running = running;
            guard.status = status;
            guard.updated_at = Some(now);
        }
    }
    runtime_log::log_ai_backend(format!(
        "[status] {status_for_file_log} (running={running})"
    ));
}

#[cfg(not(target_arch = "wasm32"))]
fn set_autostart_value(snapshot: &Arc<Mutex<AiBackendProcessSnapshot>>, auto_start: bool) {
    let now = Instant::now();
    match snapshot.lock() {
        Ok(mut guard) => {
            guard.auto_start = auto_start;
            guard.updated_at = Some(now);
        }
        Err(mut poisoned) => {
            let guard = poisoned.get_mut();
            guard.auto_start = auto_start;
            guard.updated_at = Some(now);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn format_exit_code(code: Option<i32>) -> String {
    code.map(|value| tf!("ai_backend.supervisor.exit_code", value = value))
        .unwrap_or_else(|| t!("ai_backend.supervisor.exit_signal").to_string())
}

/// Reads `General.<AI_BACKEND_AUTOSTART_KEY>` from `user_settings_file`.
///
/// Defaults to `true` when the file is missing, unreadable, malformed, or the key is
/// absent / not a boolean. A read or parse failure is logged (the file is never
/// touched here); the read goes through the ms-config user-config reader so the
/// storage owner decides how the document is located and parsed.
pub fn load_ai_backend_autostart(user_settings_file: &Path) -> bool {
    let payload = match config::ort_load_guard::read_user_config_root(user_settings_file) {
        Ok(payload) => payload,
        Err(err) => {
            runtime_log::log_warn(format!(
                "[ai-backend] failed to read AI backend autostart flag; path={}; using default=true; error={err}",
                user_settings_file.display()
            ));
            return true;
        }
    };
    payload
        .get("General")
        .and_then(Value::as_object)
        .and_then(|general| general.get(AI_BACKEND_AUTOSTART_KEY))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// Persists `General.<AI_BACKEND_AUTOSTART_KEY> = enabled` through the serialized
/// user-config read-modify-write ([`config::update_user_config_file`]); every other key
/// is preserved and a malformed file is never overwritten.
///
/// # Errors
/// Returns the formatted read/parse/write failure; nothing is written on error.
pub fn save_ai_backend_autostart(user_settings_file: &Path, enabled: bool) -> Result<(), String> {
    config::update_user_config_file(user_settings_file, |root| {
        let root_obj = root
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("user config root must be an object"))?;
        let general = root_obj
            .entry("General".to_string())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !general.is_object() {
            *general = Value::Object(serde_json::Map::new());
        }
        let general_obj = general
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("General must be an object"))?;
        general_obj.insert(AI_BACKEND_AUTOSTART_KEY.to_string(), Value::Bool(enabled));
        Ok(())
    })
    .map_err(|err| err.to_string())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::{
        AiBackendProcessCommand, AiBackendProcessSnapshot, AutostartDeferral, AutostartPoll, BackendSpawnBlocker, WsPortLine, backend_payload_is_current,
        check_backend_spawnable, check_backend_spawnable_on, command_cancels_autostart, drain_remote_log_output, load_ai_backend_autostart, parse_ws_port_line, remote_log_lines,
        save_ai_backend_autostart, BACKEND_START_WATCH_DEADLINE, settle_start_watch, autostart_poll_allowed, maintenance_refuses,
    };
    use crate::ai_backend_maintenance::{AcquireDecision, BackendStartRefusal, LeaseToken, MaintenanceHolder, MaintenanceState, ReleaseDecision};
    use web_time::{Duration, Instant};
    use std::sync::{Arc, Mutex};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The start watch ends on a connect AFTER the launch, or when the process is gone; an
    /// older connect (the previous process) and a live, silent process keep it.
    #[test]
    fn start_watch_ends_on_a_fresh_connect_or_a_dead_process() {
        let launch = Instant::now();
        let now = launch + Duration::from_secs(1);
        let later = launch + Duration::from_millis(500);
        let earlier = launch.checked_sub(Duration::from_millis(500));
        assert_eq!(settle_start_watch(None, true, Some(later), now), None, "no launch, nothing to watch");
        assert_eq!(settle_start_watch(Some(launch), true, None, now), Some(launch), "still booting");
        assert_eq!(settle_start_watch(Some(launch), true, Some(later), now), None, "connected after the launch");
        assert_eq!(settle_start_watch(Some(launch), true, Some(launch), now), None, "connected at the launch instant");
        if let Some(earlier) = earlier {
            assert_eq!(settle_start_watch(Some(launch), true, Some(earlier), now), Some(launch), "a connect of the previous process");
        }
        assert_eq!(settle_start_watch(Some(launch), false, None, now), None, "the process is gone");
    }

    /// Restart: the new watch is stamped after the old process was stopped, so the old
    /// process's last health answer — completed during the stop, stamped before the new launch —
    /// keeps the new watch running; only the new process's connect ends it.
    #[test]
    fn restart_watch_ignores_the_old_process_late_answer() {
        let Some(old_launch) = Instant::now().checked_sub(Duration::from_secs(10)) else {
            return;
        };
        let old_answer = old_launch + Duration::from_secs(9);
        let new_launch = old_launch + Duration::from_secs(9) + Duration::from_millis(1);
        let now = new_launch + Duration::from_millis(200);
        assert_eq!(settle_start_watch(Some(new_launch), true, Some(old_answer), now), Some(new_launch));
        let new_answer = new_launch + Duration::from_millis(100);
        assert_eq!(settle_start_watch(Some(new_launch), true, Some(new_answer), now), None);
    }

    /// A launched process that never connects stops counting as "starting" at the deadline.
    #[test]
    fn start_watch_expires_at_the_deadline() {
        let launch = Instant::now();
        let just_before = launch + BACKEND_START_WATCH_DEADLINE - Duration::from_millis(1);
        let at_deadline = launch + BACKEND_START_WATCH_DEADLINE;
        assert_eq!(settle_start_watch(Some(launch), true, None, just_before), Some(launch));
        assert_eq!(settle_start_watch(Some(launch), true, None, at_deadline), None);
    }

    /// Without a gate the autostart fires on the first poll, exactly once.
    #[test]
    fn ungated_autostart_fires_once() {
        let mut deferral = AutostartDeferral::new(true, None);
        assert_eq!(deferral.poll(), AutostartPoll::Fire);
        assert_eq!(deferral.poll(), AutostartPoll::Idle);
        let mut off = AutostartDeferral::new(false, Some(Box::new(|| true)));
        assert_eq!(off.poll(), AutostartPoll::Idle, "autostart off never fires");
    }

    /// A closed gate defers; the first poll after it opens fires, and only once.
    #[test]
    fn gated_autostart_waits_for_the_gate() {
        let open = Arc::new(AtomicBool::new(false));
        let gate_open = Arc::clone(&open);
        let mut deferral = AutostartDeferral::new(true, Some(Box::new(move || gate_open.load(Ordering::SeqCst))));
        assert_eq!(deferral.poll(), AutostartPoll::Deferred);
        assert_eq!(deferral.poll(), AutostartPoll::Deferred);
        open.store(true, Ordering::SeqCst);
        assert_eq!(deferral.poll(), AutostartPoll::Fire);
        assert_eq!(deferral.poll(), AutostartPoll::Idle);
    }

    /// A user command cancels a deferred autostart; it never fires afterwards.
    #[test]
    fn user_intent_cancels_a_deferred_autostart() {
        let mut deferral = AutostartDeferral::new(true, Some(Box::new(|| false)));
        assert_eq!(deferral.poll(), AutostartPoll::Deferred);
        assert!(deferral.cancel(), "a pending autostart was cancelled");
        assert!(!deferral.cancel(), "a second cancel finds nothing pending");
        assert_eq!(deferral.poll(), AutostartPoll::Idle);

        for command in [AiBackendProcessCommand::Start, AiBackendProcessCommand::Stop, AiBackendProcessCommand::Restart, AiBackendProcessCommand::SetAutoStart(false)] {
            assert!(command_cancels_autostart(&command), "{command:?} must cancel");
        }
        assert!(!command_cancels_autostart(&AiBackendProcessCommand::SetAutoStart(true)));
        assert!(!command_cancels_autostart(&AiBackendProcessCommand::Shutdown));
    }

    /// A maintenance lease refuses Start and Restart (and only those) while held, and a
    /// refused start leaves a deferred autostart armed: it is not polled during the lease and
    /// fires on the first poll after the release.
    #[test]
    fn maintenance_holds_starts_and_defers_the_autostart() {
        let mut state = MaintenanceState::default();
        let token = acquire_token(&mut state);
        for command in [AiBackendProcessCommand::Start, AiBackendProcessCommand::Restart] {
            assert_eq!(maintenance_refuses(&command, &state), Some(BackendStartRefusal::Maintenance(MaintenanceHolder::PythonDependencies)), "{command:?}");
        }
        for command in [AiBackendProcessCommand::Stop, AiBackendProcessCommand::SetAutoStart(true), AiBackendProcessCommand::Shutdown] {
            assert_eq!(maintenance_refuses(&command, &state), None, "{command:?}");
        }

        let mut deferral = AutostartDeferral::new(true, None);
        assert!(!autostart_poll_allowed(&state), "no autostart poll while the lease is held");
        assert!(deferral.is_armed(), "the held autostart stays armed");
        assert!(matches!(state.on_release(&token), ReleaseDecision::Restore { start: false, .. }));
        assert!(autostart_poll_allowed(&state));
        assert_eq!(deferral.poll(), AutostartPoll::Fire, "the autostart runs after the release");
        assert_eq!(maintenance_refuses(&AiBackendProcessCommand::Start, &state), None);
    }

    /// Grants a lease on `state` for the tests above through the real request path and returns
    /// its token.
    fn acquire_token(state: &mut MaintenanceState) -> LeaseToken {
        let (tx, rx) = std::sync::mpsc::channel();
        let answered = std::thread::spawn(move || {
            let lease = crate::ai_backend_maintenance::acquire_with(Some(&tx), MaintenanceHolder::PythonDependencies, Duration::from_secs(5), || false);
            // Keep the lease alive until the thread ends; its release is not read here.
            lease.is_ok()
        });
        let Ok(AiBackendProcessCommand::AcquireMaintenance(request)) = rx.recv_timeout(Duration::from_secs(5)) else {
            panic!("no acquisition request");
        };
        assert!(matches!(state.on_acquire(request.token(), request.holder(), false), AcquireDecision::Grant { stop_first: false }));
        request.answer(Ok(()));
        assert!(answered.join().unwrap_or(false), "the acquisition was granted");
        request.token().clone()
    }

    /// A payload without `docstore.py` next to `ai_backend.py` is refused.
    #[test]
    fn payload_without_docstore_is_outdated() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("ai_backend.py"), b"")?;
        assert!(!backend_payload_is_current(dir.path()));
        // A directory with the marker's name is not the module.
        std::fs::create_dir(dir.path().join("docstore.py"))?;
        assert!(!backend_payload_is_current(dir.path()));
        std::fs::remove_dir(dir.path().join("docstore.py"))?;
        std::fs::write(dir.path().join("docstore.py"), b"")?;
        assert!(backend_payload_is_current(dir.path()));
        Ok(())
    }

    /// The spawn preconditions fail in the spawn's order: script, payload, interpreter.
    #[test]
    fn spawn_preconditions_report_the_first_blocker() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        assert_eq!(check_backend_spawnable(dir.path()), Err(BackendSpawnBlocker::ScriptMissing));
        std::fs::write(dir.path().join("ai_backend.py"), b"")?;
        assert_eq!(check_backend_spawnable(dir.path()), Err(BackendSpawnBlocker::PayloadOutdated));
        std::fs::write(dir.path().join("docstore.py"), b"")?;
        // The interpreter lookup is confined to `app_dir` (venv / installer_files), so an
        // empty temp dir has none whatever Python the machine has.
        assert!(matches!(check_backend_spawnable(dir.path()), Err(BackendSpawnBlocker::PythonMissing(_))));
        Ok(())
    }

    /// An unavailable platform is reported first, before any file is looked at, and the
    /// blocker carries the localized platform message.
    #[test]
    fn unavailable_platform_blocks_before_the_disk_checks() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("ai_backend.py"), b"")?;
        std::fs::write(dir.path().join("docstore.py"), b"")?;
        let unavailable = ms_platform::Unavailable::new(
            ms_platform::PlatformFeature::PythonBackend,
            ms_platform::UnavailableReason::NotOnThisPlatform,
        );
        assert_eq!(
            check_backend_spawnable_on(Err(unavailable), dir.path()),
            Err(BackendSpawnBlocker::PlatformUnavailable(unavailable))
        );
        assert_eq!(unavailable.to_string(), unavailable.user_message());
        // On a desktop host the real gate passes and the disk checks decide.
        let empty = tempfile::tempdir()?;
        assert_eq!(check_backend_spawnable(empty.path()), Err(BackendSpawnBlocker::ScriptMissing));
        Ok(())
    }

    #[test]
    fn autostart_defaults_true_and_round_trips_through_user_config() {
        let dir = std::env::temp_dir().join(format!("ms-settings-ui-p2a-autostart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("user_config.json");

        assert!(load_ai_backend_autostart(&path), "missing file defaults to true");
        std::fs::write(&path, "{not json").expect("seed broken config");
        assert!(load_ai_backend_autostart(&path), "malformed file defaults to true");

        std::fs::write(&path, r#"{"General":{"keep":"x"}}"#).expect("seed config");
        save_ai_backend_autostart(&path, false).expect("save");
        assert!(!load_ai_backend_autostart(&path));
        let root: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read back")).expect("parse back");
        assert_eq!(root["General"]["keep"], serde_json::json!("x"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    /// A well-formed marker line yields the parsed port.
    #[test]
    fn parses_valid_ws_port_line() {
        assert_eq!(parse_ws_port_line("MS_BACKEND_WS_PORT=54321"), WsPortLine::Port(54321));
        // Ephemeral resolution never reports 0, but 0 is still a valid u16 and must
        // not be treated as malformed.
        assert_eq!(parse_ws_port_line("MS_BACKEND_WS_PORT=0"), WsPortLine::Port(0));
    }

    /// The marker with a non-numeric or out-of-range value is malformed, not a
    /// silent 0 and not a panic.
    #[test]
    fn rejects_malformed_ws_port_line() {
        assert_eq!(parse_ws_port_line("MS_BACKEND_WS_PORT="), WsPortLine::Malformed);
        assert_eq!(parse_ws_port_line("MS_BACKEND_WS_PORT=abc"), WsPortLine::Malformed);
        // 70000 > u16::MAX: checked parse rejects it instead of truncating.
        assert_eq!(parse_ws_port_line("MS_BACKEND_WS_PORT=70000"), WsPortLine::Malformed);
    }

    /// A forwarded backend record becomes one tagged line, its traceback follows line by line
    /// (each tagged, so it cannot read as an app line), and a dropped-records frame is one
    /// line. A replayed record formats like any other.
    #[test]
    fn remote_log_lines_tag_every_line() {
        let record = ms_backend_ipc::RemoteLogLine {
            ts_unix_s: 1.5,
            level: "WARNING".to_string(),
            logger: "modules.ai_backend.ipc.dispatcher".to_string(),
            message: "slow reader".to_string(),
            exc_text: Some(
                "Traceback (most recent call last):\n  File \"a.py\", line 1\nValueError: bad"
                    .to_string(),
            ),
            replay: false,
            dropped: 0,
        };
        assert_eq!(
            remote_log_lines(&record),
            vec![
                "[remote] WARNING modules.ai_backend.ipc.dispatcher: slow reader".to_string(),
                "[remote] Traceback (most recent call last):".to_string(),
                "[remote]   File \"a.py\", line 1".to_string(),
                "[remote] ValueError: bad".to_string(),
            ]
        );

        let dropped = ms_backend_ipc::RemoteLogLine {
            ts_unix_s: 0.0,
            level: String::new(),
            logger: String::new(),
            message: String::new(),
            exc_text: None,
            replay: false,
            dropped: 7,
        };
        assert_eq!(
            remote_log_lines(&dropped),
            vec!["[remote] 7 log records dropped".to_string()]
        );

        let replay = ms_backend_ipc::RemoteLogLine {
            ts_unix_s: 0.0,
            level: "INFO".to_string(),
            logger: "root".to_string(),
            message: "boot".to_string(),
            exc_text: None,
            replay: true,
            dropped: 0,
        };
        assert_eq!(
            remote_log_lines(&replay),
            vec!["[remote] INFO root: boot".to_string()]
        );
    }

    /// Records the bounded sink had to drop reach the panel and the file log through the same
    /// `[remote] … dropped` line as the backend's own queue overflow, and the records that
    /// survived follow them.
    #[test]
    fn drain_reports_client_side_drops() {
        let snapshot = Arc::new(Mutex::new(AiBackendProcessSnapshot::new(false)));
        let buffer = ms_backend_ipc::RemoteLogBuffer::new(2);
        for i in 0..4 {
            buffer.push(ms_backend_ipc::RemoteLogLine {
                ts_unix_s: f64::from(i),
                level: "INFO".to_string(),
                logger: "root".to_string(),
                message: format!("boot {i}"),
                exc_text: None,
                replay: false,
                dropped: 0,
            });
        }

        drain_remote_log_output(&snapshot, &buffer);

        let logs: Vec<String> = snapshot
            .lock()
            .expect("process snapshot")
            .logs
            .iter()
            .cloned()
            .collect();
        assert_eq!(
            logs,
            vec![
                "[remote] 2 log records dropped".to_string(),
                "[remote] INFO root: boot 2".to_string(),
                "[remote] INFO root: boot 3".to_string(),
            ]
        );
        assert!(buffer.is_empty(), "draining the sink empties it");
    }

    /// Ordinary backend log lines without the marker are ignored.
    #[test]
    fn ignores_non_marker_lines() {
        assert_eq!(parse_ws_port_line("hello world"), WsPortLine::NotPortLine);
        // The marker must be a prefix; an embedded occurrence does not match.
        assert_eq!(
            parse_ws_port_line("info: MS_BACKEND_WS_PORT=8080"),
            WsPortLine::NotPortLine
        );
    }
}
