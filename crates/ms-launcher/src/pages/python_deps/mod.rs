/*
File: crates/ms-launcher/src/pages/python_deps/mod.rs

Purpose:
The launcher settings page's "Python dependencies" tab: the per-package status of the program's
Python environment against the app's dependency lists, with per-row and "all" install /
repair actions. Native only (`cfg(not(target_arch = "wasm32"))` in `pages/mod.rs`).

Main responsibilities:
- `PythonDepsState`: the scan worker (`launcher-python-deps-scan`, on first show, on Refresh,
  after the install type changed, and whenever the environment-job end generation
  (`env_job_generation`) differs from the one of the last scan: after this tab's repair or any
  other environment job, drawn or not) and
  the repair job (`launcher-python-deps-repair`, an environment job through `env_maintenance`:
  slot, then the backend maintenance lease);
- polling both without blocking; a worker that ends without an answer becomes an error, never
  a tab stuck in "scanning" / "repairing";
- the outcome of a finished repair (`job_notice`, `env_may_have_changed`), reported to the
  settings page as `PythonDepsOutcome::EnvironmentChanged`.

Notes:
Every decision (what is required, satisfied, offered, how it is installed) is
`ms_installer::python_deps`'s; presentation is `row_view.rs`, drawing `view.rs`. A scan never
starts while any environment job runs (a `pip freeze` in the middle of an install describes
nothing); the end generation then triggers the scan after it, so the table is never left
describing the environment from before a Torch upgrade, even one run while this tab was hidden.
*/

mod row_view;
mod view;

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use egui::Ui;
use ms_config::{self as config, AiInstallType};
use ms_installer::install::InstallEvent;
use ms_installer::python_deps::{
    DependencyRepairError, DependencyReport, DependencyScanError, EnvJobKind, RepairOutcome, RepairSelection, run_dependency_repair_worker,
    env_job_generation, running_env_job, scan_python_dependencies,
};
use ms_log::runtime_log;
use ms_platform::PlatformFeature;
use ms_settings_ui::ai_backend_supervisor::AiBackendHandle;
use ms_thread as thread;

use self::row_view::{Tone, scan_error_text};
use self::view::{ViewAction, ViewInput};
use crate::pages::env_maintenance::{self, EnvJobError, EnvJobHandle, EnvJobPoll};
use crate::pages::install_console::InstallProgressView;
use crate::theme;

/// Repaint period while this tab's repair runs: the installer sends progress without waking
/// the GUI, so the console is refreshed on this tick.
const PROGRESS_REPAINT: Duration = Duration::from_millis(100);
/// Re-check period while another environment job holds the environment (only while drawn).
const FOREIGN_JOB_REPAINT: Duration = Duration::from_secs(1);

/// The scan worker's answer.
type ScanResult = Result<DependencyReport, DependencyScanError>;
/// The repair worker's answer.
type RepairResult = Result<RepairOutcome, DependencyRepairError>;

/// What the settings page must react to after a frame of this tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PythonDepsOutcome {
    /// A repair ended that may have changed the Python environment (see `env_may_have_changed`):
    /// probes of installed packages elsewhere on the page are stale.
    EnvironmentChanged,
}

/// The localized outcome of the last repair (or of a refused start), with its colour role.
#[derive(Debug, Clone, PartialEq, Eq)]
struct JobNotice {
    text: String,
    tone: Tone,
}

/// State of the Python dependencies tab, owned by the settings page. The first scan starts
/// when the tab is first shown.
pub(crate) struct PythonDepsState {
    /// The install type the report is (or will be) classified for.
    install_type: AiInstallType,
    /// The last scan's answer; kept (drawn disabled) while a newer scan runs.
    report: Option<ScanResult>,
    /// Why the last scan produced no answer (worker not started or lost); clears `report`.
    scan_error: Option<String>,
    scan_rx: Option<Receiver<ScanResult>>,
    /// A scan should start as soon as no worker and no environment job runs (first show,
    /// Refresh, a changed install type).
    scan_requested: bool,
    /// `env_job_generation()` read when the last scan started; `None` before the first one. A
    /// different current value means an environment job (this tab's repair, a Torch upgrade,
    /// drawn or not) ended since, so the report may be stale and a scan is due.
    scanned_generation: Option<u64>,
    /// This tab's repair as an environment job.
    job: Option<EnvJobHandle<RepairResult>>,
    /// The repair's progress events (closed when its worker ends).
    progress_rx: Option<Receiver<InstallEvent>>,
    /// The console of the running or last repair; dropped by Refresh.
    console: Option<InstallProgressView>,
    last_outcome: Option<JobNotice>,
}

