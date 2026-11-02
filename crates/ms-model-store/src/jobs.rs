/*
File: crates/ms-model-store/src/jobs.rs

Purpose:
The process-global model job service: at most one download, verify, adoption or delete of an
app-managed model runs at a time, on a thread that belongs to the service. A job outlives whoever
started it: controllers, tabs, the launcher and the studio come and go while it runs, and every
later viewer finds it here.

Key items:
- `JobService`: the slot, the finished list and the last notice per key; `global()` is the
  process's instance, tests build their own (`leaked`), so no test shares state with another.
- `start` / `cancel` / `snapshot` / `finished_since`: the public surface of a screen.
- `JobKind` + `JobTarget`: what runs and on what.
- `JobInfo` / `RunningJob` / `JobSnapshot` / `FinishedJob`: what a viewer reads.
- `JobProgress`: one progress shape over pinned, main-repository, Reline and waifu2x transfers.
- `wait_for`: a worker's blocking wait on a job (a Reline run downloads its model first).
- `StartError`: why a job did not start, with the text naming what runs.
- `revision_moved()`: the one "did the model store change since I last looked" check.

Notes:
- There is no queue (one job at a time finishes the first transfer sooner): a second `start` is
  refused with `StartError::Busy`.
- `start` and every read are cheap: the mutex is held for field copies only, no I/O and no thread
  start under it. Roots are resolved by the job body on its own thread, because
  `ms_config::data_dir()` is uncached and may stat.
- Progress goes through its own slot, not the service mutex: a transfer reports per socket read.
- The thread owns a `FinishGuard`, so a panicking body still frees the slot and leaves a failed
  finish; nothing can wedge the service. Jobs are detached: a process exit ends one mid-transfer,
  and the on-disk staging is the durable record a resume starts from.
- A viewer drains finishes by `seq`. The list is capped: a viewer that slept through more than
  `FINISHED_CAP` jobs loses their notices, never the truth, because `store_revision` makes it
  probe again.
- A delete is not cancellable: it completes or fails typed. Removing leftovers is one.
- Automatic adoption is a job like any other. A user's start while one runs is refused with text
  naming it, and adoption stays cancellable; each spec is adopted at most once per process, so it
  cannot starve a user's download for good.
*/

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use crate::controller::{
    AccessCheck, AdoptJob, DownloadNotice, Jobs, notice_from_adopt_result, notice_from_download_result, notice_from_verify_result,
    real_access_check, real_adopt_job, real_jobs, run_bundle_adopt, run_bundle_download, run_bundle_verify, token_fingerprint,
};
use crate::display::{bundle_display_name, main_repo_display_name, reline_error_message, waifu2x_install_error_message};
use ms_config as config;
use ms_sysprobe::ai_models::external::{
    BundleDelete, DeleteError, DeleteReport, ExternalDownloadPhase, ExternalDownloadProgress, ExternalModelSpec, delete_external_models,
};
use ms_sysprobe::ai_models::external_catalog::all_specs;
use ms_sysprobe::ai_models::hf_access::HfAccess;
use ms_sysprobe::ai_models::disk_usage::{self, LeftoverRemoval};
use ms_sysprobe::ai_models::registry::MainRepoEntry;
use ms_sysprobe::ai_models::reline::{self, RelineCatalogEntry, RelineError};
use ms_sysprobe::ai_models::waifu2x::{self, Waifu2xInstallError, Waifu2xInstallProgress};
use ms_sysprobe::ai_models::{EnsureCtx, ModelDownloadEvent, ModelDownloadPhase, ModelEnsureError, delete_main_repo_entry, ensure_main_repo_entry, store_revision};
use ms_thread as thread;

/// How many finished jobs the service keeps for viewers that have not drained them.
const FINISHED_CAP: usize = 32;
/// How often [`JobService::wait_for`] looks at the job: about as often as a viewer repaints.
const WAIT_POLL: Duration = Duration::from_millis(150);

/// What a job does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    /// Downloading (or resuming) the target.
    Download,
    /// Hashing the target's files against their pins.
    Verify,
    /// Adopting files found on disk without their markers: automatic in a tool's panel, on request
    /// in the Models pane. Pinned targets only.
    Adopt,
    /// Removing the target's files. Not cancellable.
    Delete,
}

