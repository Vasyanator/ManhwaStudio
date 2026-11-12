/*
FILE OVERVIEW: crates/ms-settings-ui/src/ai_backend_maintenance.rs
The backend MAINTENANCE LEASE: while a job changes the Python environment (the launcher's
Python-dependencies repair, the PyTorch upgrade), the app-spawned AI backend is stopped and no
Start / Restart / autostart may launch it; when the lease drops, the previous running state is
restored.

Main types:
- `MaintenanceHolder`: which job holds the lease (its localized `label` names it in every text).
- `MaintenanceRefusal`: why an acquisition failed (already held, supervisor gone, timeout, a
  backend this app did not spawn is reachable); `BackendStartRefusal`: why a start is refused now.
- `LeaseToken` / `MaintenanceRequest`: the opaque payloads of the supervisor's
  `AcquireMaintenance` / `ReleaseMaintenance` commands. Neither has a public constructor, so code
  outside this module can neither request a lease except through `AiBackendHandle::
  acquire_maintenance` nor forge a release of somebody else's lease.
- `MaintenanceLease`: the RAII grant. Its `Drop` (also during panic unwinding) sends the release.
- `MaintenanceState`: the pure worker-side state machine the process worker consults
  (`ai_backend_supervisor.rs`); unit-tested without a process.
- `acquire_with`: the blocking acquisition over the worker channel, with an injectable external
  backend probe; `external_backend_reachable`: the real probe (native only).

Notes:
- Acquisition blocks (reply wait, socket probe): worker threads only, never the GUI thread.
- The external-backend probe is a raw AF_UNIX connect on unix (not `BackendClient::connect`, whose
  `hello` read has no timeout and would hang on a listening-but-stuck backend). On Windows the
  backend endpoint (port + token) is published only by our own child, so a backend this app did
  not spawn can neither be reached nor detected there: the probe reports none.
*/

use crate::ai_backend_supervisor::AiBackendProcessCommand;
use ms_log::runtime_log;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use web_time::Duration;

/// How long [`acquire_with`] (through `AiBackendHandle::acquire_maintenance`) waits for the
/// process worker's answer. The worker answers after stopping its backend (a kill plus a reap,
/// well under a second); the margin covers a worker busy with a spawn or a slow kill.
pub const MAINTENANCE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the unix external-backend probe waits for its connect. A connect to a socket nobody
/// listens on fails at once; one that blocks means a listener exists (its backlog is full).
#[cfg(all(unix, not(target_arch = "wasm32")))]
const EXTERNAL_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Which job holds the maintenance lease. Shown to the user in every refusal and status text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceHolder {
    /// The launcher's Python-dependencies tab (repair one / repair all).
    PythonDependencies,
    /// The launcher's PyTorch upgrade.
    TorchUpgrade,
    /// The launcher's Python environment console (held while its shell runs).
    PythonConsole,
}

impl MaintenanceHolder {
    /// The localized name of the job, used inside the lease texts.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::PythonDependencies => t!("ai_backend.supervisor.maintenance_holder_python_dependencies_label").to_string(),
            Self::TorchUpgrade => t!("ai_backend.supervisor.maintenance_holder_torch_upgrade_label").to_string(),
            Self::PythonConsole => t!("ai_backend.supervisor.maintenance_holder_python_console_label").to_string(),
        }
    }
}

/// Why a maintenance lease was not granted. Nothing was changed when any of these is returned:
/// a refused or timed-out acquisition leaves no lease behind (a late grant is released at once).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceRefusal {
    /// Another job holds the lease; carries that job.
    AlreadyHeld(MaintenanceHolder),
    /// The backend process worker is gone (the app is closing).
    SupervisorGone,
    /// The worker did not answer within the acquisition timeout.
    Timeout,
    /// A backend this app did not spawn answers on the backend socket (unix only; it may hold
    /// the same Python environment open, and the app cannot stop it).
    ExternalBackendRunning,
}

