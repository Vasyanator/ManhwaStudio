/*
File: crates/ms-launcher/src/pages/env_maintenance.rs

Purpose:
The ONE place where a launcher job that modifies the program's Python environment (the
dependencies repair, the PyTorch upgrade, a Python console session) enters maintenance: it composes the process-wide
environment-job slot (`ms_installer::python_deps`) and the AI backend's maintenance lease
(`ms_settings_ui::ai_backend_maintenance`) in a fixed order around the job.

Main responsibilities:
- `start_env_job`: on the GUI thread, take the slot (non-blocking; a held slot is a typed busy
  answer and nothing starts), spawn the named job thread; on that thread take the lease
  (blocking: it stops the backend), run the job with the slot proof, release the lease, then the
  slot, and only then send the result;
- `EnvJobHandle::poll`: the GUI side; a job thread that ended without a result (a panic) is
  reported as `EnvJobError::WorkerLost`, never as a job that runs forever;
- the job-kind -> lease-holder mapping (`holder_for`) and the user texts of every failure.

Notes:
- Order is the contract: slot before lease (two jobs never race for the backend), lease released
  before the slot (the backend is restored before another job can be admitted). `EnvMaintenance`
  states it by field order, which is drop order, also during a panic unwind.
- The job thread wakes the GUI (`RepaintOnDrop`) after the result was sent or the sender
  dropped, so a finished or lost job is seen without user input.
- Native only: neither the installer nor the backend supervisor's process worker exist on web.
*/

use std::sync::mpsc::{self, Receiver, TryRecvError};

use ms_installer::python_deps::{EnvJobBusy, EnvJobKind, PythonEnvJob, try_begin_env_job};
use ms_log::runtime_log;
use ms_settings_ui::ai_backend_maintenance::{MaintenanceHolder, MaintenanceRefusal};
use ms_settings_ui::ai_backend_supervisor::AiBackendHandle;
use ms_thread as thread;

/// Why an environment job could not be started; nothing runs and the slot stays as it was.
#[derive(Debug)]
pub(crate) enum EnvJobStartError {
    /// Another environment job holds the slot.
    Busy(EnvJobBusy),
    /// The OS refused to create the job thread; carries its error text. The slot was freed.
    Spawn(String),
}

impl EnvJobStartError {
    /// The localized user-facing explanation.
    pub(crate) fn user_message(&self) -> String {
        match self {
            Self::Busy(busy) => busy_message(*busy),
            Self::Spawn(err) => tf!("launcher.settings.python_deps.job_start_error", err = err),
        }
    }
}

/// Why a started environment job produced no result of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnvJobError {
    /// The maintenance lease was refused; the job did not run and nothing was changed.
    Maintenance(MaintenanceRefusal),
    /// The job thread ended without a result (it panicked). Unwinding released the lease and the
    /// slot; the environment may be partly changed.
    WorkerLost,
}

impl EnvJobError {
    /// The localized user-facing explanation.
    pub(crate) fn user_message(&self) -> String {
        match self {
            Self::Maintenance(refusal) => refusal.user_message(),
            Self::WorkerLost => t!("launcher.settings.python_deps.worker_lost_error").to_string(),
        }
    }
}

/// One poll of a running environment job.
#[derive(Debug)]
pub(crate) enum EnvJobPoll<T> {
    /// The job thread has not answered yet.
    Running,
    /// The job ended: its own result, or why it produced none. Polling again after this
    /// reports `WorkerLost` (the channel is closed), so the caller drops the handle.
    Finished(Result<T, EnvJobError>),
}

/// The GUI side of a started environment job. Dropping it does not stop the job (it runs to
/// completion; the result is then logged as undelivered).
#[derive(Debug)]
pub(crate) struct EnvJobHandle<T> {
    kind: EnvJobKind,
    rx: Receiver<Result<T, EnvJobError>>,
}