/// What a job works on.
#[derive(Debug, Clone)]
pub enum JobTarget {
    /// A bundle of pinned specs, in order.
    Pinned(Vec<&'static ExternalModelSpec>),
    /// One entry of the unpinned main repository.
    MainRepo(&'static MainRepoEntry),
    /// Leftovers of the former Python downloader, as a disk scan of [`disk_scan_roots`] listed
    /// them. Delete only.
    Leftovers(Vec<PathBuf>),
    /// One Reline model. Nothing pins it, so no verify or adoption; a delete finds the file by its
    /// file name, so an entry built from an installed file is enough.
    Reline(RelineCatalogEntry),
    /// The waifu2x package of this platform. It proves itself when it installs, so no verify or
    /// adoption.
    Waifu2x,
}

/// The fixed viewer key of a [`JobTarget::Leftovers`] job.
const LEFTOVERS_KEY: &str = "legacy_leftovers";
/// The fixed viewer key of a [`JobTarget::Waifu2x`] job; also its registry leaf id.
const WAIFU2X_KEY: &str = "waifu2x";
/// The file name a waifu2x job reports: the package has one name in every language.
const WAIFU2X_PROGRESS_FILE: &str = "waifu2x";

impl JobTarget {
    /// The stable key of this target: the bundle key, or the entry id.
    #[must_use]
    pub fn key(&self) -> String {
        match self {
            Self::Pinned(specs) => crate::controller::bundle_key(specs),
            Self::MainRepo(entry) => entry.id.to_owned(),
            Self::Leftovers(_) => LEFTOVERS_KEY.to_owned(),
            Self::Reline(entry) => format!("reline:{}", entry.key()),
            Self::Waifu2x => WAIFU2X_KEY.to_owned(),
        }
    }

    /// The pinned specs of this target; empty for anything else.
    #[must_use]
    pub fn specs(&self) -> &[&'static ExternalModelSpec] {
        match self {
            Self::Pinned(specs) => specs,
            Self::MainRepo(_) | Self::Leftovers(_) | Self::Reline(_) | Self::Waifu2x => &[],
        }
    }

    /// The user-facing name of this target.
    #[must_use]
    pub fn display_name(&self) -> String {
        match self {
            Self::Pinned(specs) => bundle_display_name(specs),
            Self::MainRepo(entry) => main_repo_display_name(entry),
            Self::Leftovers(_) => t!("settings.models.job.leftovers_name").to_string(),
            Self::Reline(entry) => entry.name.clone(),
            // A product name, the same in every language.
            Self::Waifu2x => "waifu2x".to_owned(),
        }
    }
}

/// What the current file of a job is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobPhase {
    /// Bytes are arriving from the network.
    Downloading,
    /// Hashing bytes already on disk, or extracting a member.
    Verifying,
    /// Hashing a file found on disk without its marker.
    Adopting,
    /// Another transfer in this process (a run's implicit `ensure_*`) is fetching this file.
    WaitingForOtherDownload,
    /// A transient failure: waiting `delay_secs` before retry `attempt` of `max_attempts`.
    Retrying { attempt: u32, max_attempts: u32, delay_secs: u64 },
}

/// One progress report of a job, the same shape for every target. A delete reports nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobProgress {
    /// Zero-based index of the current file.
    pub file_index: usize,
    /// Files this job handles.
    pub file_count: usize,
    /// Path of the current file: catalog-relative for a pinned spec, repository-relative else.
    pub file_path: Cow<'static, str>,
    /// Current activity.
    pub phase: JobPhase,
    /// Bytes of the current file handled so far.
    pub file_done: u64,
    /// Size of the current file, `None` until the server announced it.
    pub file_total: Option<u64>,
    /// Bytes of the whole job handled so far.
    pub total_done: u64,
    /// Bytes of the whole job, `None` when unknown (a main-repository transfer learns each
    /// file's size only when it reaches it).
    pub total_bytes: Option<u64>,
}

impl From<&ExternalDownloadProgress> for JobProgress {
    fn from(progress: &ExternalDownloadProgress) -> Self {
        let phase = match progress.phase {
            ExternalDownloadPhase::Downloading => JobPhase::Downloading,
            ExternalDownloadPhase::Verifying => JobPhase::Verifying,
            ExternalDownloadPhase::Adopting => JobPhase::Adopting,
            ExternalDownloadPhase::Retrying { attempt, max_attempts, delay_secs } => JobPhase::Retrying { attempt, max_attempts, delay_secs },
        };
        Self {
            file_index: progress.file_index,
            file_count: progress.file_count,
            file_path: Cow::Borrowed(progress.file_path),
            phase,
            file_done: progress.file_done,
            file_total: Some(progress.file_total),
            total_done: progress.total_done,
            total_bytes: Some(progress.total_bytes),
        }
    }
}

impl JobProgress {
    /// One step of a waifu2x install. Extraction counts archive entries in the byte fields: the
    /// bar only needs a fraction there, and `JobPhase::Verifying` names no sizes.
    fn from_waifu2x(step: Waifu2xInstallProgress) -> Self {
        let (phase, done, total) = match step {
            Waifu2xInstallProgress::Downloading { done, total } => (JobPhase::Downloading, done, total),
            Waifu2xInstallProgress::Verifying { done, total } => (JobPhase::Verifying, done, total),
            Waifu2xInstallProgress::Retrying { attempt, max_attempts } => (JobPhase::Retrying { attempt, max_attempts, delay_secs: 0 }, 0, 0),
            Waifu2xInstallProgress::Extracting { done, total } => (JobPhase::Verifying, u64::try_from(done).unwrap_or(u64::MAX), u64::try_from(total).unwrap_or(u64::MAX)),
        };
        let total = (total > 0).then_some(total);
        Self { file_index: 0, file_count: 1, file_path: Cow::Borrowed(WAIFU2X_PROGRESS_FILE), phase, file_done: done, file_total: total, total_done: done, total_bytes: total }
    }
}

/// Folds the per-file events of a main-repository transfer into running job totals.
#[derive(Debug, Default)]
struct MainRepoTally {
    /// Bytes of the files finished so far.
    finished: u64,
    /// The file in flight and its staged bytes.
    current: Option<(String, u64)>,
}

impl MainRepoTally {
    /// The job progress after `event`.
    fn progress(&mut self, event: &ModelDownloadEvent) -> JobProgress {
        match &mut self.current {
            Some((file, staged)) if *file == event.file => *staged = event.staged,
            current => {
                if let Some((_, staged)) = current.take() {
                    self.finished = self.finished.saturating_add(staged);
                }
                *current = Some((event.file.clone(), event.staged));
            }
        }
        let phase = match event.phase {
            ModelDownloadPhase::WaitingForOtherDownload => JobPhase::WaitingForOtherDownload,
            ModelDownloadPhase::Downloading => JobPhase::Downloading,
            ModelDownloadPhase::Retrying { attempt, max_attempts, delay_secs } => JobPhase::Retrying { attempt, max_attempts, delay_secs },
        };
        JobProgress {
            file_index: event.file_index,
            file_count: event.file_count,
            file_path: Cow::Owned(event.file.clone()),
            phase,
            file_done: event.staged,
            file_total: event.total,
            total_done: self.finished.saturating_add(event.staged),
            total_bytes: None,
        }
    }
}