impl MaintenanceRefusal {
    /// The localized user-facing explanation, naming what to do next.
    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::AlreadyHeld(holder) => tf!("ai_backend.supervisor.maintenance_already_held_error", holder = holder.label()),
            Self::SupervisorGone => t!("ai_backend.supervisor.maintenance_supervisor_gone_error").to_string(),
            Self::Timeout => t!("ai_backend.supervisor.maintenance_timeout_error").to_string(),
            Self::ExternalBackendRunning => t!("ai_backend.supervisor.maintenance_external_backend_error").to_string(),
        }
    }
}

impl std::fmt::Display for MaintenanceRefusal {
    /// The localized [`MaintenanceRefusal::user_message`].
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_message())
    }
}

impl std::error::Error for MaintenanceRefusal {}

/// Why a backend Start / Restart / autostart is refused right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendStartRefusal {
    /// A maintenance lease is held; carries its holder. The backend may start again once the
    /// lease drops (and is restarted automatically if it was running before).
    Maintenance(MaintenanceHolder),
}

impl BackendStartRefusal {
    /// The localized user-facing explanation (panel hover text, process status, log line).
    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::Maintenance(holder) => tf!("ai_backend.supervisor.maintenance_start_refused_error", holder = holder.label()),
        }
    }
}

/// Source of fresh lease ids; ids are never reused within a process, so a stale release can
/// never match a newer lease.
static NEXT_LEASE_ID: AtomicU64 = AtomicU64::new(1);

/// Opaque identity of one acquisition. No public constructor: only [`acquire_with`] mints one,
/// so a `ReleaseMaintenance` for a lease the sender does not hold cannot be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseToken {
    id: u64,
}

impl LeaseToken {
    /// A token no other acquisition of this process has.
    fn mint() -> Self {
        Self { id: NEXT_LEASE_ID.fetch_add(1, Ordering::Relaxed) }
    }
}

/// The payload of `AiBackendProcessCommand::AcquireMaintenance`: the token, the holder and the
/// channel the worker answers on. Built only by [`acquire_with`].
#[derive(Debug, Clone)]
pub struct MaintenanceRequest {
    token: LeaseToken,
    holder: MaintenanceHolder,
    reply: Sender<Result<(), MaintenanceRefusal>>,
}

impl MaintenanceRequest {
    /// The token the worker records for a grant.
    pub(crate) fn token(&self) -> &LeaseToken {
        &self.token
    }

    /// The job asking for the lease.
    pub(crate) fn holder(&self) -> MaintenanceHolder {
        self.holder
    }

    /// Sends the worker's answer. An acquirer that already gave up (timeout) is logged: its own
    /// release follows in the command queue and undoes a grant.
    pub(crate) fn answer(&self, result: Result<(), MaintenanceRefusal>) {
        if self.reply.send(result).is_err() {
            runtime_log::log_info(format!(
                "[ai-backend] maintenance answer for lease {} ({:?}) not delivered: the acquirer gave up; its release follows",
                self.token.id, self.holder
            ));
        }
    }
}

/// A granted maintenance lease. While it lives, the app-spawned backend stays stopped and every
/// Start / Restart / autostart is refused with [`BackendStartRefusal::Maintenance`]. Dropping it
/// (normally, or while a panic unwinds) sends the release, after which the worker restarts the
/// backend if it was running at acquisition and the user did not press Stop meanwhile. An inert
/// lease (no process worker: `--no-ai`, a platform without the backend) releases nothing.
#[must_use = "dropping the lease ends the maintenance at once"]
#[derive(Debug)]
pub struct MaintenanceLease {
    token: LeaseToken,
    holder: MaintenanceHolder,
    tx: Option<Sender<AiBackendProcessCommand>>,
}

impl MaintenanceLease {
    /// The job this lease was granted to.
    #[must_use]
    pub fn holder(&self) -> MaintenanceHolder {
        self.holder
    }
}

impl Drop for MaintenanceLease {
    fn drop(&mut self) {
        let Some(tx) = self.tx.take() else {
            return;
        };
        let token = LeaseToken { id: self.token.id };
        if tx.send(AiBackendProcessCommand::ReleaseMaintenance(token)).is_err() {
            // Only when the worker exited, i.e. the app is shutting down: nothing to restore.
            runtime_log::log_info(format!(
                "[ai-backend] maintenance lease {} ({:?}) released after the process worker exited (app closing)",
                self.token.id, self.holder
            ));
        }
    }
}

