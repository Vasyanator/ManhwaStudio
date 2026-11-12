/*
File: crates/ms-installer/src/python_deps/env_job.rs

Purpose:
The process-wide slot that admits at most ONE job modifying the program's Python environment
at a time (the dependencies tab's repair, the Torch upgrade, a running Python console session).

Main responsibilities:
- `EnvJobSlot`: a non-blocking, GUI-safe try-acquire of the slot, and a read of who holds it;
- `PythonEnvJob`: the RAII proof of holding it, freed on drop (also during a panic unwind);
- the end generation: a counter bumped by every job end (success, failure, panic), so a view
  of the environment can tell that it may be stale without having watched the job run;
- the one production slot (`try_begin_env_job`, `running_env_job`, `env_job_generation`).

Notes:
The slot only orders environment jobs among themselves. Stopping the AI backend for the
duration (the maintenance lease) is the caller's duty, taken AFTER the slot
(`ms-launcher/src/pages/env_maintenance.rs`). Lock scopes are a single field read or write.
*/

use std::sync::{Mutex, MutexGuard, PoisonError};

/// A kind of job that modifies the program's Python environment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvJobKind {
    /// The dependencies tab's repair (`repair::run_dependency_repair_worker`).
    DependencyRepair,
    /// The launcher's Torch upgrade (`torch::run_torch_upgrade_worker`).
    TorchUpgrade,
    /// The launcher's Python environment console, for the whole time its shell runs: any command
    /// typed there may change the environment.
    PythonConsole,
}

/// The slot is held by another job; `running` names it so the caller can tell the user.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EnvJobBusy {
    /// The job holding the slot when the attempt was made.
    pub running: EnvJobKind,
}

/// A slot admitting at most one environment job. An instance type so that tests use their
/// own; production uses the one static behind [`try_begin_env_job`].
#[derive(Debug)]
pub struct EnvJobSlot {
    state: Mutex<SlotState>,
}

/// The slot's state, changed only under its lock.
#[derive(Debug)]
struct SlotState {
    /// The kind of the job holding the slot; `None` when free.
    held: Option<EnvJobKind>,
    /// How many jobs have ended (dropped their `PythonEnvJob`) since the slot was created.
    ended: u64,
}

impl EnvJobSlot {
    /// A free slot; `const` so the production slot is a plain `static`.
    #[must_use]
    pub const fn new() -> Self {
        Self { state: Mutex::new(SlotState { held: None, ended: 0 }) }
    }

    /// Takes the slot for `kind` without blocking (safe on the GUI thread).
    ///
    /// # Errors
    /// [`EnvJobBusy`] naming the holder when the slot is already held; nothing changes then.
    pub fn try_begin(&'static self, kind: EnvJobKind) -> Result<PythonEnvJob, EnvJobBusy> {
        let mut state = self.lock();
        if let Some(running) = state.held {
            ms_log::runtime_log::log_warn(format!("[EnvJob] {kind:?} refused: {running:?} is running"));
            return Err(EnvJobBusy { running });
        }
        state.held = Some(kind);
        drop(state);
        ms_log::runtime_log::log_info(format!("[EnvJob] begin {kind:?}"));
        Ok(PythonEnvJob { slot: self, kind })
    }

    /// The kind of the job holding the slot, if any (safe on the GUI thread).
    #[must_use]
    pub fn running(&self) -> Option<EnvJobKind> {
        self.lock().held
    }