/// The identity of a job, fixed when it starts and shared with every viewer.
#[derive(Debug)]
pub struct JobInfo {
    /// Process-unique number; later jobs have larger ones.
    pub seq: u64,
    /// What it does.
    pub kind: JobKind,
    /// The key viewers match it by. An adoption carries the key of the bundle it was found for,
    /// which may hold more specs than `target`.
    pub key: String,
    /// What it works on.
    pub target: JobTarget,
    /// Fingerprint of the Hugging Face token it started under: its access answers count only
    /// while that token is the current one.
    pub(crate) token: u64,
}

/// A running job as one read of the service saw it.
#[derive(Debug, Clone)]
pub struct RunningJob {
    /// Its identity.
    pub job: Arc<JobInfo>,
    /// The last progress report, `None` before the first one (and always for a delete).
    pub progress: Option<JobProgress>,
    /// Spec ids of the target that already finished; the job goes on with the rest.
    pub installed: Vec<&'static str>,
    /// Whether a cancel was requested and the job has not stopped yet.
    pub cancel_requested: bool,
}

/// One cheap read of the service, fit for per-frame use.
#[derive(Debug, Clone)]
pub struct JobSnapshot {
    /// The running job, if any.
    pub running: Option<RunningJob>,
    /// `seq` of the newest finished job; 0 before the first one.
    pub last_finished_seq: u64,
}

/// A job that ended, as every viewer sees it.
#[derive(Debug, Clone)]
pub struct FinishedJob {
    /// Its `JobInfo::seq`.
    pub seq: u64,
    /// What it did.
    pub kind: JobKind,
    /// Its `JobInfo::key`.
    pub key: String,
    /// What it worked on.
    pub target: JobTarget,
    /// The outcome to show; `None` for a job that did all it was asked (a verify always leaves
    /// one). A cancel is a notice, not a failure.
    pub notice: Option<DownloadNotice>,
    /// Spec ids completed before it ended (also when it then failed).
    pub installed: Vec<&'static str>,
    /// Spec ids whose markers a verify deleted (also when it stopped early).
    pub invalidated: Vec<&'static str>,
    /// What a delete removed and kept, also when it then failed on a later spec.
    pub delete_report: Option<DeleteReport>,
    /// Access answers the job met, oldest first.
    pub(crate) access: Vec<(&'static str, HfAccess)>,
    /// Fingerprint of the token those answers were made with.
    pub(crate) token: u64,
}

/// Why a job did not start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// One job runs at a time and this one holds the slot.
    Busy {
        /// What it does.
        kind: JobKind,
        /// The user-facing name of its target.
        name: String,
    },
    /// The target holds nothing to work on.
    Empty,
    /// This kind does not exist for this target.
    Unsupported,
    /// The operating system refused a thread; the detail is for the log.
    Spawn(String),
}

impl StartError {
    /// The localized text of this refusal; `Busy` names what runs.
    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::Busy { kind: JobKind::Download, name } => tf!("settings.models.job.busy_download_error", name = name),
            Self::Busy { kind: JobKind::Verify, name } => tf!("settings.models.job.busy_verify_error", name = name),
            Self::Busy { kind: JobKind::Adopt, name } => tf!("settings.models.job.busy_adopt_error", name = name),
            Self::Busy { kind: JobKind::Delete, name } => tf!("settings.models.job.busy_delete_error", name = name),
            Self::Empty | Self::Unsupported | Self::Spawn(_) => t!("settings.models.job.start_failed_error").to_string(),
        }
    }
}

/// Localized user-facing text of a failed delete. English diagnostic parts stay in the log.
#[must_use]
pub fn delete_error_message(err: &DeleteError) -> String {
    match err {
        DeleteError::Busy { .. } => t!("settings.models.job.delete_refused_busy_error").to_string(),
        DeleteError::InUse { path, .. } => tf!("settings.models.job.delete_in_use_or_denied_error", path = path.display()),
        DeleteError::Io { path, .. } => tf!("settings.models.job.delete_io_error", path = path.display()),
        DeleteError::Symlinked { path } => tf!("settings.models.job.delete_symlinked_error", path = path.display()),
        // The hook's text is already localized (`unload`).
        DeleteError::Unload(reason) => reason.clone(),
        DeleteError::InvalidSpec(_) => t!("translation.ocr_model.invalid_spec_error").to_string(),
        DeleteError::Unsupported => t!("translation.ocr_model.unsupported_error").to_string(),
    }
}