/// The lease the worker currently honours.
#[derive(Debug)]
struct ActiveLease {
    token: LeaseToken,
    holder: MaintenanceHolder,
    /// Whether the worker's own backend ran at acquisition and must be started again on release.
    /// Cleared by a user Stop during the maintenance: user intent wins.
    restore_running: bool,
}

/// What the worker does with an acquisition request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcquireDecision {
    /// Granted: stop the own backend first when `stop_first`, then answer `Ok`.
    Grant { stop_first: bool },
    /// Refused: answer with the refusal; nothing changes.
    Refuse(MaintenanceRefusal),
}

/// What the worker does with a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleaseDecision {
    /// The active lease ended (its holder is carried for the texts); start the backend again
    /// when `start`.
    Restore { holder: MaintenanceHolder, start: bool },
    /// The token is not the active lease (a timed-out acquisition that was never granted, or
    /// one already released): ignore it.
    StaleIgnored,
}

/// The process worker's maintenance state: at most one active lease. Pure (no process, no I/O),
/// owned by the worker thread; the GUI sees only the holder mirrored into the process snapshot.
#[derive(Debug, Default)]
pub(crate) struct MaintenanceState {
    active: Option<ActiveLease>,
}

impl MaintenanceState {
    /// Decides an acquisition. `own_backend_running` is whether the worker's child is alive now;
    /// a grant remembers it as the state to restore. A second acquisition while one is active is
    /// refused with the active holder.
    pub(crate) fn on_acquire(&mut self, token: &LeaseToken, holder: MaintenanceHolder, own_backend_running: bool) -> AcquireDecision {
        if let Some(active) = self.active.as_ref() {
            return AcquireDecision::Refuse(MaintenanceRefusal::AlreadyHeld(active.holder));
        }
        self.active = Some(ActiveLease { token: token.clone(), holder, restore_running: own_backend_running });
        AcquireDecision::Grant { stop_first: own_backend_running }
    }

    /// Why a Start / Restart / autostart must not launch the backend now (`None`: it may).
    pub(crate) fn on_start_like(&self) -> Option<BackendStartRefusal> {
        self.active.as_ref().map(|active| BackendStartRefusal::Maintenance(active.holder))
    }

    /// A user Stop: the backend must stay stopped after the maintenance too.
    pub(crate) fn on_user_stop(&mut self) {
        if let Some(active) = self.active.as_mut() {
            active.restore_running = false;
        }
    }

    /// Decides a release: only the active lease's own token ends it.
    pub(crate) fn on_release(&mut self, token: &LeaseToken) -> ReleaseDecision {
        match self.active.take() {
            Some(active) if active.token == *token => ReleaseDecision::Restore { holder: active.holder, start: active.restore_running },
            other => {
                self.active = other;
                ReleaseDecision::StaleIgnored
            }
        }
    }

    /// The active lease's holder, if any.
    pub(crate) fn holder(&self) -> Option<MaintenanceHolder> {
        self.active.as_ref().map(|active| active.holder)
    }
}