impl<T> EnvJobHandle<T> {
    /// Non-blocking (GUI-safe) check for the job's answer.
    pub(crate) fn poll(&self) -> EnvJobPoll<T> {
        match self.rx.try_recv() {
            Ok(result) => EnvJobPoll::Finished(result),
            Err(TryRecvError::Empty) => EnvJobPoll::Running,
            Err(TryRecvError::Disconnected) => {
                runtime_log::log_error(format!("[EnvJob] {:?}: the job thread ended without a result (panic); see the lines above", self.kind));
                EnvJobPoll::Finished(Err(EnvJobError::WorkerLost))
            }
        }
    }
}

/// The lease holder that represents environment-job `kind` to the backend supervisor. One
/// mapping, so a caller cannot pair a job with the wrong holder.
pub(crate) fn holder_for(kind: EnvJobKind) -> MaintenanceHolder {
    match kind {
        EnvJobKind::DependencyRepair => MaintenanceHolder::PythonDependencies,
        EnvJobKind::TorchUpgrade => MaintenanceHolder::TorchUpgrade,
        EnvJobKind::PythonConsole => MaintenanceHolder::PythonConsole,
    }
}

/// The localized "another job is changing the environment" text for a held slot. It is the
/// lease's own already-held message: both name the same situation to the user.
pub(crate) fn busy_message(busy: EnvJobBusy) -> String {
    MaintenanceRefusal::AlreadyHeld(holder_for(busy.running)).user_message()
}

/// Starts environment job `kind` running `work` on a new thread named `thread_name`.
///
/// GUI-safe: the slot is taken here without blocking; the maintenance lease (which stops the AI
/// backend, up to `MAINTENANCE_ACQUIRE_TIMEOUT`) is taken on the job thread, before `work`.
/// `work` receives the slot proof the installer workers require. After `work` returns, the lease
/// and then the slot are released, the result is sent and `repaint` is woken.
///
/// # Errors
/// [`EnvJobStartError::Busy`] when another environment job runs (nothing started);
/// [`EnvJobStartError::Spawn`] when the thread could not be created (logged; the slot is free).
pub(crate) fn start_env_job<T, W>(
    kind: EnvJobKind,
    backend: &AiBackendHandle,
    thread_name: &str,
    repaint: egui::Context,
    work: W,
) -> Result<EnvJobHandle<T>, EnvJobStartError>
where
    T: Send + 'static,
    W: FnOnce(&PythonEnvJob) -> T + Send + 'static,
{
    let backend = backend.clone();
    let holder = holder_for(kind);
    start_with(kind, || try_begin_env_job(kind), move || backend.acquire_maintenance(holder), thread_name, repaint, work)
}

/// [`start_env_job`] with the slot and lease steps injected (tests here and in
/// `python_console.rs` use their own slot and a fake lease). `begin` runs on the calling thread,
/// `acquire` on the job thread.
pub(super) fn start_with<L, T, B, A, W>(
    kind: EnvJobKind,
    begin: B,
    acquire: A,
    thread_name: &str,
    repaint: egui::Context,
    work: W,
) -> Result<EnvJobHandle<T>, EnvJobStartError>
where
    L: Send + 'static,
    T: Send + 'static,
    B: FnOnce() -> Result<PythonEnvJob, EnvJobBusy>,
    A: FnOnce() -> Result<L, MaintenanceRefusal> + Send + 'static,
    W: FnOnce(&PythonEnvJob) -> T + Send + 'static,
{
    let job = begin().map_err(EnvJobStartError::Busy)?;
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new().name(thread_name.to_string()).spawn(move || {
        // Declared before `tx` is rebound so it drops AFTER the sender (locals drop in reverse
        // order, on unwind too): the woken frame sees the result or the disconnect.
        let _wake = RepaintOnDrop(repaint);
        let tx = tx;
        let result = match enter(job, acquire) {
            Ok(maintenance) => {
                let value = work(&maintenance.job);
                // Lease first, then the slot (field order), BEFORE the result is visible: the
                // GUI never sees a finished job while the backend is still held.
                drop(maintenance);
                Ok(value)
            }
            Err(refusal) => {
                runtime_log::log_warn(format!("[EnvJob] {kind:?} not run: maintenance refused ({refusal:?})"));
                Err(EnvJobError::Maintenance(refusal))
            }
        };
        if tx.send(result).is_err() {
            runtime_log::log_info(format!("[EnvJob] {kind:?} result not delivered: the page no longer waits for it"));
        }
    });
    match spawned {
        // Detached: the job reports through `rx` and the wake guard.
        Ok(_detached) => Ok(EnvJobHandle { kind, rx }),
        Err(err) => {
            // `spawn` dropped the closure, and with it the slot proof: the slot is free again.
            runtime_log::log_error(format!("[EnvJob] {kind:?}: could not start thread '{thread_name}': {err}"));
            Err(EnvJobStartError::Spawn(err.to_string()))
        }
    }
}