/// Blocking download of one main-repository entry (job thread only).
pub(crate) type MainRepoDownloadJob = fn(&'static MainRepoEntry, &AtomicBool, &mut dyn FnMut(&ModelDownloadEvent)) -> Result<(), ModelEnsureError>;
/// Blocking delete of one pinned bundle as a whole (job thread only).
pub(crate) type DeletePinnedJob = fn(&[&'static ExternalModelSpec]) -> BundleDelete;
/// Blocking delete of one main-repository entry (job thread only).
pub(crate) type DeleteMainRepoJob = fn(&'static MainRepoEntry) -> Result<DeleteReport, DeleteError>;

/// Blocking removal of leftovers (job thread only).
pub(crate) type RemoveLeftoversJob = fn(&[PathBuf]) -> LeftoverRemoval;
/// Blocking download of one Reline model (job thread only).
pub(crate) type RelineDownloadJob = fn(&RelineCatalogEntry, &AtomicBool, &mut dyn FnMut(&ModelDownloadEvent)) -> Result<PathBuf, RelineError>;
/// Blocking delete of one Reline model (job thread only); an absent model is success.
pub(crate) type RelineDeleteJob = fn(&RelineCatalogEntry) -> Result<DeleteReport, DeleteError>;
/// Blocking install of the waifu2x package (job thread only).
pub(crate) type Waifu2xInstallJob = fn(&AtomicBool, &mut dyn FnMut(Waifu2xInstallProgress)) -> Result<(), Waifu2xInstallError>;
/// Blocking delete of the waifu2x package (job thread only).
pub(crate) type Waifu2xDeleteJob = fn() -> Result<DeleteReport, DeleteError>;

/// The worker bodies of a service. Each resolves its root on the job thread. Production uses the
/// real `ms_sysprobe` functions; tests inject fakes.
#[derive(Clone, Copy)]
pub(crate) struct JobBodies {
    pub(crate) jobs: Jobs,
    pub(crate) adopt: AdoptJob,
    pub(crate) access: AccessCheck,
    pub(crate) main_repo_download: MainRepoDownloadJob,
    pub(crate) delete_pinned: DeletePinnedJob,
    pub(crate) delete_main_repo: DeleteMainRepoJob,
    pub(crate) remove_leftovers: RemoveLeftoversJob,
    pub(crate) reline_download: RelineDownloadJob,
    pub(crate) reline_delete: RelineDeleteJob,
    pub(crate) waifu2x_install: Waifu2xInstallJob,
    pub(crate) waifu2x_delete: Waifu2xDeleteJob,
}

/// Production main-repository download under `ms_config::models_dir()`.
fn real_main_repo_download(entry: &'static MainRepoEntry, cancel: &AtomicBool, progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<(), ModelEnsureError> {
    ensure_main_repo_entry(&config::models_dir(), entry, &mut EnsureCtx { cancel, progress })
}

/// Production pinned delete under `ms_config::side_models_dir()`, against the whole catalog.
fn real_delete_pinned(specs: &[&'static ExternalModelSpec]) -> BundleDelete {
    delete_external_models(&config::side_models_dir(), specs, &all_specs())
}

/// Production main-repository delete under `ms_config::models_dir()`.
fn real_delete_main_repo(entry: &'static MainRepoEntry) -> Result<DeleteReport, DeleteError> {
    delete_main_repo_entry(&config::models_dir(), entry)
}

/// The roots a disk scan walks and leftover removal accepts: one list, so a scan's leftovers are
/// always removable. Uncached `ms_config` paths: worker threads only, never the GUI thread.
#[must_use]
pub fn disk_scan_roots() -> Vec<PathBuf> {
    vec![config::models_dir(), config::waifu2x_dir()]
}

/// Production leftover removal against [`disk_scan_roots`].
fn real_remove_leftovers(paths: &[PathBuf]) -> LeftoverRemoval {
    let roots = disk_scan_roots();
    let roots: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
    disk_usage::remove_leftovers(&roots, paths)
}

/// Production Reline download under `ms_config::reline_models_dir()`.
fn real_reline_download(entry: &RelineCatalogEntry, cancel: &AtomicBool, progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<PathBuf, RelineError> {
    reline::download_model(&config::reline_models_dir(), entry, cancel, progress)
}

/// Production Reline delete under `ms_config::reline_models_dir()`.
fn real_reline_delete(entry: &RelineCatalogEntry) -> Result<DeleteReport, DeleteError> {
    let root = config::reline_models_dir();
    if let Some(path) = reline::find_installed(&root, &entry.filename) {
        reline::delete_model(&root, &path)?;
    }
    Ok(DeleteReport::default())
}

/// Production waifu2x install under `ms_config::waifu2x_dir()`.
fn real_waifu2x_install(cancel: &AtomicBool, progress: &mut dyn FnMut(Waifu2xInstallProgress)) -> Result<(), Waifu2xInstallError> {
    waifu2x::install(&config::waifu2x_dir(), cancel, progress)
}

/// Production waifu2x delete under `ms_config::waifu2x_dir()`.
fn real_waifu2x_delete() -> Result<DeleteReport, DeleteError> {
    waifu2x::delete(&config::waifu2x_dir())
}

/// The slot of the running job.
struct RunningSlot {
    job: Arc<JobInfo>,
    cancel: Arc<AtomicBool>,
    /// Latest wins; written by the job thread per report, read once per viewer frame.
    progress: Arc<Mutex<Option<JobProgress>>>,
    installed: Vec<&'static str>,
}

/// Everything behind the service mutex.
#[derive(Default)]
struct ServiceState {
    running: Option<RunningSlot>,
    finished: VecDeque<FinishedJob>,
    /// The last notice per key with the token of its job, for viewers created after the job
    /// ended. Bounded by the number of targets.
    notices: HashMap<String, (DownloadNotice, u64)>,
    next_seq: u64,
    last_finished_seq: u64,
}

/// What a job body hands to [`FinishGuard`].
#[derive(Default)]
struct JobOutcome {
    notice: Option<DownloadNotice>,
    invalidated: Vec<&'static str>,
    delete_report: Option<DeleteReport>,
    access: Vec<(&'static str, HfAccess)>,
}

impl JobOutcome {
    /// The outcome of a body that only leaves a notice.
    fn with_notice(notice: Option<DownloadNotice>) -> Self {
        Self { notice, ..Self::default() }
    }
}

/// Frees the slot when the job thread ends, however it ends: a body that panicked leaves no
/// outcome here and is reported as a failed finish.
struct FinishGuard {
    service: &'static JobService,
    job: Arc<JobInfo>,
    outcome: Option<JobOutcome>,
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        let outcome = self.outcome.take().unwrap_or_else(|| {
            ms_log::runtime_log::log_error(format!("[model-job] {:?} of '{}' panicked; the job is reported as failed", self.job.kind, self.job.key));
            JobOutcome::with_notice(Some(DownloadNotice::Failed(t!("settings.models.job.crashed_error").to_string())))
        });
        self.service.finish(&self.job, outcome);
    }
}

/// Reads a progress slot; a poisoned one only means a panic mid-store of a plain value.
fn read_progress(slot: &Mutex<Option<JobProgress>>) -> Option<JobProgress> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Stores a report, latest wins.
fn store_progress(slot: &Mutex<Option<JobProgress>>, progress: JobProgress) {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(progress);
}

/// The model job service. See the file header.
pub struct JobService {
    state: Mutex<ServiceState>,
    bodies: JobBodies,
}

impl std::fmt::Debug for JobService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobService").field("running", &self.snapshot().running.map(|running| running.job)).finish_non_exhaustive()
    }
}

impl JobService {
    fn new(bodies: JobBodies) -> Self {
        Self { state: Mutex::new(ServiceState::default()), bodies }
    }

    /// The process's service over the real bodies. First use registers the before-delete hook.
    /// Resolves no path, so the GUI thread may call it.
    #[must_use]
    pub fn global() -> &'static Self {
        static SERVICE: OnceLock<JobService> = OnceLock::new();
        SERVICE.get_or_init(|| {
            #[cfg(not(target_arch = "wasm32"))]
            ms_sysprobe::ai_models::external::set_before_delete_hook(crate::unload::before_delete);
            Self::new(JobBodies {
                jobs: real_jobs(),
                adopt: real_adopt_job,
                access: real_access_check(),
                main_repo_download: real_main_repo_download,
                delete_pinned: real_delete_pinned,
                delete_main_repo: real_delete_main_repo,
                remove_leftovers: real_remove_leftovers,
                reline_download: real_reline_download,
                reline_delete: real_reline_delete,
                waifu2x_install: real_waifu2x_install,
                waifu2x_delete: real_waifu2x_delete,
            })
        })
    }

    /// A private service over `bodies`, for one test: nothing is shared with any other.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn leaked(bodies: JobBodies) -> &'static Self {
        Box::leak(Box::new(Self::new(bodies)))
    }

    /// A poisoned lock only means a panic during a field copy; the state stays consistent.
    fn lock(&self) -> MutexGuard<'_, ServiceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts `kind` on `target`, which then runs whoever drops what. Cheap: GUI thread is fine.
    ///
    /// # Errors
    /// `Busy` while a job runs (naming it), `Empty` for an empty bundle, `Unsupported` for a
    /// verify or adoption of anything but a pinned bundle or anything but a delete of leftovers,
    /// `Spawn` when no thread could be started.
    pub fn start(&'static self, kind: JobKind, target: JobTarget) -> Result<Arc<JobInfo>, StartError> {
        let key = target.key();
        self.start_keyed(kind, key, target)
    }

    /// [`Self::start`] under an explicit viewer key (an adoption's is its whole bundle's).
    pub(crate) fn start_keyed(&'static self, kind: JobKind, key: String, target: JobTarget) -> Result<Arc<JobInfo>, StartError> {
        if matches!(&target, JobTarget::Pinned(specs) if specs.is_empty()) {
            ms_log::runtime_log::log_error(format!("[model-job] {kind:?} refused: empty model bundle"));
            return Err(StartError::Empty);
        }
        if matches!((&target, kind), (JobTarget::MainRepo(_) | JobTarget::Reline(_) | JobTarget::Waifu2x, JobKind::Verify | JobKind::Adopt) | (JobTarget::Leftovers(_), JobKind::Download | JobKind::Verify | JobKind::Adopt)) {
            ms_log::runtime_log::log_error(format!("[model-job] {kind:?} of '{key}' refused: this target does not support it"));
            return Err(StartError::Unsupported);
        }
        // A cache read, outside the lock.
        let token = token_fingerprint(&(self.bodies.access.token)());
        let (job, cancel, progress) = {
            let mut state = self.lock();
            if let Some(running) = &state.running {
                let job = Arc::clone(&running.job);
                drop(state);
                ms_log::runtime_log::log_info(format!("[model-job] {kind:?} of '{key}' refused: {:?} of '{}' is running", job.kind, job.key));
                return Err(StartError::Busy { kind: job.kind, name: job.target.display_name() });
            }
            state.next_seq = state.next_seq.saturating_add(1);
            let job = Arc::new(JobInfo { seq: state.next_seq, kind, key, target, token });
            state.notices.remove(&job.key);
            let cancel = Arc::new(AtomicBool::new(false));
            let progress = Arc::new(Mutex::new(None));
            state.running = Some(RunningSlot { job: Arc::clone(&job), cancel: Arc::clone(&cancel), progress: Arc::clone(&progress), installed: Vec::new() });
            (job, cancel, progress)
        };
        ms_log::runtime_log::log_info(format!("[model-job] {:?} started: '{}' (seq {})", job.kind, job.key, job.seq));
        let thread_job = Arc::clone(&job);
        let spawned = thread::Builder::new().name("model-job".to_owned()).spawn(move || {
            let mut guard = FinishGuard { service: self, job: Arc::clone(&thread_job), outcome: None };
            guard.outcome = Some(self.run(&thread_job, &cancel, &progress));
        });
        match spawned {
            // Detached: the service, not the handle, knows when the job ended.
            Ok(handle) => {
                drop(handle);
                Ok(job)
            }
            Err(err) => {
                ms_log::runtime_log::log_error(format!("[model-job] no thread for '{}': {err}", job.key));
                self.lock().running = None;
                Err(StartError::Spawn(err.to_string()))
            }
        }
    }

    /// Asks the running job to stop at its next chunk; its finish then carries a cancelled
    /// notice. A delete ignores it, and without a job this does nothing.
    pub fn cancel(&self) {
        let state = self.lock();
        if let Some(running) = &state.running {
            Self::request_cancel(running);
        }
    }

    /// [`Self::cancel`] only while the running job is the one numbered `seq`, so a viewer's stale
    /// button cannot stop the next job.
    pub fn cancel_job(&self, seq: u64) {
        let state = self.lock();
        if let Some(running) = state.running.as_ref().filter(|running| running.job.seq == seq) {
            Self::request_cancel(running);
        }
    }

    fn request_cancel(running: &RunningSlot) {
        if running.job.kind == JobKind::Delete {
            ms_log::runtime_log::log_info(format!("[model-job] the delete of '{}' cannot be cancelled", running.job.key));
        } else {
            running.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// The running job and the newest finished seq. Cheap: per-frame use is fine.
    #[must_use]
    pub fn snapshot(&self) -> JobSnapshot {
        let state = self.lock();
        JobSnapshot { running: Self::running_view(&state), last_finished_seq: state.last_finished_seq }
    }

    fn running_view(state: &ServiceState) -> Option<RunningJob> {
        state.running.as_ref().map(|running| RunningJob {
            job: Arc::clone(&running.job),
            progress: read_progress(&running.progress),
            installed: running.installed.clone(),
            cancel_requested: running.cancel.load(Ordering::Relaxed),
        })
    }

    /// The kept jobs that finished after `seq`, oldest first. Pass `JobSnapshot::last_finished_seq`
    /// or the last `FinishedJob::seq` seen.
    #[must_use]
    pub fn finished_since(&self, seq: u64) -> Vec<FinishedJob> {
        Self::finished_after(&self.lock(), seq)
    }

    fn finished_after(state: &ServiceState, seq: u64) -> Vec<FinishedJob> {
        state.finished.iter().filter(|job| job.seq > seq).cloned().collect()
    }

    /// Blocks until job `seq` ended and returns its finish, passing its progress on meanwhile;
    /// `None` when the finish is gone (`FINISHED_CAP` jobs ended since). Worker threads only.
    pub fn wait_for(&self, seq: u64, on_progress: &mut dyn FnMut(&JobProgress)) -> Option<FinishedJob> {
        loop {
            let (running, finished) = self.poll_since(seq.saturating_sub(1));
            if let Some(job) = finished.into_iter().find(|job| job.seq == seq) {
                return Some(job);
            }
            let running = running.filter(|running| running.job.seq == seq)?;
            if let Some(progress) = &running.progress {
                on_progress(progress);
            }
            thread::sleep(WAIT_POLL);
        }
    }

    /// One consistent read of the running job and the finishes after `seq`: a job is in exactly
    /// one of the two.
    pub(crate) fn poll_since(&self, seq: u64) -> (Option<RunningJob>, Vec<FinishedJob>) {
        let state = self.lock();
        (Self::running_view(&state), Self::finished_after(&state, seq))
    }

    /// The notices a viewer created now inherits. A refusal of another token says nothing about
    /// the current one, so it is left out.
    pub(crate) fn notices_for(&self, token: u64) -> HashMap<String, DownloadNotice> {
        self.lock()
            .notices
            .iter()
            .filter(|(_key, (notice, job_token))| *job_token == token || !matches!(notice, DownloadNotice::Access { .. }))
            .map(|(key, (notice, _token))| (key.clone(), notice.clone()))
            .collect()
    }

    /// Records that `spec_id` of job `seq` is done.
    fn note_installed(&self, seq: u64, spec_id: &'static str) {
        if let Some(running) = self.lock().running.as_mut().filter(|running| running.job.seq == seq) {
            running.installed.push(spec_id);
        }
    }

    /// Frees the slot and publishes the end of `job`.
    fn finish(&self, job: &JobInfo, outcome: JobOutcome) {
        let mut state = self.lock();
        let installed = state.running.take_if(|running| running.job.seq == job.seq).map_or_else(Vec::new, |running| running.installed);
        match &outcome.notice {
            Some(notice) => {
                state.notices.insert(job.key.clone(), (notice.clone(), job.token));
            }
            None => {
                state.notices.remove(&job.key);
            }
        }
        state.last_finished_seq = job.seq;
        if state.finished.len() >= FINISHED_CAP {
            state.finished.pop_front();
        }
        state.finished.push_back(FinishedJob {
            seq: job.seq,
            kind: job.kind,
            key: job.key.clone(),
            target: job.target.clone(),
            notice: outcome.notice,
            installed,
            invalidated: outcome.invalidated,
            delete_report: outcome.delete_report,
            access: outcome.access,
            token: job.token,
        });
    }

    /// The job thread's body: runs what `job` asks and says how it ended. Blocking.
    fn run(&'static self, job: &JobInfo, cancel: &AtomicBool, slot: &Mutex<Option<JobProgress>>) -> JobOutcome {
        let mut report = |progress: &ExternalDownloadProgress| store_progress(slot, JobProgress::from(progress));
        let mut installed = |spec: &'static ExternalModelSpec| self.note_installed(job.seq, spec.id);
        let key = &job.key;
        match (&job.target, job.kind) {
            (JobTarget::Pinned(specs), JobKind::Download) => {
                let mut access = Vec::new();
                let result = run_bundle_download(self.bodies.jobs, self.bodies.access.probe, specs, cancel, &mut report, &mut installed, &mut |repo_id, answer| {
                    access.push((repo_id, answer.clone()));
                });
                match &result {
                    Ok(()) => ms_log::runtime_log::log_info(format!("[model-job] download of '{key}' finished")),
                    Err(err) => ms_log::runtime_log::log_error(format!("[model-job] download of '{key}' ended: {err}")),
                }
                // A 401 / 403 met mid-transfer arrives only through the result: it is the
                // repository's current answer too.
                if let Err(ms_sysprobe::ai_models::external::ExternalModelError::AccessDenied { repo_id, access: answer }) = &result {
                    access.push((*repo_id, answer.clone()));
                }
                JobOutcome { notice: notice_from_download_result(result), access, ..JobOutcome::default() }
            }
            (JobTarget::Pinned(specs), JobKind::Verify) => {
                let mut invalidated = Vec::new();
                let result = run_bundle_verify(self.bodies.jobs, specs, cancel, &mut report, &mut invalidated);
                match &result {
                    Ok(0) => ms_log::runtime_log::log_info(format!("[model-job] verify of '{key}': every file is intact")),
                    Ok(damaged) => ms_log::runtime_log::log_warn(format!("[model-job] verify of '{key}': {damaged} files damaged or missing; invalidated specs: {invalidated:?}")),
                    Err(err) => ms_log::runtime_log::log_error(format!("[model-job] verify of '{key}' ended: {err}")),
                }
                JobOutcome { notice: Some(notice_from_verify_result(result)), invalidated, ..JobOutcome::default() }
            }
            (JobTarget::Pinned(specs), JobKind::Adopt) => {
                let result = run_bundle_adopt(self.bodies.adopt, specs, cancel, &mut report, &mut installed);
                match &result {
                    Ok(()) => ms_log::runtime_log::log_info(format!("[model-job] adoption of '{key}' finished")),
                    Err(err) => ms_log::runtime_log::log_warn(format!("[model-job] adoption of '{key}' ended: {err}")),
                }
                JobOutcome::with_notice(notice_from_adopt_result(result))
            }
            (JobTarget::Pinned(specs), JobKind::Delete) => self.run_pinned_delete(key, specs),
            (JobTarget::MainRepo(entry), JobKind::Download) => {
                let mut tally = MainRepoTally::default();
                let result = (self.bodies.main_repo_download)(entry, cancel, &mut |event| store_progress(slot, tally.progress(event)));
                match result {
                    Ok(()) => {
                        ms_log::runtime_log::log_info(format!("[model-job] download of '{key}' finished"));
                        JobOutcome::default()
                    }
                    Err(ModelEnsureError::Cancelled) => JobOutcome::with_notice(Some(DownloadNotice::Cancelled)),
                    Err(ModelEnsureError::Failed(text)) => {
                        ms_log::runtime_log::log_error(format!("[model-job] download of '{key}' ended: {text}"));
                        JobOutcome::with_notice(Some(DownloadNotice::Failed(text)))
                    }
                }
            }
            (JobTarget::MainRepo(entry), JobKind::Delete) => Self::delete_outcome(key, (self.bodies.delete_main_repo)(entry)),
            (JobTarget::Leftovers(paths), JobKind::Delete) => JobOutcome::with_notice(leftovers_notice(key, &(self.bodies.remove_leftovers)(paths))),
            (JobTarget::Reline(entry), JobKind::Download) => {
                let mut tally = MainRepoTally::default();
                let result = (self.bodies.reline_download)(entry, cancel, &mut |event| store_progress(slot, tally.progress(event)));
                JobOutcome::with_notice(reline_notice(key, &result))
            }
            (JobTarget::Reline(entry), JobKind::Delete) => Self::delete_outcome(key, (self.bodies.reline_delete)(entry)),
            (JobTarget::Waifu2x, JobKind::Download) => {
                let result = (self.bodies.waifu2x_install)(cancel, &mut |step| store_progress(slot, JobProgress::from_waifu2x(step)));
                JobOutcome::with_notice(waifu2x_notice(key, &result))
            }
            (JobTarget::Waifu2x, JobKind::Delete) => Self::delete_outcome(key, (self.bodies.waifu2x_delete)()),
            // `start_keyed` refuses these; kept exhaustive.
            (JobTarget::MainRepo(_) | JobTarget::Reline(_) | JobTarget::Waifu2x, JobKind::Verify | JobKind::Adopt) | (JobTarget::Leftovers(_), JobKind::Download | JobKind::Verify | JobKind::Adopt) => {
                JobOutcome::with_notice(Some(DownloadNotice::Failed(StartError::Unsupported.user_message())))
            }
        }
    }

    /// The outcome of a delete of one thing.
    fn delete_outcome(key: &str, result: Result<DeleteReport, DeleteError>) -> JobOutcome {
        match result {
            Ok(report) => {
                ms_log::runtime_log::log_info(format!("[model-job] delete of '{key}' finished"));
                JobOutcome { delete_report: Some(report), ..JobOutcome::default() }
            }
            Err(err) => JobOutcome::with_notice(Some(delete_failure(key, &err))),
        }
    }

    /// Deletes the bundle `specs` as one: a refusal touches none of it, and what real I/O failure
    /// left behind an earlier spec's removal stays in the report.
    fn run_pinned_delete(&self, key: &str, specs: &[&'static ExternalModelSpec]) -> JobOutcome {
        let BundleDelete { report, failure } = (self.bodies.delete_pinned)(specs);
        let notice = failure.as_ref().map(|err| delete_failure(key, err));
        if notice.is_none() {
            ms_log::runtime_log::log_info(format!("[model-job] delete of '{key}' finished"));
        }
        JobOutcome { notice, delete_report: Some(report), ..JobOutcome::default() }
    }
}

/// Logs a failed delete and turns it into its notice.
fn delete_failure(key: &str, err: &DeleteError) -> DownloadNotice {
    ms_log::runtime_log::log_error(format!("[model-job] delete of '{key}' ended: {err}"));
    DownloadNotice::Failed(delete_error_message(err))
}

/// The notice of a finished Reline download; `None` when the model is in place.
fn reline_notice(key: &str, result: &Result<PathBuf, RelineError>) -> Option<DownloadNotice> {
    match result {
        Ok(path) => {
            ms_log::runtime_log::log_info(format!("[model-job] download of '{key}' finished: {}", path.display()));
            None
        }
        Err(RelineError::Cancelled) => Some(DownloadNotice::Cancelled),
        Err(err) => {
            ms_log::runtime_log::log_error(format!("[model-job] download of '{key}' ended: {err}"));
            Some(DownloadNotice::Failed(reline_error_message(err)))
        }
    }
}

/// The notice of a finished waifu2x install; `None` when the package is in place.
fn waifu2x_notice(key: &str, result: &Result<(), Waifu2xInstallError>) -> Option<DownloadNotice> {
    match result {
        Ok(()) => {
            ms_log::runtime_log::log_info(format!("[model-job] download of '{key}' finished"));
            None
        }
        Err(Waifu2xInstallError::Cancelled | Waifu2xInstallError::Download { source: ms_download::DownloadError::Cancelled, .. }) => Some(DownloadNotice::Cancelled),
        Err(err) => {
            ms_log::runtime_log::log_error(format!("[model-job] download of '{key}' ended: {err}"));
            Some(DownloadNotice::Failed(waifu2x_install_error_message(err)))
        }
    }
}

/// The notice of a leftover removal; `None` when nothing failed. The file level detail went to
/// the log in `remove_leftovers`.
fn leftovers_notice(key: &str, removal: &LeftoverRemoval) -> Option<DownloadNotice> {
    let (path, _error) = removal.failed.first()?;
    ms_log::runtime_log::log_error(format!("[model-job] delete of '{key}' left {} of its files", removal.failed.len()));
    Some(DownloadNotice::Failed(tf!("settings.models.job.leftovers_failed_error", count = removal.failed.len(), path = path.display())))
}

/// Whether the model store changed since `seen`, moving `seen` to now. Keep `seen` next to
/// whatever was derived from the disk: a holder that is not polled for a while (a hidden tab)
/// gets its one `true` at the next poll. Lock-free: GUI thread is fine.
pub fn revision_moved(seen: &mut u64) -> bool {
    revision_moved_to(seen, store_revision::current())
}

/// [`revision_moved`] against an already read revision.
fn revision_moved_to(seen: &mut u64, current: u64) -> bool {
    let moved = *seen != current;
    *seen = current;
    moved
}

/// Fake bodies shared with the controller's tests: nothing below touches a disk.
#[cfg(any(test, feature = "test-support"))]
impl JobBodies {
    /// `jobs` and adoption as given, every main-repository and delete body refusing.
    pub(crate) fn fake(jobs: Jobs, adopt: AdoptJob, access: AccessCheck) -> Self {
        fn no_main_repo_download(_entry: &'static MainRepoEntry, _cancel: &AtomicBool, _progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<(), ModelEnsureError> {
            Err(ModelEnsureError::Failed("disabled in this test".to_owned()))
        }
        fn no_delete_pinned(_specs: &[&'static ExternalModelSpec]) -> BundleDelete {
            BundleDelete { report: DeleteReport::default(), failure: Some(DeleteError::Unsupported) }
        }
        fn no_delete_main_repo(_entry: &'static MainRepoEntry) -> Result<DeleteReport, DeleteError> {
            Err(DeleteError::Unsupported)
        }
        fn no_remove_leftovers(paths: &[PathBuf]) -> LeftoverRemoval {
            LeftoverRemoval { removed: Vec::new(), failed: paths.iter().map(|path| (path.clone(), std::io::Error::other("disabled in this test"))).collect() }
        }
        fn no_reline_download(_entry: &RelineCatalogEntry, _cancel: &AtomicBool, _progress: &mut dyn FnMut(&ModelDownloadEvent)) -> Result<PathBuf, RelineError> {
            Err(RelineError::CatalogMalformed { detail: "disabled in this test".to_owned() })
        }
        fn no_reline_delete(_entry: &RelineCatalogEntry) -> Result<DeleteReport, DeleteError> {
            Err(DeleteError::Unsupported)
        }
        fn no_waifu2x_install(_cancel: &AtomicBool, _progress: &mut dyn FnMut(Waifu2xInstallProgress)) -> Result<(), Waifu2xInstallError> {
            Err(Waifu2xInstallError::Cancelled)
        }
        fn no_waifu2x_delete() -> Result<DeleteReport, DeleteError> {
            Err(DeleteError::Unsupported)
        }
        Self {
            jobs,
            adopt,
            access,
            main_repo_download: no_main_repo_download,
            delete_pinned: no_delete_pinned,
            delete_main_repo: no_delete_main_repo,
            remove_leftovers: no_remove_leftovers,
            reline_download: no_reline_download,
            reline_delete: no_reline_delete,
            waifu2x_install: no_waifu2x_install,
            waifu2x_delete: no_waifu2x_delete,
        }
    }
}

#[cfg(test)]
#[path = "jobs/tests.rs"]
mod tests;