/// Acquires a lease for `holder` over the process worker channel `tx` (`None`: no worker, the
/// lease is inert). Sends the request, waits at most `timeout` for the answer, and after a grant
/// asks `external_backend_reachable`; a `true` there drops the lease again (restoring the own
/// backend) and fails. Blocking: worker threads only.
///
/// # Errors
/// [`MaintenanceRefusal::SupervisorGone`] when the worker is gone before or while answering;
/// [`MaintenanceRefusal::AlreadyHeld`] as answered by the worker; [`MaintenanceRefusal::Timeout`]
/// when no answer came in time (the own token is released, so a late grant cannot leak);
/// [`MaintenanceRefusal::ExternalBackendRunning`] when the probe found a foreign backend.
pub(crate) fn acquire_with(
    tx: Option<&Sender<AiBackendProcessCommand>>,
    holder: MaintenanceHolder,
    timeout: Duration,
    external_backend_reachable: impl FnOnce() -> bool,
) -> Result<MaintenanceLease, MaintenanceRefusal> {
    let token = LeaseToken::mint();
    let lease = match tx {
        None => {
            runtime_log::log_info(format!("[ai-backend] maintenance lease {} ({holder:?}) is inert: no backend process worker in this process", token.id));
            MaintenanceLease { token, holder, tx: None }
        }
        Some(tx) => {
            let (reply_tx, reply_rx) = mpsc::channel();
            let request = MaintenanceRequest { token: token.clone(), holder, reply: reply_tx };
            if tx.send(AiBackendProcessCommand::AcquireMaintenance(request)).is_err() {
                runtime_log::log_warn(format!("[ai-backend] maintenance lease for {holder:?} refused: the process worker is gone"));
                return Err(MaintenanceRefusal::SupervisorGone);
            }
            match reply_rx.recv_timeout(timeout) {
                Ok(Ok(())) => MaintenanceLease { token, holder, tx: Some(tx.clone()) },
                Ok(Err(refusal)) => {
                    runtime_log::log_info(format!("[ai-backend] maintenance lease for {holder:?} refused by the worker: {refusal:?}"));
                    return Err(refusal);
                }
                Err(RecvTimeoutError::Timeout) => {
                    // The request may still be granted later; the release queued behind it in the
                    // same FIFO channel undoes that grant, and is ignored if none happens.
                    let id = token.id;
                    if tx.send(AiBackendProcessCommand::ReleaseMaintenance(token)).is_err() {
                        runtime_log::log_info(format!("[ai-backend] release of timed-out maintenance lease {id} not delivered: the process worker is gone"));
                    }
                    runtime_log::log_warn(format!(
                        "[ai-backend] maintenance lease {id} for {holder:?} timed out after {} ms; released",
                        timeout.as_millis()
                    ));
                    return Err(MaintenanceRefusal::Timeout);
                }
                Err(RecvTimeoutError::Disconnected) => {
                    runtime_log::log_warn(format!("[ai-backend] maintenance lease for {holder:?}: the process worker exited before answering"));
                    return Err(MaintenanceRefusal::SupervisorGone);
                }
            }
        }
    };
    if external_backend_reachable() {
        runtime_log::log_warn(format!(
            "[ai-backend] maintenance lease {} for {holder:?} refused: a backend this app did not spawn answers on {}",
            lease.token.id,
            ms_backend_ipc::backend_socket_path().display()
        ));
        drop(lease);
        return Err(MaintenanceRefusal::ExternalBackendRunning);
    }
    runtime_log::log_info(format!("[ai-backend] maintenance lease {} granted to {holder:?}", lease.token.id));
    Ok(lease)
}

/// Whether a backend answers on the fixed backend socket (unix): run right after the worker
/// stopped its own child, so a listener there is a backend this app did not spawn. Blocks up to
/// [`EXTERNAL_PROBE_TIMEOUT`]: worker threads only. Rule: [`socket_has_listener`].
#[cfg(all(unix, not(target_arch = "wasm32")))]
pub(crate) fn external_backend_reachable() -> bool {
    socket_has_listener(&ms_backend_ipc::backend_socket_path(), EXTERNAL_PROBE_TIMEOUT)
}