/// An environment job inside maintenance. Field order IS drop order: the lease (the backend is
/// restored) is released before the slot (another job may be admitted), also during a panic.
struct EnvMaintenance<L> {
    /// Held for its drop effect only: releasing it lets the supervisor restore the backend.
    _lease: L,
    job: PythonEnvJob,
}

/// Takes the lease for an already held slot (blocking, job thread). On a refusal the slot proof
/// is dropped with the error, freeing the slot.
fn enter<L>(job: PythonEnvJob, acquire: impl FnOnce() -> Result<L, MaintenanceRefusal>) -> Result<EnvMaintenance<L>, MaintenanceRefusal> {
    let lease = acquire()?;
    Ok(EnvMaintenance { _lease: lease, job })
}

/// Requests one repaint of the wrapped context when dropped (normal return and unwind alike).
struct RepaintOnDrop(egui::Context);

impl Drop for RepaintOnDrop {
    fn drop(&mut self) {
        self.0.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::{EnvJobError, EnvJobHandle, EnvJobPoll, EnvJobStartError, busy_message, holder_for, start_with};
    use ms_installer::python_deps::{EnvJobBusy, EnvJobKind, EnvJobSlot};
    use ms_settings_ui::ai_backend_maintenance::{MaintenanceHolder, MaintenanceRefusal};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(20);

    fn leaked_slot() -> &'static EnvJobSlot {
        Box::leak(Box::new(EnvJobSlot::new()))
    }

    /// The ordered events a test job records.
    type Events = Arc<Mutex<Vec<String>>>;

    fn push(events: &Events, event: impl Into<String>) {
        events.lock().unwrap_or_else(PoisonError::into_inner).push(event.into());
    }