    /// The end generation: how many jobs of this slot have ended, whatever their outcome
    /// (safe on the GUI thread). A reader that recorded it before looking at the environment
    /// knows its view may be stale once the value differs. Moves when a job's
    /// [`PythonEnvJob`] is dropped, in the same critical section that frees the slot.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.lock().ended
    }

    /// Locks the slot. A poisoned mutex is recovered: every writer changes the state with
    /// single-field assignments and no code between them can panic, so it is never half-written.
    fn lock(&self) -> MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for EnvJobSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII proof that the holder owns an [`EnvJobSlot`]. `Send` (it moves to the job's worker
/// thread), not `Clone`; dropping it — also during a panic unwind — frees the slot.
/// Workers that modify the environment take `&PythonEnvJob` as a type-level proof.
#[derive(Debug)]
#[must_use = "dropping the job frees the slot at once"]
pub struct PythonEnvJob {
    slot: &'static EnvJobSlot,
    kind: EnvJobKind,
}

impl Drop for PythonEnvJob {
    fn drop(&mut self) {
        // Only one `PythonEnvJob` per slot exists at a time (`try_begin` refuses while held and
        // the type is not `Clone`), so the slot holds `self.kind` and is freed unconditionally.
        // The generation moves in the same critical section, so a reader never sees a free slot
        // with the old generation.
        let mut state = self.slot.lock();
        state.held = None;
        state.ended = state.ended.wrapping_add(1);
        drop(state);
        ms_log::runtime_log::log_info(format!("[EnvJob] end {:?}", self.kind));
    }
}

/// The process's one environment-job slot. A deliberate global: a coordination primitive (like
/// the AI backend's global handle) shared by the launcher's settings tabs, which have no common
/// owner; it holds only an `Option<EnvJobKind>`.
static ENV_JOB_SLOT: EnvJobSlot = EnvJobSlot::new();

/// Takes the process-wide environment-job slot for `kind`; non-blocking, GUI-safe.
///
/// # Errors
/// [`EnvJobBusy`] naming the running job when another environment job holds the slot.
pub fn try_begin_env_job(kind: EnvJobKind) -> Result<PythonEnvJob, EnvJobBusy> {
    ENV_JOB_SLOT.try_begin(kind)
}

/// The environment job currently holding the process-wide slot, if any; GUI-safe.
#[must_use]
pub fn running_env_job() -> Option<EnvJobKind> {
    ENV_JOB_SLOT.running()
}

/// The end generation of the process-wide slot ([`EnvJobSlot::generation`]); GUI-safe.
#[must_use]
pub fn env_job_generation() -> u64 {
    ENV_JOB_SLOT.generation()
}

#[cfg(test)]
mod tests {
    use super::{EnvJobBusy, EnvJobKind, EnvJobSlot, PythonEnvJob};

    fn leaked_slot() -> &'static EnvJobSlot {
        Box::leak(Box::new(EnvJobSlot::new()))
    }

    #[test]
    fn a_second_job_is_refused_naming_the_running_one() {
        let slot = leaked_slot();
        let job = slot.try_begin(EnvJobKind::TorchUpgrade).expect("a free slot admits the first job");
        assert_eq!(slot.running(), Some(EnvJobKind::TorchUpgrade));
        assert_eq!(slot.try_begin(EnvJobKind::DependencyRepair).err(), Some(EnvJobBusy { running: EnvJobKind::TorchUpgrade }));
        assert_eq!(slot.try_begin(EnvJobKind::TorchUpgrade).err(), Some(EnvJobBusy { running: EnvJobKind::TorchUpgrade }));
        drop(job);
    }

    #[test]
    fn dropping_the_job_frees_the_slot() {
        let slot = leaked_slot();
        let job = slot.try_begin(EnvJobKind::DependencyRepair).expect("free slot");
        drop(job);
        assert_eq!(slot.running(), None);
        let again = slot.try_begin(EnvJobKind::TorchUpgrade).expect("the slot is free again");
        assert_eq!(slot.running(), Some(EnvJobKind::TorchUpgrade));
        drop(again);
    }

    #[test]
    fn a_panic_in_the_holding_thread_frees_the_slot() {
        let slot = leaked_slot();
        let job = slot.try_begin(EnvJobKind::DependencyRepair).expect("free slot");
        let worker = std::thread::spawn(move || {
            let _held = job;
            panic!("job failed while holding the slot");
        });
        assert!(worker.join().is_err(), "the worker panicked");
        assert_eq!(slot.running(), None);
        let again = slot.try_begin(EnvJobKind::TorchUpgrade).expect("unwinding freed the slot");
        drop(again);
    }

    #[test]
    fn the_generation_moves_on_every_job_end_including_a_panic() {
        let slot = leaked_slot();
        assert_eq!(slot.generation(), 0);
        let job = slot.try_begin(EnvJobKind::TorchUpgrade).expect("free slot");
        assert_eq!(slot.generation(), 0, "starting a job does not move the generation");
        drop(job);
        assert_eq!(slot.generation(), 1);
        drop(slot.try_begin(EnvJobKind::DependencyRepair).expect("the slot is free again"));
        assert_eq!(slot.generation(), 2);
        let holder = slot.try_begin(EnvJobKind::DependencyRepair).expect("free slot");
        assert!(slot.try_begin(EnvJobKind::TorchUpgrade).is_err());
        assert_eq!(slot.generation(), 2, "a refused attempt is no job end");
        let worker = std::thread::spawn(move || {
            let _held = holder;
            panic!("job failed while holding the slot");
        });
        assert!(worker.join().is_err(), "the worker panicked");
        assert_eq!(slot.generation(), 3);
    }

    #[test]
    fn the_job_proof_can_move_to_a_worker_thread() {
        fn assert_send<T: Send>() {}
        assert_send::<PythonEnvJob>();
    }
}