/// Whether something listens on the AF_UNIX socket `path`. A connect that succeeds, or does not
/// finish within `timeout` (a listener whose backlog is full), counts as a listener; "no such
/// file" or "connection refused" (a stale socket file) as none; any other connect error as none,
/// with a warning. Fails CLOSED (`true`) when the probe thread cannot run: changing an
/// environment a live backend uses is the harm the caller guards against.
#[cfg(all(unix, not(target_arch = "wasm32")))]
fn socket_has_listener(path: &std::path::Path, timeout: Duration) -> bool {
    use std::os::unix::net::UnixStream;

    let (tx, rx) = mpsc::channel();
    let probe_path = path.to_path_buf();
    // A throwaway thread: a connect to a listener with a full backlog blocks, and the probe
    // must stay bounded. The thread ends on its own when the connect returns.
    let spawned = std::thread::Builder::new().name("ai-backend-external-probe".to_string()).spawn(move || {
        let result = UnixStream::connect(&probe_path);
        if tx.send(result).is_err() {
            runtime_log::log_info("[ai-backend] external backend probe answered after its timeout");
        }
    });
    if let Err(err) = spawned {
        runtime_log::log_error(format!("[ai-backend] external backend probe thread not spawned ({err}); treating the socket as in use"));
        return true;
    }
    match rx.recv_timeout(timeout) {
        Ok(Ok(stream)) => {
            if let Err(err) = stream.shutdown(std::net::Shutdown::Both) {
                runtime_log::log_info(format!("[ai-backend] external backend probe: closing the probe connection failed: {err}"));
            }
            true
        }
        Ok(Err(err)) => {
            match err.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {}
                _ => runtime_log::log_warn(format!(
                    "[ai-backend] external backend probe on {}: unexpected connect error {err}; treating it as no backend",
                    path.display()
                )),
            }
            false
        }
        Err(RecvTimeoutError::Timeout) => {
            runtime_log::log_warn(format!("[ai-backend] external backend probe on {}: connect still pending after the timeout; a listener exists", path.display()));
            true
        }
        Err(RecvTimeoutError::Disconnected) => {
            runtime_log::log_error("[ai-backend] external backend probe thread ended without an answer; treating the socket as in use");
            true
        }
    }
}

/// Windows: the backend endpoint (port + token) is published only by this app's own child, so a
/// backend it did not spawn is unreachable AND undetectable; the probe always reports none.
#[cfg(all(not(unix), not(target_arch = "wasm32")))]
pub(crate) fn external_backend_reachable() -> bool {
    runtime_log::log_info("[ai-backend] external backend probe skipped: not detectable on this platform (endpoint known only for the own child)");
    false
}