    fn take(events: &Events) -> Vec<String> {
        events.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// A stand-in lease that records its release and whether the slot was still held then.
    struct FakeLease {
        slot: &'static EnvJobSlot,
        events: Events,
    }

    impl Drop for FakeLease {
        fn drop(&mut self) {
            push(&self.events, format!("lease released, slot held: {}", self.slot.running().is_some()));
        }
    }

    /// Blocks until the job answered or its thread ended, then returns the poll.
    fn finish<T>(handle: &EnvJobHandle<T>) -> EnvJobPoll<T> {
        match handle.rx.recv_timeout(WAIT) {
            Ok(result) => EnvJobPoll::Finished(result),
            // Disconnected: the thread ended without sending; `poll` maps it.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => handle.poll(),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("the test job did not finish in time"),
        }
    }

    #[test]
    fn the_slot_is_taken_before_the_lease_and_released_after_it() {
        let slot = leaked_slot();
        let events = Events::default();
        let acquire_events = Arc::clone(&events);
        let work_events = Arc::clone(&events);
        let handle = start_with(
            EnvJobKind::DependencyRepair,
            || slot.try_begin(EnvJobKind::DependencyRepair),
            move || {
                push(&acquire_events, format!("lease acquired, slot held: {}", slot.running().is_some()));
                Ok(FakeLease { slot, events: acquire_events })
            },
            "test-env-job-order",
            egui::Context::default(),
            move |_job| {
                push(&work_events, "work");
                7_u32
            },
        )
        .expect("a free slot starts the job");
        assert!(matches!(finish(&handle), EnvJobPoll::Finished(Ok(7))));
        assert_eq!(take(&events), ["lease acquired, slot held: true", "work", "lease released, slot held: true"]);
        assert_eq!(slot.running(), None, "the slot is free once the result is visible");
    }

    #[test]
    fn a_held_slot_refuses_without_taking_the_lease_or_starting_a_thread() {
        let slot = leaked_slot();
        let running = slot.try_begin(EnvJobKind::TorchUpgrade).expect("free slot");
        let result = start_with(
            EnvJobKind::DependencyRepair,
            || slot.try_begin(EnvJobKind::DependencyRepair),
            || -> Result<(), MaintenanceRefusal> { panic!("the lease must not be requested for a busy slot") },
            "test-env-job-busy",
            egui::Context::default(),
            |_job| -> u32 { panic!("the work must not run for a busy slot") },
        );
        match result {
            Err(EnvJobStartError::Busy(busy)) => assert_eq!(busy, EnvJobBusy { running: EnvJobKind::TorchUpgrade }),
            other => panic!("expected Busy, got {other:?}"),
        }
        assert_eq!(slot.running(), Some(EnvJobKind::TorchUpgrade), "the running job keeps its slot");
        drop(running);
    }

    #[test]
    fn a_refused_lease_frees_the_slot_and_skips_the_work() {
        let slot = leaked_slot();
        let handle = start_with(
            EnvJobKind::TorchUpgrade,
            || slot.try_begin(EnvJobKind::TorchUpgrade),
            || -> Result<(), MaintenanceRefusal> { Err(MaintenanceRefusal::ExternalBackendRunning) },
            "test-env-job-refused",
            egui::Context::default(),
            |_job| -> u32 { panic!("the work must not run without the lease") },
        )
        .expect("a free slot starts the job thread");
        match finish(&handle) {
            EnvJobPoll::Finished(Err(err)) => assert_eq!(err, EnvJobError::Maintenance(MaintenanceRefusal::ExternalBackendRunning)),
            other => panic!("expected the refusal, got {other:?}"),
        }
        assert_eq!(slot.running(), None);
    }

    #[test]
    fn a_panicking_job_is_reported_lost_and_releases_lease_and_slot() {
        let slot = leaked_slot();
        let events = Events::default();
        let acquire_events = Arc::clone(&events);
        let handle = start_with(
            EnvJobKind::DependencyRepair,
            || slot.try_begin(EnvJobKind::DependencyRepair),
            move || Ok(FakeLease { slot, events: acquire_events }),
            "test-env-job-panic",
            egui::Context::default(),
            |_job| -> u32 { panic!("the job failed") },
        )
        .expect("a free slot starts the job");
        match finish(&handle) {
            EnvJobPoll::Finished(Err(err)) => assert_eq!(err, EnvJobError::WorkerLost),
            other => panic!("expected WorkerLost, got {other:?}"),
        }
        assert_eq!(take(&events), ["lease released, slot held: true"], "unwinding releases the lease before the slot");
        assert_eq!(slot.running(), None);
    }

    #[test]
    fn every_job_kind_maps_to_its_own_lease_holder_and_busy_text() {
        assert_eq!(holder_for(EnvJobKind::DependencyRepair), MaintenanceHolder::PythonDependencies);
        assert_eq!(holder_for(EnvJobKind::TorchUpgrade), MaintenanceHolder::TorchUpgrade);
        assert_eq!(holder_for(EnvJobKind::PythonConsole), MaintenanceHolder::PythonConsole);
        let busy = EnvJobBusy { running: EnvJobKind::TorchUpgrade };
        assert_eq!(busy_message(busy), MaintenanceRefusal::AlreadyHeld(MaintenanceHolder::TorchUpgrade).user_message());
    }
}