impl PythonDepsState {
    /// A tab for `install_type` that scans on its first `show`.
    pub(crate) fn new(install_type: AiInstallType) -> Self {
        Self {
            install_type,
            report: None,
            scan_error: None,
            scan_rx: None,
            scan_requested: true,
            scanned_generation: None,
            job: None,
            progress_rx: None,
            console: None,
            last_outcome: None,
        }
    }

    /// Draws the tab and drives its workers (non-blocking). `install_type` is the page's
    /// current `General.ai_install_type`; a change drops the report and rescans. Returns
    /// `EnvironmentChanged` on the frame a repair that may have changed the environment ended.
    pub(crate) fn show(&mut self, ui: &mut Ui, backend: &AiBackendHandle, install_type: AiInstallType) -> Option<PythonDepsOutcome> {
        if let Err(unavailable) = PlatformFeature::PythonBackend.require() {
            ui.add(egui::Label::new(theme::status(&unavailable.user_message(), theme::TEXT_MUTED)).wrap());
            return None;
        }
        self.apply_install_type(install_type);
        let outcome = self.poll_job();
        self.poll_scan();

        // `running_env_job` also names this tab's own repair until its handle is polled
        // finished; only another holder is foreign. While one runs the tab re-checks once a
        // second, so it notices the end (and the generation it moved) without input.
        let foreign_job = if self.job.is_none() { running_env_job() } else { None };
        if foreign_job.is_some() {
            ui.ctx().request_repaint_after(FOREIGN_JOB_REPAINT);
        }
        let generation = env_job_generation();
        let stale = self.scanned_generation != Some(generation);
        if (self.scan_requested || stale) && self.scan_rx.is_none() && self.job.is_none() && foreign_job.is_none() {
            self.start_scan(ui.ctx(), generation);
        }
        if self.job.is_some() {
            ui.ctx().request_repaint_after(PROGRESS_REPAINT);
        }

        let input = ViewInput {
            report: self.report.as_ref(),
            scan_error: self.scan_error.as_deref(),
            scanning: self.scan_rx.is_some(),
            repairing: self.job.is_some(),
            foreign_job,
            last_outcome: self.last_outcome.as_ref(),
            console: self.console.as_ref(),
        };
        match view::draw(ui, &input) {
            None => {}
            Some(ViewAction::Refresh) => {
                self.scan_requested = true;
                self.last_outcome = None;
                self.console = None;
                ui.ctx().request_repaint();
            }
            Some(ViewAction::Repair(selection)) => self.start_repair(ui.ctx(), backend, selection),
        }
        outcome
    }

    /// Adopts a changed install type: the report was classified for the old one, so it is
    /// dropped (a running scan's answer too) and a scan is requested.
    fn apply_install_type(&mut self, install_type: AiInstallType) {
        if install_type == self.install_type {
            return;
        }
        runtime_log::log_info(format!(
            "[launcher-python-deps] install type changed {} -> {}: rescanning",
            self.install_type.as_str(),
            install_type.as_str()
        ));
        self.install_type = install_type;
        self.report = None;
        self.scan_error = None;
        self.scan_rx = None;
        self.scan_requested = true;
    }

    /// Starts the scan worker (`scan_python_dependencies`, blocking: interpreter lookup and
    /// `pip freeze`). `generation` is the end generation read with no environment job running;
    /// a job ending during the scan moves it, so the next frame scans again. The worker wakes
    /// the GUI once on every exit, panic included.
    fn start_scan(&mut self, ctx: &egui::Context, generation: u64) {
        self.scan_requested = false;
        self.scanned_generation = Some(generation);
        let root = config::program_dir();
        let install_type = self.install_type;
        let (tx, rx) = mpsc::channel();
        let repaint = ctx.clone();
        let spawned = thread::Builder::new().name("launcher-python-deps-scan".to_string()).spawn(move || {
            // Declared before `tx` is rebound so it drops AFTER the sender (locals drop in
            // reverse order, on unwind too): the woken frame sees the answer or the disconnect.
            let _wake = RepaintOnDrop(repaint);
            let tx = tx;
            if tx.send(scan_python_dependencies(&root, install_type)).is_err() {
                runtime_log::log_info("[launcher-python-deps] scan result dropped: the tab no longer waits for it");
            }
        });
        match spawned {
            Ok(_detached) => self.scan_rx = Some(rx),
            Err(err) => {
                runtime_log::log_error(format!("[launcher-python-deps] could not start the scan worker: {err}"));
                self.report = None;
                self.scan_error = Some(tf!("launcher.settings.python_deps.job_start_error", err = err));
            }
        }
    }