/// The web build has no backend process at all.
#[cfg(target_arch = "wasm32")]
pub(crate) fn external_backend_reachable() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::{AcquireDecision, MaintenanceHolder, MaintenanceRefusal, MaintenanceState, ReleaseDecision, BackendStartRefusal, LeaseToken, acquire_with};
    use crate::ai_backend_supervisor::AiBackendProcessCommand;
    use std::sync::mpsc::{self, Receiver};
    use web_time::Duration;

    const HOLDER: MaintenanceHolder = MaintenanceHolder::PythonDependencies;

    /// The next command the fake worker received, if any within a short wait.
    fn next_command(rx: &Receiver<AiBackendProcessCommand>) -> Option<AiBackendProcessCommand> {
        rx.recv_timeout(Duration::from_secs(5)).ok()
    }

    /// Acquiring while the own backend runs stops it and restores it on release.
    #[test]
    fn acquire_while_running_stops_and_restores() {
        let mut state = MaintenanceState::default();
        let token = LeaseToken::mint();
        assert_eq!(state.on_acquire(&token, HOLDER, true), AcquireDecision::Grant { stop_first: true });
        assert_eq!(state.holder(), Some(HOLDER));
        assert_eq!(state.on_release(&token), ReleaseDecision::Restore { holder: HOLDER, start: true });
        assert_eq!(state.holder(), None);
    }

    /// Acquiring while idle stops nothing and starts nothing afterwards.
    #[test]
    fn acquire_while_idle_restores_nothing() {
        let mut state = MaintenanceState::default();
        let token = LeaseToken::mint();
        assert_eq!(state.on_acquire(&token, HOLDER, false), AcquireDecision::Grant { stop_first: false });
        assert_eq!(state.on_release(&token), ReleaseDecision::Restore { holder: HOLDER, start: false });
    }

    /// A second acquisition is refused naming the active holder, and leaves the first intact.
    #[test]
    fn second_acquire_is_refused_as_already_held() {
        let mut state = MaintenanceState::default();
        let first = LeaseToken::mint();
        let second = LeaseToken::mint();
        assert_eq!(state.on_acquire(&first, MaintenanceHolder::TorchUpgrade, true), AcquireDecision::Grant { stop_first: true });
        assert_eq!(
            state.on_acquire(&second, HOLDER, false),
            AcquireDecision::Refuse(MaintenanceRefusal::AlreadyHeld(MaintenanceHolder::TorchUpgrade))
        );
        assert_eq!(state.holder(), Some(MaintenanceHolder::TorchUpgrade));
        assert_eq!(state.on_release(&first), ReleaseDecision::Restore { holder: MaintenanceHolder::TorchUpgrade, start: true });
    }

    /// Start-like commands are refused exactly while a lease is held.
    #[test]
    fn start_like_is_refused_only_while_held() {
        let mut state = MaintenanceState::default();
        assert_eq!(state.on_start_like(), None);
        let token = LeaseToken::mint();
        assert_eq!(state.on_acquire(&token, HOLDER, false), AcquireDecision::Grant { stop_first: false });
        assert_eq!(state.on_start_like(), Some(BackendStartRefusal::Maintenance(HOLDER)));
        assert_eq!(state.on_release(&token), ReleaseDecision::Restore { holder: HOLDER, start: false });
        assert_eq!(state.on_start_like(), None);
    }

    /// A user Stop during the maintenance wins: nothing is restarted on release.
    #[test]
    fn user_stop_during_maintenance_cancels_the_restore() {
        let mut state = MaintenanceState::default();
        let token = LeaseToken::mint();
        assert_eq!(state.on_acquire(&token, HOLDER, true), AcquireDecision::Grant { stop_first: true });
        state.on_user_stop();
        assert_eq!(state.on_release(&token), ReleaseDecision::Restore { holder: HOLDER, start: false });
        // A Stop with no lease changes nothing.
        state.on_user_stop();
        assert_eq!(state.holder(), None);
    }

    /// A token that is not the active lease (never granted, or already released) is ignored and
    /// does not end the active lease.
    #[test]
    fn stale_release_is_ignored() {
        let mut state = MaintenanceState::default();
        let stale = LeaseToken::mint();
        assert_eq!(state.on_release(&stale), ReleaseDecision::StaleIgnored);
        let token = LeaseToken::mint();
        assert_eq!(state.on_acquire(&token, HOLDER, true), AcquireDecision::Grant { stop_first: true });
        assert_eq!(state.on_release(&stale), ReleaseDecision::StaleIgnored);
        assert_eq!(state.holder(), Some(HOLDER));
        assert_eq!(state.on_release(&token), ReleaseDecision::Restore { holder: HOLDER, start: true });
        assert_eq!(state.on_release(&token), ReleaseDecision::StaleIgnored, "a second release of the same token");
    }

    /// Answers the next acquisition on `rx` with `answer` and returns its token.
    fn answer_next_acquire(rx: &Receiver<AiBackendProcessCommand>, answer: Result<(), MaintenanceRefusal>) -> Option<LeaseToken> {
        match next_command(rx) {
            Some(AiBackendProcessCommand::AcquireMaintenance(request)) => {
                request.answer(answer);
                Some(request.token().clone())
            }
            _ => None,
        }
    }

    /// A granted lease sends the release of its own token when dropped.
    #[test]
    fn lease_drop_sends_its_release() {
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let token = answer_next_acquire(&rx, Ok(()));
            let released = match next_command(&rx) {
                Some(AiBackendProcessCommand::ReleaseMaintenance(released)) => Some(released),
                _ => None,
            };
            (token, released)
        });
        let lease = acquire_with(Some(&tx), HOLDER, Duration::from_secs(5), || false);
        assert!(matches!(&lease, Ok(lease) if lease.holder() == HOLDER));
        drop(lease);
        let (token, released) = worker.join().expect("fake worker");
        assert!(token.is_some());
        assert_eq!(token, released);
    }

    /// A panic while the lease is held still releases it (Drop runs during unwinding).
    #[test]
    fn lease_is_released_when_its_holder_panics() {
        let (tx, rx) = mpsc::channel();
        let holder_tx = tx.clone();
        let job = std::thread::spawn(move || {
            let lease = acquire_with(Some(&holder_tx), HOLDER, Duration::from_secs(5), || false);
            assert!(lease.is_ok());
            panic!("job failed while holding the lease");
        });
        let token = answer_next_acquire(&rx, Ok(()));
        assert!(job.join().is_err(), "the job panicked");
        match next_command(&rx) {
            Some(AiBackendProcessCommand::ReleaseMaintenance(released)) => assert_eq!(Some(released), token),
            other => panic!("expected a release, got {other:?}"),
        }
    }

    /// A worker that never answers: the acquisition times out and releases its own token, so a
    /// grant that arrives later is undone.
    #[test]
    fn timeout_releases_the_own_token() {
        let (tx, rx) = mpsc::channel();
        let result = acquire_with(Some(&tx), HOLDER, Duration::from_millis(50), || false);
        assert_eq!(result.err(), Some(MaintenanceRefusal::Timeout));
        let requested = match next_command(&rx) {
            Some(AiBackendProcessCommand::AcquireMaintenance(request)) => Some(request.token().clone()),
            _ => None,
        };
        let released = match next_command(&rx) {
            Some(AiBackendProcessCommand::ReleaseMaintenance(released)) => Some(released),
            _ => None,
        };
        assert!(requested.is_some());
        assert_eq!(requested, released);
    }

    /// A worker refusal is returned as is and nothing is released (nothing was granted).
    #[test]
    fn worker_refusal_is_returned() {
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let token = answer_next_acquire(&rx, Err(MaintenanceRefusal::AlreadyHeld(MaintenanceHolder::TorchUpgrade)));
            (token, rx.recv_timeout(Duration::from_millis(200)).is_err())
        });
        let result = acquire_with(Some(&tx), HOLDER, Duration::from_secs(5), || false);
        assert_eq!(result.err(), Some(MaintenanceRefusal::AlreadyHeld(MaintenanceHolder::TorchUpgrade)));
        let (token, nothing_more) = worker.join().expect("fake worker");
        assert!(token.is_some());
        assert!(nothing_more, "a refused acquisition sends no release");
    }

    /// A reachable foreign backend after the grant fails the acquisition and releases the lease.
    #[test]
    fn external_backend_refuses_and_releases() {
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let token = answer_next_acquire(&rx, Ok(()));
            let released = match next_command(&rx) {
                Some(AiBackendProcessCommand::ReleaseMaintenance(released)) => Some(released),
                _ => None,
            };
            (token, released)
        });
        let result = acquire_with(Some(&tx), HOLDER, Duration::from_secs(5), || true);
        assert_eq!(result.err(), Some(MaintenanceRefusal::ExternalBackendRunning));
        let (token, released) = worker.join().expect("fake worker");
        assert!(token.is_some());
        assert_eq!(token, released);
    }

    /// The socket probe: a live listener is found, a missing path and a stale socket file (its
    /// listener gone) are not. Uses a private temp directory, never the real backend socket.
    #[cfg(unix)]
    #[test]
    fn socket_probe_tells_a_listener_from_a_stale_file() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("backend.sock");
        assert!(!super::socket_has_listener(&path, Duration::from_secs(3)), "no socket file");
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        assert!(super::socket_has_listener(&path, Duration::from_secs(3)), "a live listener");
        drop(listener);
        assert!(path.exists(), "the socket file outlives its listener");
        assert!(!super::socket_has_listener(&path, Duration::from_secs(3)), "a stale socket file");
        Ok(())
    }

    /// A gone worker refuses as `SupervisorGone`; no worker at all gives an inert lease that
    /// releases nothing, while the external probe still decides.
    #[test]
    fn gone_or_missing_worker() {
        let (tx, rx) = mpsc::channel::<AiBackendProcessCommand>();
        drop(rx);
        assert_eq!(acquire_with(Some(&tx), HOLDER, Duration::from_secs(5), || false).err(), Some(MaintenanceRefusal::SupervisorGone));

        let inert = acquire_with(None, HOLDER, Duration::from_secs(5), || false);
        assert!(matches!(&inert, Ok(lease) if lease.tx.is_none()));
        assert_eq!(acquire_with(None, HOLDER, Duration::from_secs(5), || true).err(), Some(MaintenanceRefusal::ExternalBackendRunning));
    }
}