    /// Applies a finished scan. A lost worker drops the old report, so no action runs on it.
    fn poll_scan(&mut self) {
        let Some(rx) = &self.scan_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(result) => {
                self.report = Some(result);
                self.scan_error = None;
            }
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                runtime_log::log_error("[launcher-python-deps] the scan worker ended without a result (panic); see the lines above");
                self.report = None;
                self.scan_error = Some(t!("launcher.settings.python_deps.scan_lost_error").to_string());
            }
        }
        self.scan_rx = None;
    }

    /// Starts a repair of `selection` as an environment job. A busy slot or a refused thread
    /// becomes the outcome notice; nothing runs then.
    fn start_repair(&mut self, ctx: &egui::Context, backend: &AiBackendHandle, selection: RepairSelection) {
        // The rows came from the report; repair for the install type it was classified for.
        let Some(Ok(report)) = &self.report else {
            return;
        };
        let install_type = report.install_type;
        runtime_log::log_info(format!("[launcher-python-deps] repair {selection:?} requested ({} install)", install_type.as_str()));
        let root = config::program_dir();
        let (tx, rx) = mpsc::channel();
        let started = env_maintenance::start_env_job(
            EnvJobKind::DependencyRepair,
            backend,
            "launcher-python-deps-repair",
            ctx.clone(),
            move |job| run_dependency_repair_worker(root, install_type, selection, job, &tx),
        );
        match started {
            Ok(job) => {
                self.job = Some(job);
                self.progress_rx = Some(rx);
                self.console = Some(InstallProgressView::new(
                    t!("launcher.settings.python_deps.repair_stage_label"),
                    t!("launcher.settings.python_deps.repairing_status"),
                ));
                self.last_outcome = None;
            }
            // Logged where it arose (the slot's busy answer, the spawn error).
            Err(err) => self.last_outcome = Some(JobNotice { text: err.user_message(), tone: Tone::Bad }),
        }
        ctx.request_repaint();
    }

    /// Applies the repair's progress and its end. Returns `EnvironmentChanged` when the ended
    /// job may have changed the environment. The rescan comes from the end generation, which
    /// the job's end already moved.
    fn poll_job(&mut self) -> Option<PythonDepsOutcome> {
        let job = self.job.as_ref()?;
        // The job's answer is read BEFORE the events are drained: the worker sent every event
        // before it answered, so the drain below sees all of them.
        let finished = match job.poll() {
            EnvJobPoll::Finished(result) => Some(result),
            EnvJobPoll::Running => None,
        };
        self.drain_progress();
        let result = finished?;
        self.job = None;
        self.progress_rx = None;
        runtime_log::log_info(format!("[launcher-python-deps] repair ended: {result:?}"));
        if matches!(result, Ok(Ok(RepairOutcome::Installed { .. })))
            && let Some(console) = &mut self.console
        {
            console.complete();
        }
        let changed = env_may_have_changed(&result);
        self.last_outcome = Some(job_notice(&result));
        changed.then_some(PythonDepsOutcome::EnvironmentChanged)
    }

    /// Drains the repair's progress events into the console.
    fn drain_progress(&mut self) {
        let (Some(rx), Some(console)) = (&self.progress_rx, &mut self.console) else {
            return;
        };
        let mut closed = false;
        loop {
            match rx.try_recv() {
                Ok(event) => match console.apply(event) {
                    None => {}
                    // The repair answers through its job handle, never on this channel.
                    Some(other @ (InstallEvent::TorchPreflightReady(_) | InstallEvent::Finished(_))) => {
                        runtime_log::log_warn(format!("[launcher-python-deps] unexpected installer event ignored: {other:?}"));
                    }
                    // `apply` keeps every progress event.
                    Some(InstallEvent::Step(_) | InstallEvent::ConsoleLine(_) | InstallEvent::Progress { .. }) => {}
                },
                Err(TryRecvError::Empty) => break,
                // The worker ended; its answer (or loss) comes through the job handle.
                Err(TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }
        if closed {
            self.progress_rx = None;
        }
    }
}

/// Whether an ended repair may have changed the environment: something was installed, an
/// install step failed part-way, or the worker died mid-run. A refused lease, a failed fresh
/// scan or constraints file and "nothing to repair" ran no install command.
fn env_may_have_changed(result: &Result<RepairResult, EnvJobError>) -> bool {
    match result {
        Ok(Ok(RepairOutcome::Installed { .. }) | Err(DependencyRepairError::Install(_))) | Err(EnvJobError::WorkerLost) => true,
        Ok(Ok(RepairOutcome::NothingToRepair) | Err(DependencyRepairError::Scan(_) | DependencyRepairError::Constraints(_)))
        | Err(EnvJobError::Maintenance(_)) => false,
    }
}

/// The localized notice for an ended repair.
fn job_notice(result: &Result<RepairResult, EnvJobError>) -> JobNotice {
    match result {
        Ok(Ok(RepairOutcome::Installed { specs })) => {
            JobNotice { text: tp!("launcher.settings.python_deps.repair_done_status", specs.len()), tone: Tone::Good }
        }
        Ok(Ok(RepairOutcome::NothingToRepair)) => {
            JobNotice { text: t!("launcher.settings.python_deps.nothing_to_repair_status").to_string(), tone: Tone::Good }
        }
        Ok(Err(error)) => {
            let detail = match error {
                DependencyRepairError::Scan(scan) => scan_error_text(scan),
                DependencyRepairError::Constraints(message) | DependencyRepairError::Install(message) => message.clone(),
            };
            JobNotice { text: tf!("launcher.settings.python_deps.repair_failed_error", err = detail), tone: Tone::Bad }
        }
        Err(error) => JobNotice { text: error.user_message(), tone: Tone::Bad },
    }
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
    use super::{JobNotice, env_may_have_changed, job_notice};
    use crate::pages::env_maintenance::EnvJobError;
    use crate::pages::python_deps::row_view::Tone;
    use ms_installer::python_deps::{DependencyRepairError, DependencyScanError, RepairOutcome};
    use ms_settings_ui::ai_backend_maintenance::MaintenanceRefusal;

    #[test]
    fn only_runs_that_reached_an_install_command_change_the_environment() {
        assert!(env_may_have_changed(&Ok(Ok(RepairOutcome::Installed { specs: vec!["Pillow"] }))));
        assert!(env_may_have_changed(&Ok(Err(DependencyRepairError::Install("pip failed".to_string())))));
        assert!(env_may_have_changed(&Err(EnvJobError::WorkerLost)));
        assert!(!env_may_have_changed(&Ok(Ok(RepairOutcome::NothingToRepair))));
        assert!(!env_may_have_changed(&Ok(Err(DependencyRepairError::Scan(DependencyScanError::InstallTypeUnknown)))));
        assert!(!env_may_have_changed(&Ok(Err(DependencyRepairError::Constraints("disk full".to_string())))));
        assert!(!env_may_have_changed(&Err(EnvJobError::Maintenance(MaintenanceRefusal::Timeout))));
    }

    #[test]
    fn notices_are_good_for_success_and_bad_for_every_failure() {
        let tone = |notice: JobNotice| notice.tone;
        assert_eq!(tone(job_notice(&Ok(Ok(RepairOutcome::Installed { specs: vec!["Pillow"] })))), Tone::Good);
        assert_eq!(tone(job_notice(&Ok(Ok(RepairOutcome::NothingToRepair)))), Tone::Good);
        assert_eq!(tone(job_notice(&Ok(Err(DependencyRepairError::Install("pip exited with 1".to_string()))))), Tone::Bad);
        assert_eq!(tone(job_notice(&Ok(Err(DependencyRepairError::Scan(DependencyScanError::FreezeFailed("x".to_string())))))), Tone::Bad);
        assert_eq!(tone(job_notice(&Err(EnvJobError::WorkerLost))), Tone::Bad);
        assert_eq!(tone(job_notice(&Err(EnvJobError::Maintenance(MaintenanceRefusal::Timeout)))), Tone::Bad);
    }
}
