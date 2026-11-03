/*
File: crates/ms-model-store/src/controller.rs

Purpose:
Download / install-state controller for the app-managed EXTERNAL models (pinned specs of
`ms_sysprobe::ai_models::{external, external_catalog, easyocr}`) that a panel offers to
download explicitly: Baberu OCR, the PaddleOCR-VL variants, the EasyOCR script models and the
Surya checkpoints in the Translation tab; the SDXL configs and the FLUX klein packages in the
Cleaning tab, which uses this controller and the panel block too. The blocking downloader lives
in `ms_sysprobe`; this file only runs it off the GUI thread and keeps the state for the panel.

Key items:
- Bundles: the unit a panel shows and downloads is a list of specs (`&[&'static
  ExternalModelSpec]`, e.g. Surya OCR = detection + recognition); `bundle_key` names it (the
  spec ids joined with `+`, so a one-spec bundle's key is the spec id).
- `OcrModelDownloadState`: the install state of a spec or (aggregated) a bundle (unknown,
  checking, missing, partial, installed, downloading with byte progress, status probe
  unavailable).
- `DownloadNotice`: the outcome of the last finished download of a bundle (cancelled /
  failed / refused by a gated repository), shown NEXT TO the state, never instead of it.
- `OcrModelPanelSnapshot`: what a panel's download block needs for one bundle in one frame
  (aggregated state, bytes still to download — a `Partial` spec counts only what it lacks, and
  no spec what a catalog twin on disk will provide —, notice, the OTHER bundle's download that blocks this one, if any, and the `RepoAccessLine`s
  of its gated repositories).
- Gated Hugging Face repositories (`ExternalSource::HuggingFace { gated: true }`): the
  controller checks access (`ms_sysprobe::ai_models::hf_access::hf_repo_access`, injected as
  `AccessCheck`) on a worker for every gated repository a shown bundle still needs (a spec
  probed `Missing` / `Partial`; an installed spec never), once per repository and token value
  (the repository is `ExternalModelSpec::gated_repo`, the catalog's one owner of it);
  `poll` compares the cached token (a fingerprint, never a copy) and a change drops every
  answer AND every `DownloadNotice::Access`, so the shown repositories are checked again and no
  refusal of the old token stays on screen. An `Unreachable` answer is not kept: it is asked
  again `UNREACHABLE_RECHECK` after it arrived (the per-frame `probe_unknown` compares one
  instant) and as soon as any job ends. A download re-checks the repositories of its pending
  specs before ANY transfer, with the job's cancel flag, and ends with `DownloadNotice::Access`
  on a definite refusal (`HfAccess::refuses_download`); an `Unreachable` answer does not stop
  it (the transfer decides). The Download button is never disabled by an access answer. A spec
  with no byte left to transfer (`remaining_bytes`: its files are on disk or reusable) is not
  asked about: no repository can refuse what does not travel.
- `OcrModelDownloadController`: one status worker (stat-only, per-spec probes) plus a per-viewer
  window onto the process-global job service (`jobs::JobService`), which runs at most one job
  at a time — a DOWNLOAD (the bundle's not-installed specs, sequentially) or a
  VERIFY (`start_verify`: hashes every file of every spec against its pin, deleting damaged
  files and the markers of every spec sharing them, the repair path for a same-size
  corruption the stat-only probe cannot see) — reporting one progress over the whole bundle.
  `poll` applies the service's running job and finishes, whoever started them: several
  controllers see one job and one finish. A finished verify re-probes the
  bundle and every spec it invalidated and leaves a neutral notice (intact / N files removed).
- Store revision: `poll` compares `store_revision`; a move re-probes every spec this controller
  knows, keeping the old state until the answer arrives (no "checking" flicker), so a delete or a
  job seen by another screen reaches a screen that only reads states. A running job's own specs
  are skipped: the job owns them.
- Automatic ADOPTION (`Adoption`, the third job kind): a spec probed `Missing` whose files are
  all on disk at their pinned sizes without its marker (`unmarked_files_present`, e.g. left by
  an older downloader) is adopted once per process — hashed against its pins and given its
  marker by `adopt_external_model`, with no network and nothing deleted. A bundle registered
  through `probe_unknown` / `request_bundle_status` is checked once all its specs are probed,
  then kept as decided (so the per-frame `probe_unknown` costs no allocation) until a status
  answer for one of its specs or an explicit re-ask; the job shows as `Verifying` with phase
  `Adopting`; a mismatch leaves a notice and the regular Download then fetches only the
  differing files. Only files with NO marker are adoptable (`unmarked_files_present`). An
  adoption that finds the service busy stays watched and is not recorded as attempted, so it
  runs once the slot is free.
- `running_job`: the kind of the process's one running job, for owners that gate other work on it.
- `offered_download_label`: the one owner of "which download button caption is visible for a
  snapshot" — used by the panel block AND (through `download_label_for_statuses`, the same
  aggregation over probe answers) by the "model is not downloaded" errors, so an error names
  exactly the button the user sees.
- `access_status_key`: the one `HfAccess` -> i18n key mapping (panel lines and errors).
- `external_error_message`: the typed `ExternalModelError` -> localized text mapping
  (`ExternalModelError::Display` is English diagnostic text: it goes to the log only, and
  no English detail — OS error text, HTTP detail — is interpolated into the message).

Notes:
- The GUI thread never stats files or touches the network here: status probes and the
  download run on worker threads; `poll` only drains a channel and reads a snapshot. That is why
  `reusable_bytes` runs beside the status probe and arrives with its answer.
- Bundle aggregation (`aggregate_bundle`): a status worker failure wins, then "not probed yet"
  (unknown / checking), then "all installed", then `Partial` (the bytes of every partial spec)
  over `Missing`; the bytes to download are `remaining_bytes` of the specs not installed. A spec that
  two bundles share (Surya detection: Surya OCR and the Surya text detector) has ONE probed
  state, so both bundles agree.
- Every finished download that did not install the bundle (cancel, failure) re-probes its
  specs, so the panel shows the real disk state (`Partial` / `Missing`) and its button; the
  outcome text is kept as a `DownloadNotice`. A spec finished before the failure is reported
  `Installed` right away.
- Dropping the controller leaves a running job alone: the job belongs to the service and goes
  on across tab rebuilds and launcher <-> studio switches; the next controller finds it through
  the service and inherits the service's last notices. After a crash the
  next controller's first probe finds the staged bytes and reports `Partial`, whose status line
  says part of the model is on disk, next to the "download the rest" button: the on-disk staging
  is the durable record.
- The worker bodies are injected as plain function pointers (`Jobs`, `Adoption`,
  `AccessCheck`, through a private `JobService` per test controller) so the state machine is
  unit-tested with fakes and no filesystem or network; the store revision is injected too, so a
  bump elsewhere in a test process cannot re-probe a fake.
- An access check thread is detached like a job thread; its answer carries the token
  fingerprint it ran under and is dropped when the token changed meanwhile.
- The once-per-process adoption record (`AUTO_ADOPT_ATTEMPTED`, spec ids) is the one piece of
  process-global state here: a tab rebuild creates a new controller, and re-hashing ~16 GB on
  every rebuild after a refused adoption is exactly what it prevents. Tests inject their own.
*/

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};

use crate::display::format_bytes;
pub use crate::jobs::JobKind;
use crate::jobs::{FinishedJob, JobInfo, JobPhase, JobProgress, JobService, JobTarget, RunningJob, StartError};
use ms_config as config;
use ms_sysprobe::ai_models::external::{
    ExternalDownloadPhase, ExternalDownloadProgress, ExternalModelError, ExternalModelSpec, ExternalModelStatus, VerifyReport,
    adopt_external_model, download_external_model, external_model_status, unmarked_files_present, verify_external_model,
};
use ms_sysprobe::ai_models::external_catalog::all_specs;
use ms_sysprobe::ai_models::hf_access::{HfAccess, hf_repo_access};
use ms_sysprobe::ai_models::seed::reusable_bytes;
use ms_sysprobe::ai_models::store_revision;
use ms_thread as thread;
use web_time::{Duration, Instant};

/// How long an `Unreachable` access answer is shown before the shown repository is asked
/// again (a job's end asks at once). Long enough that a panel left open on a dead network
/// sends one small request a minute, never one per frame.
const UNREACHABLE_RECHECK: Duration = Duration::from_secs(60);

/// What a panel knows about one external model spec, or — aggregated — one bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcrModelDownloadState {
    /// Never probed in this session.
    Unknown,
    /// A status probe is queued or running on the worker.
    Checking,
    /// Nothing usable is installed for this spec.
    Missing,
    /// Part of this spec is on disk (`bytes_present` bytes): an unfinished (cancelled, failed
    /// or interrupted) download, or some files found without any completion marker; a
    /// download keeps what hashes to its pin and fetches only the rest.
    Partial { bytes_present: u64 },
    /// Completely downloaded and verified (completion marker matches).
    Installed,
    /// A download of this spec (bundle) is running; the last progress report, over the whole
    /// bundle being downloaded.
    Downloading(ExternalDownloadProgress),
    /// A verify of this spec (bundle) is running; the last progress report, over the whole
    /// bundle being verified.
    Verifying(ExternalDownloadProgress),
    /// The status worker is gone, so the state cannot be probed; the localized reason.
    Unavailable(String),
}

/// Outcome of the last finished job of one bundle, shown next to the (re-probed) state: a
/// download that did not install it (until the next job of that bundle starts or the bundle
/// is found installed), or any verify (until the next job of that bundle starts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadNotice {
    /// The user cancelled the download; the staged bytes are kept for a resume.
    Cancelled,
    /// The download or the verify failed; the localized reason.
    Failed(String),
    /// A verify found every file present and matching its pin.
    VerifyIntact,
    /// A verify found `files` files damaged (deleted) or missing; a download repairs them.
    VerifyRemoved { files: usize },
    /// The user cancelled the verify; damaged files found before that are already deleted.
    VerifyCancelled,
    /// An automatic adoption found the catalog file `file` on disk with another size or
    /// content; nothing was deleted, and a download fetches only the differing files.
    AdoptMismatch { file: &'static str },
    /// An automatic adoption failed for another reason; the localized reason.
    AdoptFailed(String),
    /// The user cancelled an automatic adoption (it is not retried automatically in this
    /// process; a download keeps the matching files).
    AdoptCancelled,
    /// The download stopped because the gated Hugging Face repository `repo_id` refused access
    /// (`access` is never `Granted`); nothing of that repository was transferred.
    Access {
        /// The refusing repository, `owner/name`.
        repo_id: &'static str,
        /// Why it refused.
        access: HfAccess,
    },
}

impl DownloadNotice {
    /// Whether this notice reports a verify (kept even while the bundle reads installed).
    #[must_use]
    pub fn is_verify(&self) -> bool {
        match self {
            Self::VerifyIntact | Self::VerifyRemoved { .. } | Self::VerifyCancelled => true,
            Self::Cancelled
            | Self::Failed(_)
            | Self::AdoptMismatch { .. }
            | Self::AdoptFailed(_)
            | Self::AdoptCancelled
            | Self::Access { .. } => false,
        }
    }
}

/// The access state of one gated Hugging Face repository that a bundle still needs (one of its
/// specs is probed and not installed); see [`OcrModelPanelSnapshot::access`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoAccessLine {
    /// The repository, `owner/name`.
    pub repo_id: &'static str,
    /// The answer of the last access check made with the current token, or `None` while that
    /// check is queued or running.
    pub access: Option<HfAccess>,
}

/// A job on ANOTHER target that currently blocks downloading the shown bundle (at most one job
/// runs at a time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherDownload {
    /// The specs of that job; empty for a main-repository entry.
    pub specs: Vec<&'static ExternalModelSpec>,
    /// The user-facing name of its target.
    pub name: String,
    /// What that job does.
    pub kind: JobKind,
    /// Its last progress report.
    pub progress: JobProgress,
}

/// What a panel's download block shows for one bundle in one frame; built by
/// [`OcrModelDownloadController::panel_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcrModelPanelSnapshot {
    /// [`bundle_key`] of the bundle this snapshot describes; the panel draws it only for that
    /// bundle, so a snapshot taken before an engine / variant / language switch in the same
    /// frame is not shown for the newly selected models.
    pub bundle_key: String,
    /// The aggregated install / download state of the bundle.
    pub state: OcrModelDownloadState,
    /// Bytes a download would transfer: the totals of the bundle's specs not installed, minus
    /// what a `Partial` probe found already on disk (see `aggregate_bundle`).
    pub missing_bytes: u64,
    /// The outcome of its last unsuccessful download, if any (never while installed).
    pub notice: Option<DownloadNotice>,
    /// Another target's running job, which disables this bundle's download button; a delete of
    /// this very bundle shows here too (it has no state of its own).
    pub other_download: Option<OtherDownload>,
    /// The gated Hugging Face repositories of the bundle's specs that are probed and not
    /// installed, once each in bundle order, with their access state (granted ones included;
    /// the panel draws only the others). Empty while this bundle's own job runs.
    pub access: Vec<RepoAccessLine>,
}

/// Stable key of a download bundle: its spec ids in order, joined with `+`. A one-spec
/// bundle's key is the spec id itself.
#[must_use]
pub fn bundle_key(specs: &[&'static ExternalModelSpec]) -> String {
    specs.iter().map(|spec| spec.id).collect::<Vec<_>>().join("+")
}

/// Whether two bundles hold the same specs in the same order (what [`bundle_key`] would say,
/// without allocating the keys).
fn same_bundle(left: &[&'static ExternalModelSpec], right: &[&'static ExternalModelSpec]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(a, b)| a.id == b.id)
}

/// Blocking stat-only status probe of one spec (worker thread only).
pub type StatusProbe = fn(&'static ExternalModelSpec) -> ExternalModelStatus;
/// Blocking download of one spec with a cancel flag and a per-chunk progress callback
/// (worker thread only).
pub type DownloadJob =
    fn(&'static ExternalModelSpec, &AtomicBool, &mut dyn FnMut(&ExternalDownloadProgress)) -> Result<PathBuf, ExternalModelError>;

/// Blocking verify of one spec with a cancel flag and a per-read progress callback (worker
/// thread only).
pub type VerifyJob =
    fn(&'static ExternalModelSpec, &AtomicBool, &mut dyn FnMut(&ExternalDownloadProgress)) -> Result<VerifyReport, ExternalModelError>;

/// Blocking read of the model store's revision; lock-free, called on the GUI thread per `poll`.
pub(crate) type RevisionReader = fn() -> u64;

/// Blocking stat-only "present but unmarked" probe of one spec (worker thread only).
pub(crate) type UnmarkedProbe = fn(&'static ExternalModelSpec) -> bool;
/// Blocking adoption of one spec with a cancel flag and a per-read progress callback (worker
/// thread only); never downloads, never deletes.
pub(crate) type AdoptJob = DownloadJob;

/// The worker bodies. Production uses the real `ms_sysprobe` functions under
/// `ms_config::side_models_dir()`; tests (also the tab's) inject fakes.
#[derive(Clone, Copy)]
pub struct Jobs {
    pub status: StatusProbe,
    pub download: DownloadJob,
    pub verify: VerifyJob,
}

/// The worker bodies of automatic adoption for a test controller: the probe the status worker
/// runs for every spec that reads `Missing`, and the job that adopts one spec.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy)]
pub struct Adoption {
    pub(crate) unmarked: UnmarkedProbe,
    pub(crate) adopt: AdoptJob,
}

/// Blocking access check of one gated Hugging Face repository (`owner/name`) with the current
/// token and a cancel flag (a download's own flag; a never-set one for the controller's own
/// checks) (worker thread only).
pub(crate) type AccessProbe = fn(&str, &AtomicBool) -> HfAccess;
/// Non-blocking read of the current Hugging Face token (empty = none); called on the GUI
/// thread once per `poll`, so it must be a cache read.
pub(crate) type TokenReader = fn() -> String;

/// Blocking stat-only read of the bytes of one spec a catalog twin on disk will provide (worker
/// thread only); see `ms_sysprobe::ai_models::seed::reusable_bytes`.
pub(crate) type ReusableProbe = fn(&'static ExternalModelSpec) -> u64;

/// The access-check seam: the probe the controller runs on a worker for a gated repository a
/// shown bundle still needs (and the download thread runs before any transfer), the token
/// reader whose change invalidates every answer, and the probe that tells which bytes travel at
/// all: only those need a repository's answer.
#[derive(Clone, Copy)]
pub struct AccessCheck {
    pub(crate) probe: AccessProbe,
    pub(crate) token: TokenReader,
    pub(crate) reusable: ReusableProbe,
}

/// A fingerprint of a token value, so the controller can tell a token change without keeping
/// a second copy of the secret (the value only ever lives in `ms_sysprobe::hf_token`'s cache).
pub(crate) fn token_fingerprint(token: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    // `DefaultHasher::new()` uses fixed keys: equal tokens always give equal fingerprints
    // within the process, which is all the comparison needs.
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    token.hash(&mut hasher);
    hasher.finish()
}

/// What the controller knows about one gated repository under the current token.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RepoAccessState {
    /// A check is running on a worker.
    Checking,
    /// The answer of the finished check, and when it arrived (an `Unreachable` one expires,
    /// see [`UNREACHABLE_RECHECK`]).
    Known { access: HfAccess, at: Instant },
}

impl RepoAccessState {
    /// Whether this is an `Unreachable` answer (never kept for good).
    fn is_unreachable(&self) -> bool {
        matches!(self, Self::Known { access: HfAccess::Unreachable { .. }, .. })
    }
}

/// Spec ids an automatic adoption was started for in this process (D9: at most once each,
/// whatever its outcome); see the file header for why this is process-global.
static AUTO_ADOPT_ATTEMPTED: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

/// The real worker bodies of a job service.
pub(crate) fn real_jobs() -> Jobs {
    Jobs { status: real_status_probe, download: real_download_job, verify: real_verify_job }
}

/// The real access-check seam.
pub(crate) fn real_access_check() -> AccessCheck {
    AccessCheck { probe: real_access_probe, token: real_token_reader, reusable: real_reusable_probe }
}

/// Production status probe: resolves the `side_models` root on the worker (path
/// resolution may stat program markers) and stats the spec there.
fn real_status_probe(spec: &'static ExternalModelSpec) -> ExternalModelStatus {
    external_model_status(&config::side_models_dir(), spec)
}

/// Production reuse probe under `ms_config::side_models_dir()`, against the whole catalog.
fn real_reusable_probe(spec: &'static ExternalModelSpec) -> u64 {
    reusable_bytes(&config::side_models_dir(), spec, &all_specs())
}

/// Production download job under `ms_config::side_models_dir()`.
fn real_download_job(
    spec: &'static ExternalModelSpec,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<PathBuf, ExternalModelError> {
    download_external_model(&config::side_models_dir(), spec, cancel, progress)
}

/// Production "present but unmarked" probe under `ms_config::side_models_dir()`.
fn real_unmarked_probe(spec: &'static ExternalModelSpec) -> bool {
    unmarked_files_present(&config::side_models_dir(), spec)
}

/// Production adoption job under `ms_config::side_models_dir()`.
pub(crate) fn real_adopt_job(
    spec: &'static ExternalModelSpec,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<PathBuf, ExternalModelError> {
    adopt_external_model(&config::side_models_dir(), spec, cancel, progress)
}

/// Production access check: `ms_sysprobe`'s Hub probe with the cached token.
fn real_access_probe(repo_id: &str, cancel: &AtomicBool) -> HfAccess {
    hf_repo_access(repo_id, cancel)
}

/// Production token reader: the cached Hugging Face token (never the OS secret store).
fn real_token_reader() -> String {
    ms_sysprobe::hf_token::hf_token()
}

/// Production verify job under `ms_config::side_models_dir()`.
fn real_verify_job(
    spec: &'static ExternalModelSpec,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&ExternalDownloadProgress),
) -> Result<VerifyReport, ExternalModelError> {
    verify_external_model(&config::side_models_dir(), spec, cancel, progress)
}

/// Events the status worker and the access checks send back to the controller.
enum WorkerEvent {
    /// A probe answer; `adoptable` is the "present but unmarked" probe, run only for `Missing`,
    /// `reusable` the bytes a catalog twin will provide, read for any spec not installed.
    Status { spec_id: &'static str, status: ExternalModelStatus, adoptable: bool, reusable: u64 },
    /// The controller's access check of `repo_id`, started under the token with fingerprint
    /// `token`, answered `access`.
    Access { repo_id: &'static str, token: u64, access: HfAccess },
}

/// This viewer's picture of the service's running job, refreshed by `poll`.
struct ActiveDownload {
    job: Arc<JobInfo>,
    /// User-facing name of its target, kept so a per-frame snapshot need not rebuild it.
    name: String,
    /// The last progress applied by `poll` (the initial estimate until the first report).
    reported: JobProgress,
    /// `reported` in the shape the per-spec state carries; meaningful for a pinned job only.
    latest: ExternalDownloadProgress,
}

impl ActiveDownload {
    /// Whether this job owns the state of spec `spec_id` while it runs. A delete owns none: it
    /// has no state of its own, and probes go on.
    fn owns(&self, spec_id: &str) -> bool {
        self.job.kind != JobKind::Delete && self.job.target.specs().iter().any(|spec| spec.id == spec_id)
    }

    /// Whether this job is the bundle `key`'s own, shown as its state.
    fn owns_bundle(&self, key: &str) -> bool {
        self.job.kind != JobKind::Delete && self.job.key == key
    }

    /// The state the running job gives every spec it owns.
    fn state(&self) -> OcrModelDownloadState {
        match self.job.kind {
            JobKind::Download => OcrModelDownloadState::Downloading(self.latest),
            // An adoption hashes files like a verify; its progress phase says `Adopting`. A
            // delete never gets here (`owns`).
            JobKind::Verify | JobKind::Adopt | JobKind::Delete => OcrModelDownloadState::Verifying(self.latest),
        }
    }
}

/// `progress` in the per-spec shape. A pinned job's path is always borrowed from the catalog and
/// its sizes known, so the fallbacks are never shown (a main-repository job owns no spec state).
fn external_progress(progress: &JobProgress) -> ExternalDownloadProgress {
    let phase = match progress.phase {
        JobPhase::Downloading => ExternalDownloadPhase::Downloading,
        JobPhase::Adopting => ExternalDownloadPhase::Adopting,
        JobPhase::Verifying | JobPhase::WaitingForOtherDownload => ExternalDownloadPhase::Verifying,
        JobPhase::Retrying { attempt, max_attempts, delay_secs } => ExternalDownloadPhase::Retrying { attempt, max_attempts, delay_secs },
    };
    ExternalDownloadProgress {
        file_index: progress.file_index,
        file_count: progress.file_count,
        file_path: match progress.file_path {
            Cow::Borrowed(path) => path,
            Cow::Owned(_) => "",
        },
        phase,
        file_done: progress.file_done,
        file_total: progress.file_total.unwrap_or(0),
        total_done: progress.total_done,
        total_bytes: progress.total_bytes.unwrap_or(0),
    }
}

/// Status + download controller for the external models (GUI-side handle).
///
/// Every method is cheap and non-blocking; the work runs on a status worker thread and on the
/// job service's thread. Call [`Self::poll`] once per frame and repaint while
/// [`Self::is_active`].
pub struct OcrModelDownloadController {
    /// The service every job goes through ([`JobService::global`] in production).
    service: &'static JobService,
    /// `seq` of the last finished job applied here.
    last_seen_seq: u64,
    /// Reads the store revision ([`store_revision::current`] in production).
    revision: RevisionReader,
    /// The revision `states` were last refreshed for.
    last_revision: u64,
    /// Every spec this controller was asked about, for a re-probe on a revision move.
    known: HashMap<&'static str, &'static ExternalModelSpec>,
    /// Spec ids whose last probe read `Missing` with every file present but unmarked.
    adoptable: HashSet<&'static str>,
    /// Bundles registered for the automatic-adoption check, decided once all their specs
    /// are probed (see `start_auto_adoption`).
    adopt_watch: Vec<Vec<&'static ExternalModelSpec>>,
    /// Bundles already decided, so the per-frame [`Self::probe_unknown`] does not register them
    /// again. A bundle leaves this list when a status answer arrives for one of its specs or
    /// [`Self::request_bundle_status`] re-asks it (its disk state may have changed).
    adopt_decided: Vec<Vec<&'static ExternalModelSpec>>,
    /// The once-per-process adoption record ([`AUTO_ADOPT_ATTEMPTED`] in production).
    auto_adopt_attempted: &'static Mutex<BTreeSet<&'static str>>,
    /// The access-check seam (production: the Hub probe and the cached token).
    access_check: AccessCheck,
    /// Access per gated repository id under the token with fingerprint `access_token`;
    /// cleared when the token changes, so every shown repository is checked again.
    access: HashMap<&'static str, RepoAccessState>,
    /// Fingerprint of the token the `access` answers belong to.
    access_token: u64,
    /// Access checks started and not answered yet (drives `is_active`).
    pending_access: usize,
    /// Age after which an `Unreachable` answer is asked again ([`UNREACHABLE_RECHECK`];
    /// tests shorten it).
    unreachable_recheck: Duration,
    /// Probed state per spec id (never `Downloading`: the running job owns that). An entry
    /// also marks a spec as known here: finishes of foreign jobs only touch known specs.
    states: HashMap<&'static str, OcrModelDownloadState>,
    /// Bytes a catalog twin will provide, per spec id, from the last status answer (absent: none).
    reusable: HashMap<&'static str, u64>,
    /// Outcome of the last unsuccessful download per bundle key (see [`DownloadNotice`]), seeded
    /// from the service so a job's end reaches a screen created after it.
    notices: HashMap<String, DownloadNotice>,
    /// Probes for the status worker; dropping it ends the worker once it is waiting.
    status_tx: Sender<&'static ExternalModelSpec>,
    /// Set when the controller goes: the worker skips what is still queued (see [`Drop`]).
    status_stop: Arc<AtomicBool>,
    evt_tx: Sender<WorkerEvent>,
    evt_rx: Receiver<WorkerEvent>,
    /// Status probes sent and not answered yet (drives `is_active`).
    pending_probes: usize,
    /// The running job as of the last `poll` or own start.
    download: Option<ActiveDownload>,
}

impl std::fmt::Debug for OcrModelDownloadController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OcrModelDownloadController")
            .field("states", &self.states)
            .field("pending_probes", &self.pending_probes)
            .field("access", &self.access)
            .field("running", &self.download.as_ref().map(|active| active.job.key.as_str()))
            .finish_non_exhaustive()
    }
}

impl Default for OcrModelDownloadController {
    fn default() -> Self {
        Self::new()
    }
}

impl OcrModelDownloadController {
    /// Creates the controller and its status worker over the real `ms_sysprobe` probes and the
    /// process's job service, with automatic adoption recorded process-wide. A job already
    /// running is picked up by the first [`Self::poll`].
    #[must_use]
    pub fn new() -> Self {
        Self::over_service(JobService::global(), real_status_probe, real_unmarked_probe, real_access_check(), &AUTO_ADOPT_ATTEMPTED, store_revision::current)
    }

    /// Creates the controller over the given worker bodies, with automatic adoption disabled
    /// (nothing is ever adoptable) and every repository granted without a token; for the tests
    /// of the download / verify state machine. It gets a job service of its own.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_jobs(jobs: Jobs) -> Self {
        Self::with_parts(jobs, fakes::NO_ADOPTION, fakes::GRANTED_ACCESS, Box::leak(Box::new(Mutex::new(BTreeSet::new()))))
    }

    /// Creates the controller over the given worker bodies, adoption bodies, access-check seam
    /// and adoption record, on a job service of its own and a store revision that never moves.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_parts(
        jobs: Jobs,
        adoption: Adoption,
        access_check: AccessCheck,
        auto_adopt_attempted: &'static Mutex<BTreeSet<&'static str>>,
    ) -> Self {
        let service = JobService::leaked(crate::jobs::JobBodies::fake(jobs, adoption.adopt, access_check));
        Self::over_service(service, jobs.status, adoption.unmarked, access_check, auto_adopt_attempted, fakes::fixed_revision)
    }

    /// Creates a viewer of `service`.
    pub(crate) fn over_service(
        service: &'static JobService,
        status: StatusProbe,
        unmarked: UnmarkedProbe,
        access_check: AccessCheck,
        auto_adopt_attempted: &'static Mutex<BTreeSet<&'static str>>,
        revision: RevisionReader,
    ) -> Self {
        let (status_tx, status_rx) = mpsc::channel::<&'static ExternalModelSpec>();
        let (evt_tx, evt_rx) = mpsc::channel::<WorkerEvent>();
        let worker_tx = evt_tx.clone();
        let status_stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&status_stop);
        // Detached: the worker holds only what it owns, and ends by itself (see `Drop`).
        let reusable = access_check.reusable;
        drop(thread::spawn(move || status_worker_loop(&status_rx, &worker_tx, &worker_stop, StatusProbes { status, unmarked, reusable })));
        let access_token = token_fingerprint(&(access_check.token)());
        Self {
            service,
            last_seen_seq: service.snapshot().last_finished_seq,
            revision,
            last_revision: revision(),
            known: HashMap::new(),
            adoptable: HashSet::new(),
            adopt_watch: Vec::new(),
            adopt_decided: Vec::new(),
            auto_adopt_attempted,
            access_check,
            access: HashMap::new(),
            access_token,
            pending_access: 0,
            unreachable_recheck: UNREACHABLE_RECHECK,
            states: HashMap::new(),
            reusable: HashMap::new(),
            notices: service.notices_for(access_token),
            status_tx,
            status_stop,
            evt_tx,
            evt_rx,
            pending_probes: 0,
            download: None,
        }
    }

    /// Queues a stat-only status probe of `spec` on the worker; the state becomes
    /// `Checking` until [`Self::poll`] receives the answer. A no-op while `spec` is being
    /// downloaded (the download owns its state then).
    pub fn request_status(&mut self, spec: &'static ExternalModelSpec) {
        if self.download.as_ref().is_some_and(|active| active.owns(spec.id)) {
            return;
        }
        if self.send_probe(spec) {
            self.states.insert(spec.id, OcrModelDownloadState::Checking);
        }
    }

    /// Sends one probe to the status worker; `false` (and an `Unavailable` state) when it is gone.
    fn send_probe(&mut self, spec: &'static ExternalModelSpec) -> bool {
        self.known.insert(spec.id, spec);
        if self.status_tx.send(spec).is_err() {
            ms_log::runtime_log::log_error(format!("[ocr-model] status worker is gone; cannot probe '{}'", spec.id));
            self.states.insert(spec.id, OcrModelDownloadState::Unavailable(t!("translation.ocr.worker_unavailable_error").to_string()));
            return false;
        }
        self.pending_probes = self.pending_probes.saturating_add(1);
        true
    }

    /// [`Self::request_status`] for every spec of a bundle; also registers the bundle for
    /// the automatic-adoption check again, even when it was decided before (see
    /// [`Self::probe_unknown`]).
    pub fn request_bundle_status(&mut self, specs: &[&'static ExternalModelSpec]) {
        for spec in specs {
            self.request_status(spec);
        }
        self.adopt_decided.retain(|decided| !same_bundle(decided, specs));
        self.watch_for_adoption(specs);
    }

    /// Starts an access check on a worker for every gated Hugging Face repository that a spec
    /// of `specs` downloads from while it is probed `Missing` / `Partial`, unless that
    /// repository already has an answer (or a running check) under the current token; an
    /// `Unreachable` answer counts only while younger than `unreachable_recheck`. A spec of the
    /// running job is skipped (the job checks its repositories itself), an installed spec is
    /// never checked. Allocates nothing when there is nothing to start, so the per-frame
    /// [`Self::probe_unknown`] calls it.
    fn check_access(&mut self, specs: &[&'static ExternalModelSpec]) {
        for spec in specs {
            let Some(repo_id) = spec.gated_repo() else { continue };
            let needs_download = self.has_bytes_to_transfer(spec);
            let answered = match self.access.get(repo_id) {
                None => false,
                Some(RepoAccessState::Checking) => true,
                Some(RepoAccessState::Known { access: HfAccess::Unreachable { .. }, at }) => at.elapsed() < self.unreachable_recheck,
                Some(RepoAccessState::Known { .. }) => true,
            };
            if !needs_download || answered || self.download.as_ref().is_some_and(|active| active.owns(spec.id)) {
                continue;
            }
            self.start_access_check(repo_id);
        }
    }

    /// Drops every `Unreachable` answer, so the shown repositories are asked again at once
    /// (called when a job ends: the network may be back, and the job's own answer is no
    /// fresher than a new check).
    fn forget_unreachable_answers(&mut self) {
        self.access.retain(|_repo_id, state| !state.is_unreachable());
    }

    /// Runs the access check of `repo_id` on a new, detached thread (a short request: at most
    /// the probe's own small retry budget) and marks the repository `Checking`.
    fn start_access_check(&mut self, repo_id: &'static str) {
        let probe = self.access_check.probe;
        let token = self.access_token;
        let evt_tx = self.evt_tx.clone();
        // The handle is dropped on purpose: like a download thread, the check is detached and
        // a controller dropped meanwhile simply never reads its answer.
        drop(thread::spawn(move || {
            // The controller's own check is short and has no Cancel button of its own.
            let access = probe(repo_id, &AtomicBool::new(false));
            if evt_tx.send(WorkerEvent::Access { repo_id, token, access }).is_err() {
                ms_log::runtime_log::log_info(format!("[ocr-model] access check of '{repo_id}' answered after its controller was dropped"));
            }
        }));
        self.access.insert(repo_id, RepoAccessState::Checking);
        self.pending_access = self.pending_access.saturating_add(1);
    }

    /// Re-reads the token; when it changed, drops every access answer so the shown
    /// repositories are checked again with the new one, and every `DownloadNotice::Access`
    /// (a refusal of the old token must not hide the new answer). Returns `true` when it
    /// changed.
    fn sync_access_token(&mut self) -> bool {
        let token = token_fingerprint(&(self.access_check.token)());
        if token == self.access_token {
            return false;
        }
        ms_log::runtime_log::log_info("[ocr-model] Hugging Face token changed: repository access is checked again");
        self.access_token = token;
        self.access.clear();
        self.notices.retain(|_key, notice| !matches!(notice, DownloadNotice::Access { .. }));
        true
    }

    /// Probes the specs of a bundle that were never probed in this session (opening a panel
    /// on, or switching to, a model), and registers the bundle for the automatic-adoption
    /// check: once every spec of it is probed, a [`Self::poll`] adopts the specs that read
    /// `Missing` with all files present but unmarked, unless this process already tried. Also
    /// starts the access check of every gated repository the bundle still needs (once per
    /// repository and token, see `check_access`).
    ///
    /// Meant to be called every frame: when every spec is probed and the bundle is watched or
    /// already decided, it allocates nothing and sends nothing.
    pub fn probe_unknown(&mut self, specs: &[&'static ExternalModelSpec]) {
        for spec in specs {
            // `request_status` itself skips a spec the running job owns.
            if matches!(self.states.get(spec.id), None | Some(OcrModelDownloadState::Unknown)) {
                self.request_status(spec);
            }
        }
        self.watch_for_adoption(specs);
        self.check_access(specs);
    }

    /// Registers a non-empty bundle for the automatic-adoption check unless it is watched or
    /// already decided (callers may call this every frame; the comparison allocates nothing).
    fn watch_for_adoption(&mut self, specs: &[&'static ExternalModelSpec]) {
        if specs.is_empty()
            || self.adopt_watch.iter().any(|watched| same_bundle(watched, specs))
            || self.adopt_decided.iter().any(|decided| same_bundle(decided, specs))
        {
            return;
        }
        self.adopt_watch.push(specs.to_vec());
    }

    /// The kind of the process's one running job as of the last [`Self::poll`], or `None` when
    /// no job runs.
    #[must_use]
    pub fn running_job(&self) -> Option<JobKind> {
        self.download.as_ref().map(|active| active.job.kind)
    }

    /// [`Self::running_job`], only while that job works on a spec of `bundle`: a job of another
    /// model (a large download from the Settings pane, say) answers `None`. An adoption counts by
    /// the specs it really hashes. Engines that close a control over their OWN job read this.
    #[must_use]
    pub fn running_job_on(&self, bundle: &[&'static ExternalModelSpec]) -> Option<JobKind> {
        let active = self.download.as_ref()?;
        active.job.target.specs().iter().any(|spec| bundle.iter().any(|own| own.id == spec.id)).then_some(active.job.kind)
    }

    /// Starts downloading (or resuming) the bundle `specs` on the job service and clears its
    /// notice. The job probes each spec first and downloads the ones not installed, in
    /// order, reporting one progress over all of them; it stops at the first failure. At most
    /// one job runs in the process: while one runs this is refused (the panel
    /// disables the button and names the running job, see
    /// [`OcrModelPanelSnapshot::other_download`]; a start that lost the race to a job this
    /// controller has not seen yet leaves the refusal as a notice, so it is never silent). An
    /// empty bundle is refused with a log line.
    pub fn start_download(&mut self, specs: &[&'static ExternalModelSpec]) {
        // The job re-checks access under the token of this moment; answers of an older token
        // are dropped first so the job's answers are the ones kept.
        self.sync_access_token();
        self.start_job(JobKind::Download, specs);
    }

    /// Starts verifying the bundle `specs` on the job service (hashing every file of every spec
    /// against its pin; damaged files and the markers of every spec sharing them are
    /// deleted) and clears its notice. Refused like [`Self::start_download`]. When it ends, the
    /// bundle and every known spec it invalidated are re-probed and a verify notice is left.
    pub fn start_verify(&mut self, specs: &[&'static ExternalModelSpec]) {
        self.start_job(JobKind::Verify, specs);
    }

    /// Starts `kind` on the bundle `specs`.
    fn start_job(&mut self, kind: JobKind, specs: &[&'static ExternalModelSpec]) {
        let key = bundle_key(specs);
        // The view still shows a job (its end may not be polled yet): the block offers no start
        // then, and that job's finish must be applied before the next job takes over the view.
        if let Some(active) = &self.download {
            ms_log::runtime_log::log_info(format!("[ocr-model] {kind:?} of '{key}' refused: '{}' is shown as running", active.job.key));
            return;
        }
        match self.service.start_keyed(kind, key.clone(), JobTarget::Pinned(specs.to_vec())) {
            Ok(job) => {
                self.notices.remove(&key);
                for spec in specs {
                    self.known.insert(spec.id, spec);
                    self.states.entry(spec.id).or_insert(OcrModelDownloadState::Unknown);
                }
                self.track_running(job);
            }
            Err(StartError::Empty) => {}
            Err(err) => {
                self.notices.insert(key, DownloadNotice::Failed(err.user_message()));
            }
        }
    }

    /// Makes `job` the running job of this view, from the initial estimate of its kind.
    fn track_running(&mut self, job: Arc<JobInfo>) {
        let specs = job.target.specs();
        let latest = match job.kind {
            JobKind::Download => initial_progress(specs, &self.states),
            JobKind::Verify | JobKind::Delete => verify_initial_progress(specs),
            JobKind::Adopt => adopt_initial_progress(specs),
        };
        let name = job.target.display_name();
        self.download = Some(ActiveDownload { job, name, reported: JobProgress::from(&latest), latest });
    }

    /// Asks the running job (if any, and unless it is a delete) to stop at its next chunk; once
    /// it ends the bundle gets a cancelled notice and is re-probed. Any controller may
    /// cancel a job, not only the one that started it.
    pub fn cancel(&self) {
        if let Some(active) = &self.download {
            self.service.cancel_job(active.job.seq);
        }
    }

    /// Applies worker events, the service's finished jobs and running job, and a store revision
    /// move. Returns `true` when any state changed (the caller may repaint).
    pub fn poll(&mut self) -> bool {
        let mut changed = self.sync_access_token();
        loop {
            match self.evt_rx.try_recv() {
                Ok(WorkerEvent::Status { spec_id, status, adoptable, reusable }) => {
                    self.pending_probes = self.pending_probes.saturating_sub(1);
                    // A probe answered after a download started describes the old disk
                    // state; the download owns the state until it finishes.
                    // A fresh answer may change what is adoptable: the bundles holding this spec
                    // are decided again the next time they are watched.
                    self.adopt_decided.retain(|decided| !decided.iter().any(|spec| spec.id == spec_id));
                    if !self.download.as_ref().is_some_and(|active| active.owns(spec_id)) {
                        changed |= self.set_state(spec_id, state_from_status(status));
                        changed |= self.reusable.insert(spec_id, reusable).unwrap_or(0) != reusable;
                        if adoptable {
                            self.adoptable.insert(spec_id);
                        } else {
                            self.adoptable.remove(spec_id);
                        }
                    }
                }
                Ok(WorkerEvent::Access { repo_id, token, access }) => {
                    self.pending_access = self.pending_access.saturating_sub(1);
                    // An answer made with an older token describes that token: dropped (the
                    // repository is checked again with the current one).
                    if token == self.access_token {
                        self.access.insert(repo_id, RepoAccessState::Known { access, at: Instant::now() });
                        changed = true;
                    }
                }
                Err(TryRecvError::Empty) => break,
                // Impossible while `self.evt_tx` is alive; kept exhaustive.
                Err(TryRecvError::Disconnected) => break,
            }
        }
        let (running, finished) = self.service.poll_since(self.last_seen_seq);
        for job in finished {
            changed = true;
            self.apply_finished(job);
        }
        changed |= self.apply_running(running);
        changed |= self.sync_store_revision();
        changed |= self.start_auto_adoption();
        changed
    }

    /// Applies one finished job, whoever started it.
    fn apply_finished(&mut self, job: FinishedJob) {
        self.last_seen_seq = job.seq;
        if self.download.as_ref().is_some_and(|active| active.job.seq <= job.seq) {
            self.download = None;
        }
        // The job's answers are the repositories' current ones, while its token is current; an
        // `Unreachable` one is then dropped with the others: the network may be back.
        if job.token == self.access_token {
            for (repo_id, access) in job.access {
                self.access.insert(repo_id, RepoAccessState::Known { access, at: Instant::now() });
            }
        }
        self.forget_unreachable_answers();
        for spec_id in job.installed {
            self.set_state(spec_id, OcrModelDownloadState::Installed);
        }
        let specs = job.target.specs();
        // A bundle this controller never showed stays unprobed until it is shown.
        let shown = specs.iter().any(|spec| self.states.contains_key(spec.id));
        let completed = job.notice.is_none() && matches!(job.kind, JobKind::Download | JobKind::Adopt);
        match job.notice {
            Some(notice) => {
                self.notices.insert(job.key, notice);
            }
            None => {
                self.notices.remove(&job.key);
            }
        }
        if completed {
            for spec in specs {
                self.adoptable.remove(spec.id);
                self.states.insert(spec.id, OcrModelDownloadState::Installed);
            }
        } else if shown {
            // The panel must show the real disk state (`Partial` after a cancel, usually) and
            // the button of THAT state: the same caption the "not downloaded" errors name.
            self.request_bundle_status(specs);
        }
        // A verify may have deleted files and markers: every known spec sharing a deleted file
        // (e.g. other EasyOCR scripts) reads its real state again.
        let others: Vec<&'static ExternalModelSpec> = all_specs()
            .into_iter()
            .filter(|spec| job.invalidated.contains(&spec.id) && !specs.iter().any(|own| own.id == spec.id) && self.states.contains_key(spec.id))
            .collect();
        self.request_bundle_status(&others);
    }

    /// Mirrors the service's running job (one read with the finishes just applied, so it is
    /// never one of them). Returns `true` when what is shown changed.
    fn apply_running(&mut self, running: Option<RunningJob>) -> bool {
        let Some(running) = running else {
            return self.download.take().is_some();
        };
        let mut changed = false;
        for spec_id in running.installed.iter().copied() {
            changed |= self.set_state(spec_id, OcrModelDownloadState::Installed);
        }
        if self.download.as_ref().is_none_or(|active| active.job.seq != running.job.seq) {
            // A job another controller started clears this bundle's old notice just the same.
            self.notices.remove(&running.job.key);
            self.track_running(running.job);
            changed = true;
        }
        if let (Some(active), Some(progress)) = (&mut self.download, running.progress)
            && progress != active.reported
        {
            active.latest = external_progress(&progress);
            active.reported = progress;
            changed = true;
        }
        changed
    }

    /// On a store revision move, probes every known spec the running job does not own again; the
    /// old state stands until each answer arrives. Returns `true` when the revision moved.
    fn sync_store_revision(&mut self) -> bool {
        let revision = (self.revision)();
        if revision == self.last_revision {
            return false;
        }
        self.last_revision = revision;
        let specs: Vec<&'static ExternalModelSpec> = self.known.values().copied().collect();
        for spec in specs {
            if !self.download.as_ref().is_some_and(|active| active.owns(spec.id)) {
                self.send_probe(spec);
            }
        }
        true
    }

    /// Decides the watched bundles whose specs are all probed: starts ONE automatic adoption
    /// of the first bundle with adoptable specs (probed `Missing`, files present but unmarked,
    /// never tried in this process) and moves every decided bundle to `adopt_decided`. Waits
    /// while any job runs: an adoption that loses the slot to a job this view has not seen yet is
    /// watched again and unrecorded, so it runs later. Returns `true` when an adoption started.
    fn start_auto_adoption(&mut self) -> bool {
        if self.download.is_some() || self.adopt_watch.is_empty() {
            return false;
        }
        // Copied out of `self` so the guard does not borrow it; held only for this in-memory
        // pass (no I/O, no thread start under it).
        let record = self.auto_adopt_attempted;
        // A poisoned record only means a panic while inserting ids; its set is intact.
        let mut attempted = match record.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut chosen: Option<(Vec<&'static ExternalModelSpec>, Vec<&'static ExternalModelSpec>)> = None;
        let mut undecided = Vec::new();
        for bundle in std::mem::take(&mut self.adopt_watch) {
            let probed = bundle.iter().all(|spec| {
                !matches!(self.states.get(spec.id), None | Some(OcrModelDownloadState::Unknown | OcrModelDownloadState::Checking))
            });
            if !probed || chosen.is_some() {
                undecided.push(bundle);
                continue;
            }
            let candidates: Vec<&'static ExternalModelSpec> = bundle
                .iter()
                .copied()
                .filter(|spec| {
                    self.adoptable.contains(spec.id)
                        && self.states.get(spec.id) == Some(&OcrModelDownloadState::Missing)
                        && !attempted.contains(spec.id)
                })
                .collect();
            if !candidates.is_empty() {
                chosen = Some((bundle.clone(), candidates));
            }
            self.adopt_decided.push(bundle);
        }
        self.adopt_watch = undecided;
        let Some((bundle, specs)) = chosen else { return false };
        // Recorded before the start, so a second controller cannot pick the same specs meanwhile;
        // a refused start takes the record back.
        attempted.extend(specs.iter().map(|spec| spec.id));
        drop(attempted);
        let key = bundle_key(&bundle);
        ms_log::runtime_log::log_info(format!(
            "[ocr-model] automatic adoption of '{key}': {:?} (files present without markers; hashing, no download)",
            specs.iter().map(|spec| spec.id).collect::<Vec<_>>()
        ));
        match self.service.start_keyed(JobKind::Adopt, key.clone(), JobTarget::Pinned(specs.clone())) {
            Ok(job) => {
                self.notices.remove(&key);
                self.track_running(job);
                true
            }
            Err(StartError::Busy { .. }) => {
                // A poisoned record only means a panic while inserting ids; its set is intact.
                let mut attempted = match record.lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                for spec in &specs {
                    attempted.remove(spec.id);
                }
                drop(attempted);
                self.adopt_decided.retain(|decided| !same_bundle(decided, &bundle));
                self.adopt_watch.push(bundle);
                false
            }
            Err(err) => {
                ms_log::runtime_log::log_error(format!("[ocr-model] automatic adoption of '{key}' could not start: {err:?}"));
                false
            }
        }
    }

    /// The state of the spec with id `spec_id`: `Downloading` / `Verifying` while a running
    /// job's bundle contains it, else the probed state (`Unknown` when never probed).
    #[must_use]
    pub fn state_for(&self, spec_id: &str) -> OcrModelDownloadState {
        if let Some(active) = self.download.as_ref().filter(|active| active.owns(spec_id)) {
            return active.state();
        }
        self.states.get(spec_id).cloned().unwrap_or(OcrModelDownloadState::Unknown)
    }

    /// Everything a panel's download block shows for the bundle `specs` this frame: its
    /// aggregated state and missing bytes, its last unsuccessful download outcome and the
    /// other bundle's download that blocks it.
    #[must_use]
    pub fn panel_snapshot(&self, specs: &[&'static ExternalModelSpec]) -> OcrModelPanelSnapshot {
        let key = bundle_key(specs);
        let probed: Vec<(&ExternalModelSpec, OcrModelDownloadState)> = specs
            .iter()
            .map(|spec| (*spec, self.states.get(spec.id).cloned().unwrap_or(OcrModelDownloadState::Unknown)))
            .collect();
        let (aggregated, missing_bytes) = aggregate_bundle(&probed, &self.reusable);
        let (state, other_download) = match &self.download {
            Some(active) if active.owns_bundle(&key) => (active.state(), None),
            Some(active) => (
                aggregated,
                Some(OtherDownload { specs: active.job.target.specs().to_vec(), name: active.name.clone(), kind: active.job.kind, progress: active.reported.clone() }),
            ),
            None => (aggregated, None),
        };
        // A download notice goes stale once the bundle reads installed; a verify notice is
        // the answer to "are the installed files intact" and stays.
        let notice =
            self.notices.get(&key).filter(|notice| notice.is_verify() || state != OcrModelDownloadState::Installed).cloned();
        let own_job_runs = self.download.as_ref().is_some_and(|active| active.owns_bundle(&key));
        let access = if own_job_runs { Vec::new() } else { self.access_lines(specs) };
        OcrModelPanelSnapshot { bundle_key: key, state, missing_bytes, notice, other_download, access }
    }

    /// Whether `spec` was probed `Missing` / `Partial` and a download of it would transfer bytes.
    fn has_bytes_to_transfer(&self, spec: &ExternalModelSpec) -> bool {
        self.states.get(spec.id).is_some_and(|state| {
            matches!(state, OcrModelDownloadState::Missing | OcrModelDownloadState::Partial { .. }) && remaining_bytes(spec, state, self.reusable.get(spec.id).copied().unwrap_or(0)) > 0
        })
    }

    /// The access lines of `specs`: each gated repository of a spec probed `Missing` /
    /// `Partial` with bytes left to transfer, once, in bundle order, with its answer under the current token (`None`
    /// while unchecked or checking).
    fn access_lines(&self, specs: &[&'static ExternalModelSpec]) -> Vec<RepoAccessLine> {
        let mut lines: Vec<RepoAccessLine> = Vec::new();
        for spec in specs {
            let Some(repo_id) = spec.gated_repo() else { continue };
            let needs_download = self.has_bytes_to_transfer(spec);
            if !needs_download || lines.iter().any(|line| line.repo_id == repo_id) {
                continue;
            }
            let access = match self.access.get(repo_id) {
                Some(RepoAccessState::Known { access, .. }) => Some(access.clone()),
                Some(RepoAccessState::Checking) | None => None,
            };
            lines.push(RepoAccessLine { repo_id, access });
        }
        lines
    }

    /// `true` while a job runs, a status probe or an access check is unanswered: the GUI
    /// keeps repainting so `poll` sees the result.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.download.is_some() || self.pending_probes > 0 || self.pending_access > 0
    }

    fn set_state(&mut self, spec_id: &'static str, state: OcrModelDownloadState) -> bool {
        if self.states.get(spec_id) == Some(&state) {
            return false;
        }
        self.states.insert(spec_id, state);
        true
    }
}

impl Drop for OcrModelDownloadController {
    /// Tells the status worker to stop and never waits for it: the controller lives on the GUI
    /// thread, and a probe in flight can hang on a slow or disconnected disk. Whatever is queued is
    /// skipped, and the worker ends after the probe it is in, holding only its own state. A running
    /// job belongs to the service and goes on.
    fn drop(&mut self) {
        self.status_stop.store(true, Ordering::Relaxed);
    }
}

/// What the status worker runs per spec.
#[derive(Clone, Copy)]
struct StatusProbes {
    status: StatusProbe,
    unmarked: UnmarkedProbe,
    reusable: ReusableProbe,
}

/// Status worker: answers probes in order until `stop` is set or the controller is gone; a `Missing`
/// answer also runs the stat-only `unmarked` probe (adoption candidate), any answer but `Installed`
/// the stat-only `reusable` one. `stop` is read before every probe, so a queue of probes cannot
/// outlive the controller.
fn status_worker_loop(specs: &Receiver<&'static ExternalModelSpec>, events: &Sender<WorkerEvent>, stop: &AtomicBool, probes: StatusProbes) {
    while let Ok(spec) = specs.recv() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let status = (probes.status)(spec);
        let adoptable = status == ExternalModelStatus::Missing && (probes.unmarked)(spec);
        let reusable = if status == ExternalModelStatus::Installed { 0 } else { (probes.reusable)(spec) };
        if events.send(WorkerEvent::Status { spec_id: spec.id, status, adoptable, reusable }).is_err() {
            break;
        }
    }
}

/// The body of the download thread: probes every spec of the bundle, checks access to every
/// gated repository the specs not installed download from, a spec with no byte left to transfer
/// excepted (each once, through `access.probe` with
/// `cancel`; `access_seen` is told every answer; only a definite refusal stops the job, an
/// `Unreachable` answer lets the transfer decide), then downloads those specs in order and maps each
/// spec's progress onto the bundle (file index and byte counters continue across specs; the
/// totals are those of the specs downloaded). `installed` is told about every spec that
/// finished. Stops at the first error, and before the next spec once `cancel` is set.
/// Blocking: the download thread only.
///
/// # Errors
/// `AccessDenied` for the first definitely refusing repository, before any download call; the
/// first spec's `ExternalModelError`; `Cancelled` when `cancel` was set between steps (an
/// access check included).
pub(crate) fn run_bundle_download(
    jobs: Jobs,
    access: AccessCheck,
    specs: &[&'static ExternalModelSpec],
    cancel: &AtomicBool,
    report: &mut dyn FnMut(&ExternalDownloadProgress),
    installed: &mut dyn FnMut(&'static ExternalModelSpec),
    access_seen: &mut dyn FnMut(&'static str, &HfAccess),
) -> Result<(), ExternalModelError> {
    let probed: Vec<(&'static ExternalModelSpec, ExternalModelStatus)> =
        specs.iter().map(|spec| (*spec, (jobs.status)(spec))).filter(|(_spec, status)| *status != ExternalModelStatus::Installed).collect();
    // A seeded spec is gated only where it really fetches: `download_external_model`'s preflight
    // answers for itself, but a refusal here would end the job before that.
    let travels = |spec: &'static ExternalModelSpec, status: ExternalModelStatus| remaining_bytes(spec, &state_from_status(status), (access.reusable)(spec)) > 0;
    // Access first, for the whole bundle: a refusal must end the job before ANY transfer, not
    // after an open repository's spec already downloaded gigabytes.
    let mut checked: Vec<&'static str> = Vec::new();
    for repo_id in probed.iter().filter(|(spec, status)| travels(spec, *status)).filter_map(|(spec, _status)| spec.gated_repo()) {
        if checked.contains(&repo_id) {
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(ExternalModelError::Cancelled);
        }
        checked.push(repo_id);
        let answer = (access.probe)(repo_id, cancel);
        if cancel.load(Ordering::Relaxed) {
            return Err(ExternalModelError::Cancelled);
        }
        access_seen(repo_id, &answer);
        if answer.refuses_download() {
            return Err(ExternalModelError::AccessDenied { repo_id, access: answer });
        }
        if let HfAccess::Unreachable { detail } = &answer {
            ms_log::runtime_log::log_warn(format!(
                "[ocr-model] access check of '{repo_id}' failed, downloading anyway (the transfer reports a real refusal): {detail}"
            ));
        }
    }
    let pending: Vec<&'static ExternalModelSpec> = probed.iter().map(|(spec, _status)| *spec).collect();
    let file_count = pending.iter().map(|spec| spec.files.len()).sum::<usize>();
    let total_bytes = pending.iter().fold(0_u64, |total, spec| total.saturating_add(spec.total_bytes()));
    let mut files_before = 0_usize;
    let mut bytes_before = 0_u64;
    for spec in pending {
        if cancel.load(Ordering::Relaxed) {
            return Err(ExternalModelError::Cancelled);
        }
        let mut forward =
            |progress: &ExternalDownloadProgress| report(&bundle_progress(progress, files_before, file_count, bytes_before, total_bytes));
        (jobs.download)(spec, cancel, &mut forward)?;
        installed(spec);
        files_before = files_before.saturating_add(spec.files.len());
        bytes_before = bytes_before.saturating_add(spec.total_bytes());
    }
    Ok(())
}

/// The body of the verify thread: verifies EVERY spec of the bundle in order (installed or
/// not), mapping each spec's progress onto the bundle like a download; `invalidated`
/// collects the ids of every spec whose marker a verify deleted. Stops at the first error,
/// and before the next spec once `cancel` is set. Blocking: the verify thread only.
///
/// # Errors
/// The first spec's `ExternalModelError`; `Cancelled` when `cancel` was set between specs.
pub(crate) fn run_bundle_verify(
    jobs: Jobs,
    specs: &[&'static ExternalModelSpec],
    cancel: &AtomicBool,
    report: &mut dyn FnMut(&ExternalDownloadProgress),
    invalidated: &mut Vec<&'static str>,
) -> Result<usize, ExternalModelError> {
    let file_count = specs.iter().map(|spec| spec.files.len()).sum::<usize>();
    let total_bytes = specs.iter().fold(0_u64, |total, spec| total.saturating_add(spec.total_bytes()));
    let mut files_before = 0_usize;
    let mut bytes_before = 0_u64;
    let mut damaged = 0_usize;
    for spec in specs {
        if cancel.load(Ordering::Relaxed) {
            return Err(ExternalModelError::Cancelled);
        }
        let mut forward =
            |progress: &ExternalDownloadProgress| report(&bundle_progress(progress, files_before, file_count, bytes_before, total_bytes));
        let verified = (jobs.verify)(spec, cancel, &mut forward)?;
        damaged = damaged.saturating_add(verified.removed.len()).saturating_add(verified.missing.len());
        for id in verified.invalidated {
            if !invalidated.contains(&id) {
                invalidated.push(id);
            }
        }
        files_before = files_before.saturating_add(spec.files.len());
        bytes_before = bytes_before.saturating_add(spec.total_bytes());
    }
    Ok(damaged)
}

/// The body of the adoption thread: adopts every spec of `specs` in order, mapping each
/// spec's progress onto the whole list like a download; `installed` is told about every spec
/// adopted. A refused spec does not stop the others (each is independent and nothing is
/// deleted); a cancel stops at once. Blocking: the adoption thread only.
///
/// # Errors
/// `Cancelled` when cancelled; otherwise the first spec's `ExternalModelError`.
pub(crate) fn run_bundle_adopt(
    adopt: AdoptJob,
    specs: &[&'static ExternalModelSpec],
    cancel: &AtomicBool,
    report: &mut dyn FnMut(&ExternalDownloadProgress),
    installed: &mut dyn FnMut(&'static ExternalModelSpec),
) -> Result<(), ExternalModelError> {
    let file_count = specs.iter().map(|spec| spec.files.len()).sum::<usize>();
    let total_bytes = specs.iter().fold(0_u64, |total, spec| total.saturating_add(spec.total_bytes()));
    let mut files_before = 0_usize;
    let mut bytes_before = 0_u64;
    let mut first_error = None;
    for spec in specs {
        if cancel.load(Ordering::Relaxed) {
            return Err(ExternalModelError::Cancelled);
        }
        let mut forward =
            |progress: &ExternalDownloadProgress| report(&bundle_progress(progress, files_before, file_count, bytes_before, total_bytes));
        match adopt(spec, cancel, &mut forward) {
            Ok(_dir) => installed(spec),
            Err(ExternalModelError::Cancelled) => return Err(ExternalModelError::Cancelled),
            Err(err) => {
                ms_log::runtime_log::log_warn(format!("[ocr-model] adoption of '{}' refused: {err}", spec.id));
                first_error.get_or_insert(err);
            }
        }
        files_before = files_before.saturating_add(spec.files.len());
        bytes_before = bytes_before.saturating_add(spec.total_bytes());
    }
    first_error.map_or(Ok(()), Err)
}

/// One spec's progress report mapped onto its bundle: the file index and byte counters
/// continue after the `files_before` / `bytes_before` of the earlier specs, the totals are the
/// bundle's.
fn bundle_progress(
    progress: &ExternalDownloadProgress,
    files_before: usize,
    file_count: usize,
    bytes_before: u64,
    total_bytes: u64,
) -> ExternalDownloadProgress {
    ExternalDownloadProgress {
        file_index: files_before.saturating_add(progress.file_index),
        file_count,
        total_done: bytes_before.saturating_add(progress.total_done),
        total_bytes,
        ..*progress
    }
}

/// The progress shown between the click and the first report of the verify thread: every
/// spec of the bundle, from the first file of the first one.
fn verify_initial_progress(specs: &[&'static ExternalModelSpec]) -> ExternalDownloadProgress {
    let first = specs.first().and_then(|spec| spec.files.first());
    ExternalDownloadProgress {
        file_index: 0,
        file_count: specs.iter().map(|spec| spec.files.len()).sum(),
        file_path: first.map_or("", |file| file.path),
        phase: ExternalDownloadPhase::Verifying,
        file_done: 0,
        file_total: first.map_or(0, |file| file.download_size()),
        total_done: 0,
        total_bytes: specs.iter().fold(0_u64, |total, spec| total.saturating_add(spec.total_bytes())),
    }
}

/// The progress shown between the start and the first report of the adoption thread: the
/// verify estimate over `specs`, in phase `Adopting`.
fn adopt_initial_progress(specs: &[&'static ExternalModelSpec]) -> ExternalDownloadProgress {
    ExternalDownloadProgress { phase: ExternalDownloadPhase::Adopting, ..verify_initial_progress(specs) }
}

/// The progress shown between the click and the first report of the download thread: the
/// bundle's specs not known to be installed, from the first file of the first of them.
fn initial_progress(
    specs: &[&'static ExternalModelSpec],
    states: &HashMap<&'static str, OcrModelDownloadState>,
) -> ExternalDownloadProgress {
    let pending: Vec<&'static ExternalModelSpec> =
        specs.iter().copied().filter(|spec| states.get(spec.id) != Some(&OcrModelDownloadState::Installed)).collect();
    let first = pending.first().and_then(|spec| spec.files.first());
    ExternalDownloadProgress {
        file_index: 0,
        file_count: pending.iter().map(|spec| spec.files.len()).sum(),
        file_path: first.map_or("", |file| file.path),
        phase: ExternalDownloadPhase::Verifying,
        file_done: 0,
        file_total: first.map_or(0, |file| file.download_size()),
        total_done: 0,
        total_bytes: pending.iter().fold(0_u64, |total, spec| total.saturating_add(spec.total_bytes())),
    }
}

/// Maps a stat-only probe answer to the panel state.
fn state_from_status(status: ExternalModelStatus) -> OcrModelDownloadState {
    match status {
        ExternalModelStatus::Installed => OcrModelDownloadState::Installed,
        ExternalModelStatus::Partial { bytes_present } => OcrModelDownloadState::Partial { bytes_present },
        ExternalModelStatus::Missing => OcrModelDownloadState::Missing,
    }
}

/// The bytes a download of `spec`, last seen in `state`, would transfer: nothing when installed,
/// else its total minus the `bytes_present` of a `Partial` probe and the `reusable` bytes a
/// catalog twin will provide, floor 0 (an estimate — the download hashes what is present and may
/// fetch a file again).
fn remaining_bytes(spec: &ExternalModelSpec, state: &OcrModelDownloadState, reusable: u64) -> u64 {
    let not_transferred = match state {
        OcrModelDownloadState::Installed => return 0,
        OcrModelDownloadState::Partial { bytes_present } => *bytes_present,
        OcrModelDownloadState::Unknown
        | OcrModelDownloadState::Checking
        | OcrModelDownloadState::Missing
        | OcrModelDownloadState::Downloading(_)
        | OcrModelDownloadState::Verifying(_)
        | OcrModelDownloadState::Unavailable(_) => 0,
    };
    spec.total_bytes().saturating_sub(not_transferred).saturating_sub(reusable)
}

/// Aggregates the per-spec states of a bundle into the bundle's state and the bytes a
/// download would transfer, the sum of [`remaining_bytes`] with `reusable` read by spec id.
/// Priority: the first
/// `Unavailable` reason, a `Downloading` / `Verifying` report, `Unknown`, `Checking`; then `Installed`
/// when every spec is; then `Partial` with the bytes of every partial spec; else `Missing`.
/// An empty bundle is `Installed` with nothing to download.
fn aggregate_bundle(entries: &[(&ExternalModelSpec, OcrModelDownloadState)], reusable: &HashMap<&'static str, u64>) -> (OcrModelDownloadState, u64) {
    let missing_bytes = entries.iter().fold(0_u64, |total, (spec, state)| total.saturating_add(remaining_bytes(spec, state, reusable.get(spec.id).copied().unwrap_or(0))));
    let states = || entries.iter().map(|(_, state)| state);
    if let Some(reason) =
        states().find_map(|state| if let OcrModelDownloadState::Unavailable(reason) = state { Some(reason.clone()) } else { None })
    {
        return (OcrModelDownloadState::Unavailable(reason), missing_bytes);
    }
    // Stored probe states are never a running job's; kept for completeness of the rule.
    if let Some(running) = states().find(|state| matches!(state, OcrModelDownloadState::Downloading(_) | OcrModelDownloadState::Verifying(_))) {
        return (running.clone(), missing_bytes);
    }
    let state = if states().any(|state| *state == OcrModelDownloadState::Unknown) {
        OcrModelDownloadState::Unknown
    } else if states().any(|state| *state == OcrModelDownloadState::Checking) {
        OcrModelDownloadState::Checking
    } else if states().all(|state| *state == OcrModelDownloadState::Installed) {
        OcrModelDownloadState::Installed
    } else {
        let partial_bytes = states().fold(None::<u64>, |sum, state| {
            if let OcrModelDownloadState::Partial { bytes_present } = state {
                Some(sum.unwrap_or(0).saturating_add(*bytes_present))
            } else {
                sum
            }
        });
        partial_bytes.map_or(OcrModelDownloadState::Missing, |bytes_present| OcrModelDownloadState::Partial { bytes_present })
    };
    (state, missing_bytes)
}

/// The notice a finished download leaves: `None` on success (the bundle is installed), a
/// user cancel is `Cancelled` (not a failure), a refused gated repository is `Access`,
/// anything else is `Failed` with the localized reason.
pub(crate) fn notice_from_download_result(result: Result<(), ExternalModelError>) -> Option<DownloadNotice> {
    match result {
        Ok(()) => None,
        Err(ExternalModelError::Cancelled) => Some(DownloadNotice::Cancelled),
        Err(ExternalModelError::AccessDenied { repo_id, access }) => Some(DownloadNotice::Access { repo_id, access }),
        Err(err) => Some(DownloadNotice::Failed(external_error_message(&err))),
    }
}

/// The notice a finished verify leaves: `Ok` carries the damaged / missing file count.
pub(crate) fn notice_from_verify_result(result: Result<usize, ExternalModelError>) -> DownloadNotice {
    match result {
        Ok(0) => DownloadNotice::VerifyIntact,
        Ok(files) => DownloadNotice::VerifyRemoved { files },
        Err(ExternalModelError::Cancelled) => DownloadNotice::VerifyCancelled,
        Err(err) => DownloadNotice::Failed(external_error_message(&err)),
    }
}

/// The notice a finished automatic adoption leaves: `None` when every spec was adopted.
pub(crate) fn notice_from_adopt_result(result: Result<(), ExternalModelError>) -> Option<DownloadNotice> {
    match result {
        Ok(()) => None,
        Err(ExternalModelError::Cancelled) => Some(DownloadNotice::AdoptCancelled),
        Err(ExternalModelError::HashMismatch { file, .. } | ExternalModelError::SizeMismatch { file, .. }) => Some(DownloadNotice::AdoptMismatch { file }),
        Err(err) => Some(DownloadNotice::AdoptFailed(external_error_message(&err))),
    }
}

/// The i18n key that explains `err` to the user. Pure, so the mapping is testable.
fn external_error_key(err: &ExternalModelError) -> &'static str {
    match err {
        ExternalModelError::NotDownloaded { .. } => "translation.ocr_model.not_downloaded_status",
        ExternalModelError::Busy { .. } => "translation.ocr_model.busy_error",
        ExternalModelError::Cancelled => "translation.ocr_model.cancelled_status",
        ExternalModelError::Io { .. } => "translation.ocr_model.io_error",
        ExternalModelError::Http { .. } => "translation.ocr_model.http_error",
        ExternalModelError::SizeMismatch { .. } => "translation.ocr_model.size_mismatch_error",
        ExternalModelError::HashMismatch { .. } => "translation.ocr_model.hash_mismatch_error",
        ExternalModelError::InvalidSpec(_) => "translation.ocr_model.invalid_spec_error",
        ExternalModelError::Unsupported => "translation.ocr_model.unsupported_error",
        // `Granted` never travels in a refusal; should it, the neutral "could not be checked"
        // text is the least wrong one (the next download checks again).
        ExternalModelError::AccessDenied { access, .. } => access_status_key(access).unwrap_or("translation.ocr_model.access_unreachable_status"),
    }
}

/// The i18n key (taking `{repo}`) that explains a refused access state, `None` for `Granted`
/// (nothing to explain). Shared by the panel's access lines and the error mapping.
#[must_use]
pub fn access_status_key(access: &HfAccess) -> Option<&'static str> {
    match access {
        HfAccess::Granted => None,
        HfAccess::NoToken => Some("translation.ocr_model.access_no_token_status"),
        HfAccess::TokenRejected => Some("translation.ocr_model.access_token_rejected_status"),
        HfAccess::TermsNotAccepted => Some("translation.ocr_model.access_terms_status"),
        HfAccess::RepoNotFound => Some("translation.ocr_model.access_not_found_status"),
        HfAccess::Unreachable { .. } => Some("translation.ocr_model.access_unreachable_status"),
    }
}

/// Localized user-facing text for an external-model error. Only language-neutral facts
/// (a local path, a pinned file name) are substituted; the English diagnostic parts (the
/// `Display`, the OS error text, the HTTP detail, the spec detail) are never shown — the
/// download thread logs the full `Display` with the bundle key when the download ends.
pub(crate) fn external_error_message(err: &ExternalModelError) -> String {
    // The key is chosen at runtime by `external_error_key` (one owner of the mapping), so
    // the runtime-key pair `resolve_key` + `interpolate` replaces the literal-only `tf!`.
    let template = ms_i18n::resolve_key(external_error_key(err));
    match err {
        ExternalModelError::NotDownloaded { .. }
        | ExternalModelError::Busy { .. }
        | ExternalModelError::Cancelled
        | ExternalModelError::InvalidSpec(_)
        | ExternalModelError::Unsupported => template.to_string(),
        ExternalModelError::Io { path, .. } => ms_i18n::interpolate(template, &[("path", &path.display())]),
        ExternalModelError::Http { file, .. }
        | ExternalModelError::SizeMismatch { file, .. }
        | ExternalModelError::HashMismatch { file, .. } => ms_i18n::interpolate(template, &[("file", file)]),
        // The repository id is a language-neutral identifier; the `Unreachable` detail is
        // English diagnostic text and stays in the log.
        ExternalModelError::AccessDenied { repo_id, .. } => ms_i18n::interpolate(template, &[("repo", repo_id)]),
    }
}

/// Caption of the "Download (size)" button for `missing_bytes` to transfer.
pub fn download_button_label(missing_bytes: u64) -> String {
    tf!("translation.ocr_model.download_button", size = format_bytes(missing_bytes))
}

/// Caption of the "Download the rest (size)" button of a partly present bundle, with
/// `missing_bytes` still to transfer.
pub fn resume_button_label(missing_bytes: u64) -> String {
    tf!("translation.ocr_model.download_rest_button", size = format_bytes(missing_bytes))
}

/// The caption of the download button a panel shows for `snapshot`, or `None` when its state
/// offers no download button. The ONE owner of this decision: the download block draws
/// exactly this caption, and the "model is not downloaded" errors name it (through
/// [`download_label_for_statuses`], the same aggregation over the probe answers).
#[must_use]
pub fn offered_download_label(snapshot: &OcrModelPanelSnapshot) -> Option<String> {
    offered_label(&snapshot.state, snapshot.missing_bytes)
}

/// [`offered_download_label`] over an aggregated state and its missing bytes.
fn offered_label(state: &OcrModelDownloadState, missing_bytes: u64) -> Option<String> {
    match state {
        OcrModelDownloadState::Missing => Some(download_button_label(missing_bytes)),
        OcrModelDownloadState::Partial { .. } => Some(resume_button_label(missing_bytes)),
        OcrModelDownloadState::Unknown
        | OcrModelDownloadState::Checking
        | OcrModelDownloadState::Installed
        | OcrModelDownloadState::Downloading(_)
        | OcrModelDownloadState::Verifying(_)
        | OcrModelDownloadState::Unavailable(_) => None,
    }
}

/// The download caption a panel shows for a bundle whose specs got these stat-only probe
/// answers (see [`offered_download_label`]); an all-`Installed` answer, which offers no
/// button, falls back to the plain "Download (size of the whole bundle)" caption so a caller
/// always has a button to name. Callers name it in their "not downloaded" errors. Probe answers
/// carry no reuse figure, so the size in this caption ignores catalog twins: it may read above the
/// panel's; the button it names is the same one.
#[must_use]
pub fn download_label_for_statuses(statuses: &[(&ExternalModelSpec, ExternalModelStatus)]) -> String {
    let entries: Vec<(&ExternalModelSpec, OcrModelDownloadState)> =
        statuses.iter().map(|(spec, status)| (*spec, state_from_status(*status))).collect();
    let (state, missing_bytes) = aggregate_bundle(&entries, &HashMap::new());
    offered_label(&state, missing_bytes).unwrap_or_else(|| {
        download_button_label(statuses.iter().fold(0_u64, |total, (spec, _)| total.saturating_add(spec.total_bytes())))
    })
}

/// Fake worker bodies for the controller's state machine, shared with the tab's tests (no
/// filesystem, no network).
#[cfg(any(test, feature = "test-support"))]
pub mod fakes {
    use super::{
        AccessCheck, Adoption, ExternalDownloadProgress, ExternalModelError, ExternalModelSpec, ExternalModelStatus, HashMap, HfAccess,
        VerifyReport, adopt_initial_progress, initial_progress, verify_initial_progress,
    };
    use ms_sysprobe::ai_models::external::{DirLayout, ExternalFile, ExternalSource};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    static FAKE_FILES: [ExternalFile; 2] = [ExternalFile::direct("a.bin", 100, "00"), ExternalFile::direct("b.bin", 50, "00")];
    static THIRD_FILES: [ExternalFile; 1] = [ExternalFile::direct("c.bin", 30, "00")];
    /// A two-file spec that exists only in tests.
    pub static FAKE_SPEC: ExternalModelSpec = ExternalModelSpec {
        id: "fake_model",
        source: ExternalSource::HuggingFace { repo_id: "owner/name", revision: "0", gated: false },
        dir: "Fake",
        layout: DirLayout::Exclusive,
        files: &FAKE_FILES,
    };
    /// A second spec, to exercise "another model is downloading" and bundles.
    pub static OTHER_SPEC: ExternalModelSpec = ExternalModelSpec {
        id: "other_model",
        source: ExternalSource::HuggingFace { repo_id: "owner/other", revision: "0", gated: false },
        dir: "Other",
        layout: DirLayout::Exclusive,
        files: &FAKE_FILES,
    };
    /// A one-file spec with its own size, so bundle sums are distinguishable.
    pub static THIRD_SPEC: ExternalModelSpec = ExternalModelSpec {
        id: "third_model",
        source: ExternalSource::Url { base_url: "https://example.invalid/third" },
        dir: "Third",
        layout: DirLayout::Exclusive,
        files: &THIRD_FILES,
    };

    /// Bytes the `partial_probe` reports.
    pub const PARTIAL_BYTES: u64 = 42;

    pub fn missing_probe(_spec: &'static ExternalModelSpec) -> ExternalModelStatus {
        ExternalModelStatus::Missing
    }

    pub fn partial_probe(_spec: &'static ExternalModelSpec) -> ExternalModelStatus {
        ExternalModelStatus::Partial { bytes_present: PARTIAL_BYTES }
    }

    pub fn installed_probe(_spec: &'static ExternalModelSpec) -> ExternalModelStatus {
        ExternalModelStatus::Installed
    }

    /// `OTHER_SPEC` is installed, everything else is missing.
    pub fn other_installed_probe(spec: &'static ExternalModelSpec) -> ExternalModelStatus {
        if spec.id == OTHER_SPEC.id { ExternalModelStatus::Installed } else { ExternalModelStatus::Missing }
    }

    pub fn ok_download(
        spec: &'static ExternalModelSpec,
        _cancel: &AtomicBool,
        progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        let mut report = initial_progress(&[spec], &HashMap::new());
        report.total_done = 120;
        progress(&report);
        Ok(PathBuf::from("unused"))
    }

    /// Reports the spec's last file as complete (spec-local counters), then succeeds.
    pub fn complete_download(
        spec: &'static ExternalModelSpec,
        _cancel: &AtomicBool,
        progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        let mut report = initial_progress(&[spec], &HashMap::new());
        report.file_index = spec.files.len().saturating_sub(1);
        report.total_done = spec.total_bytes();
        progress(&report);
        Ok(PathBuf::from("unused"))
    }

    /// Reports 7 bytes, then runs until cancelled (10 s safety deadline).
    pub fn waits_for_cancel(
        spec: &'static ExternalModelSpec,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        let mut report = initial_progress(&[spec], &HashMap::new());
        report.total_done = 7;
        progress(&report);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cancel.load(Ordering::Relaxed) {
            if Instant::now() > deadline {
                return Err(ExternalModelError::Http { file: "a.bin", detail: "test timeout".to_owned() });
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Err(ExternalModelError::Cancelled)
    }

    pub fn hash_failure(
        _spec: &'static ExternalModelSpec,
        _cancel: &AtomicBool,
        _progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        Err(ExternalModelError::HashMismatch { file: "a.bin", expected: "00", actual: "11".to_owned() })
    }

    pub fn busy_failure(
        spec: &'static ExternalModelSpec,
        _cancel: &AtomicBool,
        _progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        Err(ExternalModelError::Busy { id: spec.id })
    }

    /// Every file of the spec verifies.
    pub fn intact_verify(
        spec: &'static ExternalModelSpec,
        _cancel: &AtomicBool,
        progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<VerifyReport, ExternalModelError> {
        progress(&verify_initial_progress(&[spec]));
        Ok(VerifyReport { verified: spec.files.iter().map(|file| file.path).collect(), ..VerifyReport::default() })
    }

    /// The spec's first file was damaged (deleted); its marker and `OTHER_SPEC`'s (sharing the
    /// file) were invalidated.
    pub fn damaged_verify(
        spec: &'static ExternalModelSpec,
        _cancel: &AtomicBool,
        _progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<VerifyReport, ExternalModelError> {
        Ok(VerifyReport {
            verified: Vec::new(),
            missing: Vec::new(),
            removed: spec.files.iter().take(1).map(|file| file.path).collect(),
            invalidated: vec![spec.id, OTHER_SPEC.id],
        })
    }

    /// Reports 7 bytes, then runs until cancelled (10 s safety deadline).
    pub fn verify_waits_for_cancel(
        spec: &'static ExternalModelSpec,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<VerifyReport, ExternalModelError> {
        let mut report = verify_initial_progress(&[spec]);
        report.total_done = 7;
        progress(&report);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cancel.load(Ordering::Relaxed) {
            if Instant::now() > deadline {
                return Err(ExternalModelError::InvalidSpec("test timeout".to_owned()));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Err(ExternalModelError::Cancelled)
    }

    /// A store revision that never moves.
    pub fn fixed_revision() -> u64 {
        0
    }

    /// Every repository granted, no token stored: access checks never refuse.
    pub const GRANTED_ACCESS: AccessCheck = AccessCheck { probe: always_granted, token: no_token, reusable: nothing_reusable };

    /// No catalog twin on disk.
    pub fn nothing_reusable(_spec: &'static ExternalModelSpec) -> u64 {
        0
    }

    pub fn always_granted(_repo_id: &str, _cancel: &AtomicBool) -> HfAccess {
        HfAccess::Granted
    }

    pub fn no_token() -> String {
        String::new()
    }

    /// Automatic adoption off: nothing is ever "present but unmarked".
    pub const NO_ADOPTION: Adoption = Adoption { unmarked: never_unmarked, adopt: adoption_disabled };

    pub fn never_unmarked(_spec: &'static ExternalModelSpec) -> bool {
        false
    }

    pub fn always_unmarked(_spec: &'static ExternalModelSpec) -> bool {
        true
    }

    /// The adoption body of [`NO_ADOPTION`]; unreachable while `never_unmarked` answers.
    fn adoption_disabled(
        _spec: &'static ExternalModelSpec,
        _cancel: &AtomicBool,
        _progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        Err(ExternalModelError::InvalidSpec("adoption is disabled in this test".to_owned()))
    }

    /// Reports the spec as fully hashed (phase `Adopting`), then succeeds.
    pub fn ok_adopt(
        spec: &'static ExternalModelSpec,
        _cancel: &AtomicBool,
        progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        let mut report = adopt_initial_progress(&[spec]);
        report.total_done = spec.total_bytes();
        progress(&report);
        Ok(PathBuf::from("unused"))
    }

    /// `THIRD_SPEC`'s file differs from its pin; every other spec adopts.
    pub fn third_mismatches_adopt(
        spec: &'static ExternalModelSpec,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        if spec.id == THIRD_SPEC.id {
            return Err(ExternalModelError::HashMismatch { file: "c.bin", expected: "00", actual: "11".to_owned() });
        }
        ok_adopt(spec, cancel, progress)
    }

    /// Reports 7 bytes in phase `Adopting`, then runs until cancelled (10 s safety deadline).
    pub fn adopt_waits_for_cancel(
        spec: &'static ExternalModelSpec,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        let mut report = adopt_initial_progress(&[spec]);
        report.total_done = 7;
        progress(&report);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cancel.load(Ordering::Relaxed) {
            if Instant::now() > deadline {
                return Err(ExternalModelError::InvalidSpec("test timeout".to_owned()));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Err(ExternalModelError::Cancelled)
    }

    /// Fails `THIRD_SPEC`, succeeds for every other spec.
    pub fn third_fails(
        spec: &'static ExternalModelSpec,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        if spec.id == THIRD_SPEC.id { hash_failure(spec, cancel, progress) } else { complete_download(spec, cancel, progress) }
    }
}

#[cfg(test)]
mod tests {
    use super::fakes::{
        FAKE_SPEC, GRANTED_ACCESS, OTHER_SPEC, PARTIAL_BYTES, THIRD_SPEC, adopt_waits_for_cancel, always_unmarked,
        busy_failure, complete_download, damaged_verify, hash_failure, installed_probe, intact_verify, missing_probe, ok_adopt,
        ok_download, other_installed_probe, partial_probe, third_fails, third_mismatches_adopt, verify_waits_for_cancel,
        waits_for_cancel,
    };
    use super::*;
    use ms_sysprobe::ai_models::external::ExternalSource;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    const FAKE: &[&ExternalModelSpec] = &[&FAKE_SPEC];
    const OTHER: &[&ExternalModelSpec] = &[&OTHER_SPEC];
    const BUNDLE: &[&ExternalModelSpec] = &[&FAKE_SPEC, &THIRD_SPEC];

    /// Polls until `done` holds or a generous deadline passes (worker threads are real).
    fn poll_until(controller: &mut OcrModelDownloadController, done: impl Fn(&OcrModelDownloadController) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(controller) {
            assert!(Instant::now() < deadline, "controller did not settle: {controller:?}");
            controller.poll();
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn missing(spec: &'static ExternalModelSpec) -> (&'static ExternalModelSpec, OcrModelDownloadState) {
        (spec, OcrModelDownloadState::Missing)
    }

    #[test]
    fn bundle_key_joins_the_spec_ids_and_a_single_spec_keeps_its_id() {
        assert_eq!(bundle_key(FAKE), FAKE_SPEC.id);
        assert_eq!(bundle_key(BUNDLE), "fake_model+third_model");
        assert_eq!(bundle_key(&[]), "");
    }

    #[test]
    fn status_probe_goes_through_checking_to_the_probed_state() {
        let mut controller = OcrModelDownloadController::with_jobs(Jobs { status: missing_probe, download: ok_download, verify: intact_verify });
        assert_eq!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Unknown);
        controller.request_status(&FAKE_SPEC);
        assert_eq!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Checking);
        assert!(controller.is_active());
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Missing);

        let mut partial = OcrModelDownloadController::with_jobs(Jobs { status: partial_probe, download: ok_download, verify: intact_verify });
        partial.probe_unknown(BUNDLE);
        assert_eq!(partial.state_for(THIRD_SPEC.id), OcrModelDownloadState::Checking);
        poll_until(&mut partial, |c| !c.is_active());
        assert_eq!(partial.state_for(FAKE_SPEC.id), OcrModelDownloadState::Partial { bytes_present: PARTIAL_BYTES });
        // Already probed: `probe_unknown` sends nothing more.
        partial.probe_unknown(BUNDLE);
        assert!(!partial.is_active());
    }

    #[test]
    fn successful_download_ends_installed() {
        let mut controller = OcrModelDownloadController::with_jobs(Jobs { status: missing_probe, download: ok_download, verify: intact_verify });
        controller.start_download(FAKE);
        assert!(matches!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Downloading(_)));
        assert!(controller.is_active());
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Installed);
        assert_eq!(controller.panel_snapshot(FAKE).notice, None);
    }

    /// M1: a cancel re-probes, so the panel shows the real `Partial` state and its Resume
    /// button, with the cancel kept as a notice; the "not downloaded" label built from the
    /// same probe answers names that very button.
    #[test]
    fn cancel_reprobes_and_the_offered_button_matches_the_gate_error_label() {
        let mut controller = OcrModelDownloadController::with_jobs(Jobs { status: partial_probe, download: waits_for_cancel, verify: intact_verify });
        controller.start_download(FAKE);
        // Wait for the first progress report so the snapshot path is exercised.
        poll_until(&mut controller, |c| {
            matches!(c.state_for(FAKE_SPEC.id), OcrModelDownloadState::Downloading(p) if p.total_done == 7)
        });
        // At most one download: a second start (and a status probe of the same spec)
        // must not disturb the running one.
        controller.start_download(FAKE);
        controller.request_status(&FAKE_SPEC);
        assert!(matches!(controller.panel_snapshot(FAKE).state, OcrModelDownloadState::Downloading(_)));
        controller.cancel();
        poll_until(&mut controller, |c| !c.is_active());
        let snapshot = controller.panel_snapshot(FAKE);
        assert_eq!(snapshot.state, OcrModelDownloadState::Partial { bytes_present: PARTIAL_BYTES });
        assert_eq!(snapshot.notice, Some(DownloadNotice::Cancelled));
        assert_eq!(snapshot.missing_bytes, FAKE_SPEC.total_bytes() - PARTIAL_BYTES, "only what is not on disk");
        let shown = offered_download_label(&snapshot).expect("a Partial state offers a button");
        assert_eq!(shown, resume_button_label(FAKE_SPEC.total_bytes() - PARTIAL_BYTES));
        assert_eq!(download_label_for_statuses(&[(&FAKE_SPEC, partial_probe(&FAKE_SPEC))]), shown);
        // A later download clears the notice.
        controller.start_download(FAKE);
        assert_eq!(controller.panel_snapshot(FAKE).notice, None);
        controller.cancel();
        poll_until(&mut controller, |c| !c.is_active());
    }

    #[test]
    fn failures_become_localized_notices_over_the_reprobed_state() {
        let mut controller = OcrModelDownloadController::with_jobs(Jobs { status: missing_probe, download: hash_failure, verify: intact_verify });
        controller.start_download(FAKE);
        poll_until(&mut controller, |c| !c.is_active());
        let snapshot = controller.panel_snapshot(FAKE);
        assert_eq!(snapshot.state, OcrModelDownloadState::Missing);
        // Only the notice kind is asserted: the text comes from the process-global i18n
        // catalog, which another test of this binary may install between the worker
        // building the message and this comparison (the key mapping itself is covered by
        // `every_error_variant_maps_to_its_own_key_without_english_detail`).
        assert!(matches!(snapshot.notice, Some(DownloadNotice::Failed(_))), "{snapshot:?}");

        let mut busy = OcrModelDownloadController::with_jobs(Jobs { status: missing_probe, download: busy_failure, verify: intact_verify });
        busy.start_download(FAKE);
        poll_until(&mut busy, |c| !c.is_active());
        let snapshot = busy.panel_snapshot(FAKE);
        assert!(matches!(snapshot.notice, Some(DownloadNotice::Failed(_))), "{snapshot:?}");
    }

    /// A notice goes stale once a probe finds the model installed.
    #[test]
    fn an_installed_probe_clears_the_notice() {
        let mut controller = OcrModelDownloadController::with_jobs(Jobs { status: installed_probe, download: hash_failure, verify: intact_verify });
        controller.start_download(FAKE);
        poll_until(&mut controller, |c| !c.is_active());
        let snapshot = controller.panel_snapshot(FAKE);
        assert_eq!(snapshot.state, OcrModelDownloadState::Installed);
        assert_eq!(snapshot.notice, None);
    }

    /// M2: while one bundle downloads, another bundle's snapshot names the running download
    /// (with its progress), and a start of the other bundle is refused without touching it.
    #[test]
    fn a_second_spec_sees_the_running_download_and_cannot_start() {
        let mut controller = OcrModelDownloadController::with_jobs(Jobs { status: missing_probe, download: waits_for_cancel, verify: intact_verify });
        controller.request_status(&OTHER_SPEC);
        poll_until(&mut controller, |c| !c.is_active());
        controller.start_download(FAKE);
        poll_until(&mut controller, |c| {
            matches!(c.state_for(FAKE_SPEC.id), OcrModelDownloadState::Downloading(p) if p.total_done == 7)
        });
        let other = controller.panel_snapshot(OTHER);
        let running = other.other_download.expect("the running download is reported to the other spec");
        assert_eq!(bundle_key(&running.specs), FAKE_SPEC.id);
        assert_eq!(running.progress.total_done, 7);
        assert_eq!(controller.panel_snapshot(FAKE).other_download, None);
        controller.start_download(OTHER);
        assert_eq!(controller.state_for(OTHER_SPEC.id), OcrModelDownloadState::Missing);
        controller.cancel();
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(controller.panel_snapshot(OTHER).other_download, None);
    }

    /// The download thread skips installed specs, continues the file index and byte counters
    /// across specs and reports the totals of the specs it downloads.
    #[test]
    fn bundle_download_runs_pending_specs_in_order_with_aggregated_progress() {
        let jobs = Jobs { status: other_installed_probe, download: complete_download, verify: intact_verify };
        let mut reports = Vec::new();
        let mut installed = Vec::new();
        let cancel = AtomicBool::new(false);
        let specs: &[&'static ExternalModelSpec] = &[&FAKE_SPEC, &OTHER_SPEC, &THIRD_SPEC];
        let result = run_bundle_download(jobs, GRANTED_ACCESS, specs, &cancel, &mut |p| reports.push(*p), &mut |spec| installed.push(spec.id), &mut |_, _| {});
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(installed, [FAKE_SPEC.id, THIRD_SPEC.id]);
        let total = FAKE_SPEC.total_bytes() + THIRD_SPEC.total_bytes();
        let last = reports.last().copied().expect("progress was reported");
        assert_eq!((last.file_index, last.file_count), (2, 3));
        assert_eq!((last.total_done, last.total_bytes), (total, total));
        assert_eq!(last.file_path, "c.bin");
        assert_eq!(reports.first().map(|p| (p.file_index, p.total_done)), Some((1, FAKE_SPEC.total_bytes())));
    }

    /// A failing spec stops the bundle; the earlier spec is still reported installed. A set
    /// cancel flag stops before the next spec.
    #[test]
    fn bundle_download_stops_at_the_first_failure_and_on_cancel() {
        let cancel = AtomicBool::new(false);
        let mut installed = Vec::new();
        let jobs = Jobs { status: missing_probe, download: third_fails, verify: intact_verify };
        let specs: &[&'static ExternalModelSpec] = &[&FAKE_SPEC, &THIRD_SPEC, &OTHER_SPEC];
        let result = run_bundle_download(jobs, GRANTED_ACCESS, specs, &cancel, &mut |_| {}, &mut |spec| installed.push(spec.id), &mut |_, _| {});
        assert!(matches!(result, Err(ExternalModelError::HashMismatch { .. })), "{result:?}");
        assert_eq!(installed, [FAKE_SPEC.id]);

        cancel.store(true, Ordering::Relaxed);
        installed.clear();
        let jobs = Jobs { status: missing_probe, download: complete_download, verify: intact_verify };
        let result = run_bundle_download(jobs, GRANTED_ACCESS, BUNDLE, &cancel, &mut |_| {}, &mut |spec| installed.push(spec.id), &mut |_, _| {});
        assert!(matches!(result, Err(ExternalModelError::Cancelled)), "{result:?}");
        assert!(installed.is_empty());
    }

    /// Bundle state machine: a bundle download installs every spec, and a bundle sharing a
    /// spec with it sees the shared spec's state; a partly failed bundle keeps the finished
    /// spec installed and re-probes.
    #[test]
    fn a_bundle_download_installs_every_spec_and_shared_specs_agree() {
        let mut controller = OcrModelDownloadController::with_jobs(Jobs { status: missing_probe, download: complete_download, verify: intact_verify });
        controller.request_bundle_status(BUNDLE);
        poll_until(&mut controller, |c| !c.is_active());
        let before = controller.panel_snapshot(BUNDLE);
        assert_eq!(before.state, OcrModelDownloadState::Missing);
        assert_eq!(before.missing_bytes, FAKE_SPEC.total_bytes() + THIRD_SPEC.total_bytes());
        controller.start_download(BUNDLE);
        let started = controller.panel_snapshot(BUNDLE);
        assert!(
            matches!(started.state, OcrModelDownloadState::Downloading(p) if p.total_bytes == before.missing_bytes && p.file_count == 3),
            "{started:?}"
        );
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(controller.panel_snapshot(BUNDLE).state, OcrModelDownloadState::Installed);
        assert_eq!(controller.panel_snapshot(&[&THIRD_SPEC]).state, OcrModelDownloadState::Installed);
        assert_eq!(controller.panel_snapshot(BUNDLE).missing_bytes, 0);

        let mut failing = OcrModelDownloadController::with_jobs(Jobs { status: missing_probe, download: third_fails, verify: intact_verify });
        failing.start_download(BUNDLE);
        poll_until(&mut failing, |c| !c.is_active());
        // The re-probe after the failure reads `Missing` for both (the fake probe), but the
        // finished spec was reported installed before it: the probe answer wins, as on disk.
        let snapshot = failing.panel_snapshot(BUNDLE);
        assert!(matches!(snapshot.notice, Some(DownloadNotice::Failed(_))), "{snapshot:?}");
        assert_eq!(snapshot.state, OcrModelDownloadState::Missing);
    }

    #[test]
    fn bundle_aggregation_follows_the_priority_and_sums_partial_and_missing_bytes() {
        let partial = |bytes_present| OcrModelDownloadState::Partial { bytes_present };
        let both_missing = [missing(&FAKE_SPEC), missing(&THIRD_SPEC)];
        assert_eq!(aggregate_bundle(&both_missing, &HashMap::new()), (OcrModelDownloadState::Missing, 180));
        let one_installed = [(&FAKE_SPEC, OcrModelDownloadState::Installed), missing(&THIRD_SPEC)];
        assert_eq!(aggregate_bundle(&one_installed, &HashMap::new()), (OcrModelDownloadState::Missing, 30));
        let partials = [(&FAKE_SPEC, partial(10)), (&THIRD_SPEC, partial(5))];
        // A partial spec costs only what it lacks.
        assert_eq!(aggregate_bundle(&partials, &HashMap::new()), (partial(15), 165));
        let mixed = [(&FAKE_SPEC, partial(10)), missing(&THIRD_SPEC)];
        assert_eq!(aggregate_bundle(&mixed, &HashMap::new()), (partial(10), 170));
        let checking = [(&FAKE_SPEC, OcrModelDownloadState::Checking), (&THIRD_SPEC, OcrModelDownloadState::Installed)];
        assert_eq!(aggregate_bundle(&checking, &HashMap::new()).0, OcrModelDownloadState::Checking);
        let unknown = [(&FAKE_SPEC, OcrModelDownloadState::Checking), (&THIRD_SPEC, OcrModelDownloadState::Unknown)];
        assert_eq!(aggregate_bundle(&unknown, &HashMap::new()).0, OcrModelDownloadState::Unknown);
        let gone = [(&FAKE_SPEC, OcrModelDownloadState::Unknown), (&THIRD_SPEC, OcrModelDownloadState::Unavailable("x".to_owned()))];
        assert_eq!(aggregate_bundle(&gone, &HashMap::new()).0, OcrModelDownloadState::Unavailable("x".to_owned()));
        let installed = [(&FAKE_SPEC, OcrModelDownloadState::Installed), (&THIRD_SPEC, OcrModelDownloadState::Installed)];
        assert_eq!(aggregate_bundle(&installed, &HashMap::new()), (OcrModelDownloadState::Installed, 0));
        // The status-based label uses the same rule: one spec installed -> only the other's size.
        assert_eq!(
            download_label_for_statuses(&[(&FAKE_SPEC, ExternalModelStatus::Installed), (&THIRD_SPEC, ExternalModelStatus::Missing)]),
            download_button_label(THIRD_SPEC.total_bytes())
        );
        assert_eq!(
            download_label_for_statuses(&[(&FAKE_SPEC, ExternalModelStatus::Partial { bytes_present: 9 }), (&THIRD_SPEC, ExternalModelStatus::Missing)]),
            resume_button_label(171)
        );
    }

    /// A verify and a download exclude each other in both directions; the verify shows
    /// `Verifying` progress, a cancel leaves a neutral notice and re-probes the bundle.
    #[test]
    fn verify_and_download_exclude_each_other_and_a_cancelled_verify_reprobes() {
        let jobs = Jobs { status: installed_probe, download: waits_for_cancel, verify: verify_waits_for_cancel };
        let mut controller = OcrModelDownloadController::with_jobs(jobs);
        controller.start_verify(BUNDLE);
        poll_until(&mut controller, |c| matches!(c.panel_snapshot(BUNDLE).state, OcrModelDownloadState::Verifying(p) if p.total_done == 7));
        assert!(matches!(controller.state_for(THIRD_SPEC.id), OcrModelDownloadState::Verifying(_)));
        // No download (of this or another bundle) and no second verify while it runs.
        controller.start_download(BUNDLE);
        controller.start_download(OTHER);
        controller.start_verify(OTHER);
        assert!(matches!(controller.panel_snapshot(BUNDLE).state, OcrModelDownloadState::Verifying(_)));
        let other = controller.panel_snapshot(OTHER).other_download.expect("the verify blocks other bundles");
        assert_eq!(other.kind, JobKind::Verify);
        assert_eq!(controller.state_for(OTHER_SPEC.id), OcrModelDownloadState::Unknown);
        controller.cancel();
        poll_until(&mut controller, |c| !c.is_active());
        let snapshot = controller.panel_snapshot(BUNDLE);
        assert_eq!(snapshot.state, OcrModelDownloadState::Installed, "re-probed after the verify");
        assert_eq!(snapshot.notice, Some(DownloadNotice::VerifyCancelled));

        // And the other way round: a running download refuses a verify.
        controller.start_download(OTHER);
        controller.start_verify(BUNDLE);
        assert!(matches!(controller.state_for(OTHER_SPEC.id), OcrModelDownloadState::Downloading(_)));
        assert!(!matches!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Verifying(_)));
        controller.cancel();
        poll_until(&mut controller, |c| !c.is_active());
        // A new job of the bundle clears its old notice.
        controller.start_verify(BUNDLE);
        assert_eq!(controller.panel_snapshot(BUNDLE).notice, None);
        controller.cancel();
        poll_until(&mut controller, |c| !c.is_active());
    }

    /// An intact verify keeps its notice while the bundle reads installed; a damaged one
    /// re-probes the bundle AND every spec it invalidated, and counts the removed files.
    #[test]
    fn a_finished_verify_reprobes_the_bundle_and_the_invalidated_specs() {
        let mut intact = OcrModelDownloadController::with_jobs(Jobs { status: installed_probe, download: ok_download, verify: intact_verify });
        intact.start_verify(BUNDLE);
        poll_until(&mut intact, |c| !c.is_active());
        let snapshot = intact.panel_snapshot(BUNDLE);
        assert_eq!(snapshot.state, OcrModelDownloadState::Installed);
        assert_eq!(snapshot.notice, Some(DownloadNotice::VerifyIntact));

        let mut damaged = OcrModelDownloadController::with_jobs(Jobs { status: missing_probe, download: ok_download, verify: damaged_verify });
        damaged.start_verify(FAKE);
        // `OTHER_SPEC` lies outside the verified bundle; its marker was invalidated too, but
        // only catalog specs can be re-probed (the fakes are not in the catalog), so the
        // bundle's own re-probe is what is observable here.
        poll_until(&mut damaged, |c| !c.is_active());
        let snapshot = damaged.panel_snapshot(FAKE);
        assert_eq!(snapshot.state, OcrModelDownloadState::Missing);
        assert_eq!(snapshot.notice, Some(DownloadNotice::VerifyRemoved { files: 1 }));
        // The repair download clears the verify notice.
        damaged.start_download(FAKE);
        assert_eq!(damaged.panel_snapshot(FAKE).notice, None);
        poll_until(&mut damaged, |c| !c.is_active());
    }

    /// The verify thread verifies every spec (installed or not), maps progress onto the
    /// bundle, sums damaged files and collects invalidated ids without duplicates.
    #[test]
    fn bundle_verify_covers_every_spec_and_collects_invalidated_ids() {
        let cancel = AtomicBool::new(false);
        let mut invalidated = Vec::new();
        let jobs = Jobs { status: installed_probe, download: ok_download, verify: damaged_verify };
        let result = run_bundle_verify(jobs, BUNDLE, &cancel, &mut |_| {}, &mut invalidated);
        assert_eq!(result.ok(), Some(2));
        assert_eq!(invalidated, [FAKE_SPEC.id, OTHER_SPEC.id, THIRD_SPEC.id]);

        let mut reports = Vec::new();
        let jobs = Jobs { status: missing_probe, download: ok_download, verify: intact_verify };
        let result = run_bundle_verify(jobs, BUNDLE, &cancel, &mut |p| reports.push(*p), &mut Vec::new());
        assert_eq!(result.ok(), Some(0));
        let last = reports.last().copied().expect("progress was reported");
        assert_eq!((last.file_index, last.file_count, last.total_bytes), (2, 3, 180));

        cancel.store(true, Ordering::Relaxed);
        let result = run_bundle_verify(jobs, BUNDLE, &cancel, &mut |_| {}, &mut Vec::new());
        assert!(matches!(result, Err(ExternalModelError::Cancelled)), "{result:?}");
    }

    /// A fresh once-per-process adoption record, so parallel tests do not share one.
    fn fresh_record() -> &'static Mutex<BTreeSet<&'static str>> {
        Box::leak(Box::new(Mutex::new(BTreeSet::new())))
    }

    /// A probe hung on a dead disk must not hang the GUI thread that drops the controller.
    #[test]
    fn dropping_a_controller_does_not_wait_for_a_stuck_probe() {
        static ENTERED: AtomicBool = AtomicBool::new(false);
        static RELEASED: AtomicBool = AtomicBool::new(false);
        fn stuck_probe(_spec: &'static ExternalModelSpec) -> ExternalModelStatus {
            ENTERED.store(true, Ordering::SeqCst);
            while !RELEASED.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            ExternalModelStatus::Missing
        }
        let mut controller = OcrModelDownloadController::with_jobs(Jobs { status: stuck_probe, download: ok_download, verify: intact_verify });
        controller.request_bundle_status(BUNDLE);
        while !ENTERED.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // Frees the worker even if the drop did wait, so a regression fails instead of hanging.
        let watchdog = std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(5));
            RELEASED.store(true, Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        drop(controller);
        let waited = started.elapsed();
        RELEASED.store(true, Ordering::SeqCst);
        assert!(waited < std::time::Duration::from_secs(4), "the drop waited {waited:?}");
        assert!(watchdog.join().is_ok());
    }

    /// Queued probes do not outlive the controller.
    #[test]
    fn a_stopped_status_worker_skips_what_is_queued() {
        fn no_probe(spec: &'static ExternalModelSpec) -> ExternalModelStatus {
            panic!("'{}' was probed after the stop", spec.id)
        }
        let (probes, queued) = mpsc::channel();
        let (events, answers) = mpsc::channel();
        for spec in BUNDLE {
            assert!(probes.send(*spec).is_ok());
        }
        let probes = StatusProbes { status: no_probe, unmarked: |_spec| false, reusable: |_spec| 0 };
        status_worker_loop(&queued, &events, &AtomicBool::new(true), probes);
        assert!(answers.try_recv().is_err());
    }

    fn adopting(adopt: AdoptJob, status: StatusProbe, record: &'static Mutex<BTreeSet<&'static str>>) -> OcrModelDownloadController {
        OcrModelDownloadController::with_parts(
            Jobs { status, download: ok_download, verify: intact_verify },
            Adoption { unmarked: always_unmarked, adopt },
            GRANTED_ACCESS,
            record,
        )
    }

    /// D9: a probed bundle whose specs are present but unmarked is adopted automatically and
    /// reads installed; a later controller of the same process never adopts those specs again.
    #[test]
    fn present_unmarked_specs_are_adopted_automatically_once_per_process() {
        let record = fresh_record();
        let mut controller = adopting(ok_adopt, missing_probe, record);
        controller.probe_unknown(BUNDLE);
        poll_until(&mut controller, |c| !c.is_active());
        let snapshot = controller.panel_snapshot(BUNDLE);
        assert_eq!(snapshot.state, OcrModelDownloadState::Installed, "{snapshot:?}");
        assert_eq!(snapshot.notice, None);

        // A tab rebuild: the probe reads Missing again (fake), but the record forbids a second
        // automatic adoption, so the state stays Missing with its Download button.
        let mut rebuilt = adopting(ok_adopt, missing_probe, record);
        rebuilt.probe_unknown(BUNDLE);
        poll_until(&mut rebuilt, |c| !c.is_active());
        assert_eq!(rebuilt.panel_snapshot(BUNDLE).state, OcrModelDownloadState::Missing);

        // Only a `Missing` answer is a candidate: an installed spec never starts a job.
        let mut installed = adopting(ok_adopt, installed_probe, fresh_record());
        installed.probe_unknown(BUNDLE);
        poll_until(&mut installed, |c| !c.is_active());
        assert_eq!(installed.panel_snapshot(BUNDLE).state, OcrModelDownloadState::Installed);
        // Disabled adoption (`with_jobs`): a missing bundle just reads Missing.
        let mut disabled = OcrModelDownloadController::with_jobs(Jobs { status: missing_probe, download: ok_download, verify: intact_verify });
        disabled.probe_unknown(BUNDLE);
        poll_until(&mut disabled, |c| !c.is_active());
        assert_eq!(disabled.panel_snapshot(BUNDLE).state, OcrModelDownloadState::Missing);
    }

    /// `running_job_on` answers only for a job that touches the given bundle: what keeps a job
    /// of another model from closing an engine's picker.
    #[test]
    fn running_job_on_is_only_about_the_given_bundle() {
        let jobs = Jobs { status: installed_probe, download: waits_for_cancel, verify: verify_waits_for_cancel };
        let mut controller = OcrModelDownloadController::with_jobs(jobs);
        assert_eq!(controller.running_job_on(BUNDLE), None);
        controller.start_download(&[&FAKE_SPEC]);
        assert_eq!(controller.running_job_on(&[&FAKE_SPEC, &OTHER_SPEC]), Some(JobKind::Download), "one shared spec is enough");
        assert_eq!(controller.running_job_on(&[&OTHER_SPEC]), None, "another model's job");
        assert_eq!(controller.running_job_on(&[]), None, "a manual-mode engine has no bundle");
        assert_eq!(controller.running_job(), Some(JobKind::Download), "the process-wide answer stays");
        controller.cancel();
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(controller.running_job_on(&[&FAKE_SPEC]), None);
    }

    /// `running_job` names the kind of the one running job and returns `None` once it ended.
    #[test]
    fn running_job_names_the_kind_of_the_one_running_job() {
        let jobs = Jobs { status: installed_probe, download: waits_for_cancel, verify: verify_waits_for_cancel };
        let mut controller = OcrModelDownloadController::with_jobs(jobs);
        assert_eq!(controller.running_job(), None);
        controller.start_download(BUNDLE);
        assert_eq!(controller.running_job(), Some(JobKind::Download));
        controller.cancel();
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(controller.running_job(), None);
        controller.start_verify(BUNDLE);
        assert_eq!(controller.running_job(), Some(JobKind::Verify));
        controller.cancel();
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(controller.running_job(), None);

        let mut adoption = adopting(adopt_waits_for_cancel, missing_probe, fresh_record());
        adoption.probe_unknown(BUNDLE);
        poll_until(&mut adoption, |c| c.running_job().is_some());
        assert_eq!(adoption.running_job(), Some(JobKind::Adopt));
        adoption.cancel();
        poll_until(&mut adoption, |c| !c.is_active());
        assert_eq!(adoption.running_job(), None);
    }

    /// Whether `unmarked_after_reprobe` answers "present but unmarked"; only the test below
    /// flips it.
    static UNMARKED_NOW: AtomicBool = AtomicBool::new(false);

    fn unmarked_after_reprobe(_spec: &'static ExternalModelSpec) -> bool {
        UNMARKED_NOW.load(Ordering::SeqCst)
    }

    /// The per-frame `probe_unknown` re-registers nothing once a bundle is decided (no
    /// allocation, no probe), yet a later status answer that makes a spec adoptable still
    /// starts the automatic adoption the next time the bundle is shown; an explicit
    /// `request_bundle_status` re-watches a decided bundle at once.
    #[test]
    fn a_decided_bundle_is_not_rewatched_per_frame_but_a_reprobe_can_still_adopt() {
        UNMARKED_NOW.store(false, Ordering::SeqCst);
        let mut controller = OcrModelDownloadController::with_parts(
            Jobs { status: missing_probe, download: ok_download, verify: intact_verify },
            Adoption { unmarked: unmarked_after_reprobe, adopt: ok_adopt },
            GRANTED_ACCESS,
            fresh_record(),
        );
        controller.probe_unknown(BUNDLE);
        poll_until(&mut controller, |c| !c.is_active() && c.adopt_watch.is_empty());
        assert_eq!(controller.adopt_decided.len(), 1, "decided: nothing adoptable");
        for _frame in 0..3 {
            controller.probe_unknown(BUNDLE);
            assert!(controller.adopt_watch.is_empty() && !controller.is_active(), "no re-registration, no probe");
            assert!(!controller.poll());
        }
        assert_eq!(controller.adopt_decided.len(), 1);

        // The explicit re-ask watches it again right away and decides it again.
        controller.request_bundle_status(BUNDLE);
        assert!(controller.adopt_decided.is_empty() && controller.adopt_watch.len() == 1);
        poll_until(&mut controller, |c| !c.is_active() && c.adopt_watch.is_empty());
        assert_eq!(controller.running_job(), None, "still nothing adoptable");

        // A re-probe of one spec now finds it adoptable: its answer reopens the bundle, and the
        // next frame's `probe_unknown` adopts it.
        UNMARKED_NOW.store(true, Ordering::SeqCst);
        controller.request_status(&FAKE_SPEC);
        poll_until(&mut controller, |c| !c.is_active());
        assert!(controller.adopt_decided.is_empty(), "a status answer reopens the bundles holding the spec");
        controller.probe_unknown(BUNDLE);
        poll_until(&mut controller, |c| !c.is_active() && c.adopt_watch.is_empty());
        assert_eq!(controller.state_for(FAKE_SPEC.id), OcrModelDownloadState::Installed, "adopted after the re-probe");
        assert_eq!(controller.state_for(THIRD_SPEC.id), OcrModelDownloadState::Missing, "its last answer was not adoptable");
    }

    /// A running adoption is the bundle's own `Verifying` job in phase `Adopting`, blocks other
    /// bundles as an `Adopt` job, and a cancel leaves its notice without a restart.
    #[test]
    fn a_running_adoption_shows_progress_blocks_others_and_cancels_without_restart() {
        let mut controller = adopting(adopt_waits_for_cancel, missing_probe, fresh_record());
        controller.probe_unknown(BUNDLE);
        poll_until(&mut controller, |c| {
            matches!(c.panel_snapshot(BUNDLE).state, OcrModelDownloadState::Verifying(p) if p.total_done == 7 && p.phase == ExternalDownloadPhase::Adopting)
        });
        let other = controller.panel_snapshot(OTHER).other_download.expect("the adoption blocks other bundles");
        assert_eq!(other.kind, JobKind::Adopt);
        controller.start_download(OTHER);
        assert!(!matches!(controller.state_for(OTHER_SPEC.id), OcrModelDownloadState::Downloading(_)));
        controller.cancel();
        poll_until(&mut controller, |c| !c.is_active());
        let snapshot = controller.panel_snapshot(BUNDLE);
        assert_eq!(snapshot.state, OcrModelDownloadState::Missing, "re-probed, not adopted again");
        assert_eq!(snapshot.notice, Some(DownloadNotice::AdoptCancelled));
        // The Download button stays the repair path and clears the notice.
        controller.start_download(BUNDLE);
        assert_eq!(controller.panel_snapshot(BUNDLE).notice, None);
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(controller.panel_snapshot(BUNDLE).state, OcrModelDownloadState::Installed);
    }

    /// A mismatch leaves an `AdoptMismatch` notice naming the file over the re-probed state.
    #[test]
    fn an_adoption_mismatch_leaves_a_notice_over_the_reprobed_state() {
        let mut controller = adopting(third_mismatches_adopt, missing_probe, fresh_record());
        controller.probe_unknown(BUNDLE);
        poll_until(&mut controller, |c| !c.is_active());
        let snapshot = controller.panel_snapshot(BUNDLE);
        assert_eq!(snapshot.notice, Some(DownloadNotice::AdoptMismatch { file: "c.bin" }), "{snapshot:?}");
        assert_eq!(snapshot.state, OcrModelDownloadState::Missing);
    }

    /// The adoption thread continues past a refused spec (adopting the rest), reports the first
    /// failure and maps progress onto the whole list; a cancel stops it.
    #[test]
    fn bundle_adoption_continues_past_a_mismatch_and_stops_on_cancel() {
        let cancel = AtomicBool::new(false);
        let mut installed = Vec::new();
        let mut reports = Vec::new();
        let specs: &[&'static ExternalModelSpec] = &[&FAKE_SPEC, &THIRD_SPEC, &OTHER_SPEC];
        let result = run_bundle_adopt(third_mismatches_adopt, specs, &cancel, &mut |p| reports.push(*p), &mut |spec| installed.push(spec.id));
        assert!(matches!(result, Err(ExternalModelError::HashMismatch { file: "c.bin", .. })), "{result:?}");
        assert_eq!(installed, [FAKE_SPEC.id, OTHER_SPEC.id]);
        let last = reports.last().copied().expect("progress was reported");
        assert_eq!((last.file_index, last.file_count, last.total_bytes), (3, 5, 330));
        assert!(reports.iter().all(|p| p.phase == ExternalDownloadPhase::Adopting));

        cancel.store(true, Ordering::Relaxed);
        installed.clear();
        let result = run_bundle_adopt(ok_adopt, BUNDLE, &cancel, &mut |_| {}, &mut |spec| installed.push(spec.id));
        assert!(matches!(result, Err(ExternalModelError::Cancelled)), "{result:?}");
        assert!(installed.is_empty());
    }

    static GATED_FILES: [ms_sysprobe::ai_models::external::ExternalFile; 1] =
        [ms_sysprobe::ai_models::external::ExternalFile::direct("g.bin", 20, "00")];
    /// A spec from a gated repository.
    static GATED_SPEC: ExternalModelSpec = ExternalModelSpec {
        id: "gated_model",
        source: ExternalSource::HuggingFace { repo_id: "owner/gated", revision: "0", gated: true },
        dir: "Gated",
        layout: ms_sysprobe::ai_models::external::DirLayout::Shared,
        files: &GATED_FILES,
    };
    /// A second spec from the same gated repository (one check covers both).
    static GATED_TWIN_SPEC: ExternalModelSpec = ExternalModelSpec {
        id: "gated_twin_model",
        source: ExternalSource::HuggingFace { repo_id: "owner/gated", revision: "0", gated: true },
        dir: "Gated",
        layout: ms_sysprobe::ai_models::external::DirLayout::Shared,
        files: &GATED_FILES,
    };
    /// An open spec, then the two gated ones.
    const GATED_BUNDLE: &[&ExternalModelSpec] = &[&FAKE_SPEC, &GATED_SPEC, &GATED_TWIN_SPEC];

    /// Shows `specs` frame by frame (`probe_unknown` + `poll`, as a panel does) until nothing
    /// is pending even after one more `probe_unknown` (which may start an access check).
    fn show_until_settled(controller: &mut OcrModelDownloadController, specs: &[&'static ExternalModelSpec]) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "controller did not settle: {controller:?}");
            controller.probe_unknown(specs);
            controller.poll();
            if !controller.is_active() {
                controller.probe_unknown(specs);
                if !controller.is_active() {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn line(access: Option<HfAccess>) -> Vec<RepoAccessLine> {
        vec![RepoAccessLine { repo_id: "owner/gated", access }]
    }

    fn fixed_token() -> String {
        "token-a".to_owned()
    }

    static ONCE_CHECKS: AtomicUsize = AtomicUsize::new(0);

    fn once_probe(_repo_id: &str, _cancel: &AtomicBool) -> HfAccess {
        ONCE_CHECKS.fetch_add(1, Ordering::SeqCst);
        HfAccess::NoToken
    }

    /// A shown bundle's gated repository is checked once per token, however many frames show
    /// it and however many of its specs come from that repository; the open spec has no line.
    #[test]
    fn a_gated_repository_is_checked_once_per_token() {
        let mut controller = OcrModelDownloadController::with_parts(
            Jobs { status: missing_probe, download: ok_download, verify: intact_verify },
            super::fakes::NO_ADOPTION,
            AccessCheck { probe: once_probe, token: fixed_token, ..GRANTED_ACCESS },
            fresh_record(),
        );
        show_until_settled(&mut controller, GATED_BUNDLE);
        for _frame in 0..5 {
            controller.probe_unknown(GATED_BUNDLE);
            controller.poll();
        }
        assert!(!controller.is_active());
        assert_eq!(ONCE_CHECKS.load(Ordering::SeqCst), 1);
        assert_eq!(controller.panel_snapshot(GATED_BUNDLE).access, line(Some(HfAccess::NoToken)));
        // Another bundle holding the same repository reuses the answer.
        show_until_settled(&mut controller, &[&GATED_TWIN_SPEC]);
        assert_eq!(ONCE_CHECKS.load(Ordering::SeqCst), 1);
        assert_eq!(controller.panel_snapshot(&[&GATED_TWIN_SPEC]).access, line(Some(HfAccess::NoToken)));
    }

    static ROTATING_TOKEN: AtomicUsize = AtomicUsize::new(0);
    static ROTATING_CHECKS: AtomicUsize = AtomicUsize::new(0);

    fn rotating_token() -> String {
        format!("token-{}", ROTATING_TOKEN.load(Ordering::SeqCst))
    }

    /// Answers by token: the first token is rejected, any later one is granted.
    fn rotating_probe(_repo_id: &str, _cancel: &AtomicBool) -> HfAccess {
        ROTATING_CHECKS.fetch_add(1, Ordering::SeqCst);
        if ROTATING_TOKEN.load(Ordering::SeqCst) == 0 { HfAccess::TokenRejected } else { HfAccess::Granted }
    }

    /// A token change drops the answers and checks the shown repository again.
    #[test]
    fn a_token_change_checks_the_repository_again() {
        ROTATING_TOKEN.store(0, Ordering::SeqCst);
        let mut controller = OcrModelDownloadController::with_parts(
            Jobs { status: missing_probe, download: ok_download, verify: intact_verify },
            super::fakes::NO_ADOPTION,
            AccessCheck { probe: rotating_probe, token: rotating_token, ..GRANTED_ACCESS },
            fresh_record(),
        );
        show_until_settled(&mut controller, &[&GATED_SPEC]);
        assert_eq!(ROTATING_CHECKS.load(Ordering::SeqCst), 1);
        assert_eq!(controller.panel_snapshot(&[&GATED_SPEC]).access, line(Some(HfAccess::TokenRejected)));

        ROTATING_TOKEN.store(1, Ordering::SeqCst);
        assert!(controller.poll(), "a token change is a change");
        assert_eq!(controller.panel_snapshot(&[&GATED_SPEC]).access, line(None), "old answer dropped");
        show_until_settled(&mut controller, &[&GATED_SPEC]);
        assert_eq!(ROTATING_CHECKS.load(Ordering::SeqCst), 2);
        assert_eq!(controller.panel_snapshot(&[&GATED_SPEC]).access, line(Some(HfAccess::Granted)));
    }

    static DENIED_CHECKS: AtomicUsize = AtomicUsize::new(0);
    static DENIED_DOWNLOADS: AtomicUsize = AtomicUsize::new(0);

    fn denied_probe(_repo_id: &str, _cancel: &AtomicBool) -> HfAccess {
        DENIED_CHECKS.fetch_add(1, Ordering::SeqCst);
        HfAccess::TermsNotAccepted
    }

    fn counted_download(
        spec: &'static ExternalModelSpec,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        DENIED_DOWNLOADS.fetch_add(1, Ordering::SeqCst);
        complete_download(spec, cancel, progress)
    }

    /// `start_download` re-checks access before anything else: a refusal ends the job with an
    /// `Access` notice and no download call, even for the open spec listed first.
    #[test]
    fn a_download_rechecks_access_and_a_refusal_downloads_nothing() {
        let mut controller = OcrModelDownloadController::with_parts(
            Jobs { status: missing_probe, download: counted_download, verify: intact_verify },
            super::fakes::NO_ADOPTION,
            AccessCheck { probe: denied_probe, token: fixed_token, ..GRANTED_ACCESS },
            fresh_record(),
        );
        controller.start_download(GATED_BUNDLE);
        poll_until(&mut controller, |c| !c.is_active());
        let snapshot = controller.panel_snapshot(GATED_BUNDLE);
        assert_eq!(snapshot.notice, Some(DownloadNotice::Access { repo_id: "owner/gated", access: HfAccess::TermsNotAccepted }));
        assert_eq!(DENIED_DOWNLOADS.load(Ordering::SeqCst), 0, "nothing was downloaded");
        assert_eq!(DENIED_CHECKS.load(Ordering::SeqCst), 1, "one check for the two specs of one repository");
        // The job's answer is the repository's current answer: the shown bundle needs no new check.
        show_until_settled(&mut controller, GATED_BUNDLE);
        assert_eq!(DENIED_CHECKS.load(Ordering::SeqCst), 1);
        assert_eq!(controller.panel_snapshot(GATED_BUNDLE).access, line(Some(HfAccess::TermsNotAccepted)));

        // The thread body directly: the refusal comes before the open spec's download.
        let mut installed = Vec::new();
        let mut seen = Vec::new();
        let jobs = Jobs { status: missing_probe, download: complete_download, verify: intact_verify };
        let result = run_bundle_download(
            jobs,
            AccessCheck { probe: |_, _| HfAccess::NoToken, ..GRANTED_ACCESS },
            GATED_BUNDLE,
            &AtomicBool::new(false),
            &mut |_| {},
            &mut |spec| installed.push(spec.id),
            &mut |repo, access| seen.push((repo, access.clone())),
        );
        assert!(matches!(result, Err(ExternalModelError::AccessDenied { repo_id: "owner/gated", access: HfAccess::NoToken })), "{result:?}");
        assert!(installed.is_empty());
        assert_eq!(seen, [("owner/gated", HfAccess::NoToken)]);
    }

    /// The thread body with an unanswered check: not a refusal, every pending spec downloads.
    #[test]
    fn an_unreachable_check_does_not_stop_a_bundle_download() {
        let mut installed = Vec::new();
        let mut seen = Vec::new();
        let jobs = Jobs { status: missing_probe, download: complete_download, verify: intact_verify };
        let result = run_bundle_download(
            jobs,
            AccessCheck { probe: |_, _| HfAccess::Unreachable { detail: "offline".to_owned() }, ..GRANTED_ACCESS },
            GATED_BUNDLE,
            &AtomicBool::new(false),
            &mut |_| {},
            &mut |spec| installed.push(spec.id),
            &mut |repo, access| seen.push((repo, access.clone())),
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(installed, ["fake_model", "gated_model", "gated_twin_model"]);
        assert_eq!(seen.len(), 1, "one check per repository");
    }

    static TOKEN_SWAP: AtomicUsize = AtomicUsize::new(0);

    fn token_swap_token() -> String {
        format!("swap-{}", TOKEN_SWAP.load(Ordering::SeqCst))
    }

    /// No token at first, granted once a token is stored.
    fn token_swap_probe(_repo_id: &str, _cancel: &AtomicBool) -> HfAccess {
        if TOKEN_SWAP.load(Ordering::SeqCst) == 0 { HfAccess::NoToken } else { HfAccess::Granted }
    }

    /// A refused download's notice belongs to the token it ran under: storing a new token
    /// drops it, and the fresh answer (granted) is what the panel sees — no stale refusal.
    #[test]
    fn a_token_change_drops_an_access_refusal_notice() {
        TOKEN_SWAP.store(0, Ordering::SeqCst);
        let mut controller = OcrModelDownloadController::with_parts(
            Jobs { status: missing_probe, download: ok_download, verify: intact_verify },
            super::fakes::NO_ADOPTION,
            AccessCheck { probe: token_swap_probe, token: token_swap_token, ..GRANTED_ACCESS },
            fresh_record(),
        );
        controller.start_download(&[&GATED_SPEC]);
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(controller.panel_snapshot(&[&GATED_SPEC]).notice, Some(DownloadNotice::Access { repo_id: "owner/gated", access: HfAccess::NoToken }));

        TOKEN_SWAP.store(1, Ordering::SeqCst);
        assert!(controller.poll(), "a token change is a change");
        assert_eq!(controller.panel_snapshot(&[&GATED_SPEC]).notice, None, "the old token's refusal is dropped");
        show_until_settled(&mut controller, &[&GATED_SPEC]);
        let snapshot = controller.panel_snapshot(&[&GATED_SPEC]);
        assert_eq!(snapshot.notice, None);
        assert_eq!(snapshot.access, line(Some(HfAccess::Granted)));
    }

    static UNREACHABLE_CHECKS: AtomicUsize = AtomicUsize::new(0);

    fn unreachable_probe(_repo_id: &str, _cancel: &AtomicBool) -> HfAccess {
        UNREACHABLE_CHECKS.fetch_add(1, Ordering::SeqCst);
        HfAccess::Unreachable { detail: "offline".to_owned() }
    }

    /// An `Unreachable` answer is shown, not kept: frames within the re-check delay reuse it,
    /// an older one is asked again, and any job's end asks again at once.
    #[test]
    fn an_unreachable_answer_is_asked_again_after_the_delay_and_after_a_job() {
        let mut controller = OcrModelDownloadController::with_parts(
            Jobs { status: missing_probe, download: ok_download, verify: intact_verify },
            super::fakes::NO_ADOPTION,
            AccessCheck { probe: unreachable_probe, token: fixed_token, ..GRANTED_ACCESS },
            fresh_record(),
        );
        show_until_settled(&mut controller, &[&GATED_SPEC]);
        for _frame in 0..5 {
            controller.probe_unknown(&[&GATED_SPEC]);
            controller.poll();
        }
        assert_eq!(UNREACHABLE_CHECKS.load(Ordering::SeqCst), 1, "no per-frame storm");
        assert!(matches!(controller.panel_snapshot(&[&GATED_SPEC]).access.as_slice(), [RepoAccessLine { access: Some(HfAccess::Unreachable { .. }), .. }]));

        // Past the delay: one new check.
        controller.unreachable_recheck = Duration::ZERO;
        controller.probe_unknown(&[&GATED_SPEC]);
        controller.unreachable_recheck = UNREACHABLE_RECHECK;
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(UNREACHABLE_CHECKS.load(Ordering::SeqCst), 2);

        // A finished job forgets the answer: the shown repository is asked again.
        controller.start_verify(&[&GATED_SPEC]);
        poll_until(&mut controller, |c| !c.is_active());
        show_until_settled(&mut controller, &[&GATED_SPEC]);
        assert_eq!(UNREACHABLE_CHECKS.load(Ordering::SeqCst), 3);
    }

    static INSTALLED_CHECKS: AtomicUsize = AtomicUsize::new(0);

    fn installed_counting_probe(_repo_id: &str, _cancel: &AtomicBool) -> HfAccess {
        INSTALLED_CHECKS.fetch_add(1, Ordering::SeqCst);
        HfAccess::NoToken
    }

    /// An installed gated spec needs nothing from its repository: no check, no line; nor does
    /// a granted download of an installed bundle ask.
    #[test]
    fn an_installed_gated_spec_is_not_checked() {
        let mut controller = OcrModelDownloadController::with_parts(
            Jobs { status: installed_probe, download: ok_download, verify: intact_verify },
            super::fakes::NO_ADOPTION,
            AccessCheck { probe: installed_counting_probe, token: fixed_token, ..GRANTED_ACCESS },
            fresh_record(),
        );
        show_until_settled(&mut controller, GATED_BUNDLE);
        assert_eq!(INSTALLED_CHECKS.load(Ordering::SeqCst), 0);
        assert!(controller.panel_snapshot(GATED_BUNDLE).access.is_empty());
        controller.start_download(GATED_BUNDLE);
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(INSTALLED_CHECKS.load(Ordering::SeqCst), 0, "nothing pending, nothing checked");
        assert_eq!(controller.panel_snapshot(GATED_BUNDLE).notice, None);
    }

    /// Every spec's whole size is on disk under another name.
    fn all_reusable(spec: &'static ExternalModelSpec) -> u64 {
        spec.total_bytes()
    }

    fn ninety_reusable(_spec: &'static ExternalModelSpec) -> u64 {
        90
    }

    static REUSE_CHECKS: AtomicUsize = AtomicUsize::new(0);
    static REUSE_DOWNLOADS: AtomicUsize = AtomicUsize::new(0);
    fn reuse_counting_probe(_repo_id: &str, _cancel: &AtomicBool) -> HfAccess {
        REUSE_CHECKS.fetch_add(1, Ordering::SeqCst);
        HfAccess::NoToken
    }
    fn reuse_counted_download(
        spec: &'static ExternalModelSpec,
        cancel: &AtomicBool,
        progress: &mut dyn FnMut(&ExternalDownloadProgress),
    ) -> Result<PathBuf, ExternalModelError> {
        REUSE_DOWNLOADS.fetch_add(1, Ordering::SeqCst);
        complete_download(spec, cancel, progress)
    }

    #[test]
    fn a_twin_lowers_the_price_of_a_spec_not_installed_down_to_nothing() {
        let partial = |bytes_present| OcrModelDownloadState::Partial { bytes_present };
        let reusable = HashMap::from([(FAKE_SPEC.id, 100_u64), (THIRD_SPEC.id, 1000_u64)]);
        let both_missing = [missing(&FAKE_SPEC), missing(&THIRD_SPEC)];
        assert_eq!(aggregate_bundle(&both_missing, &reusable), (OcrModelDownloadState::Missing, 50), "150 - 100, and 30 floored at 0");
        let on_top_of_partial = [(&FAKE_SPEC, partial(40))];
        assert_eq!(aggregate_bundle(&on_top_of_partial, &reusable), (partial(40), 10));
        let installed = [(&FAKE_SPEC, OcrModelDownloadState::Installed)];
        assert_eq!(aggregate_bundle(&installed, &reusable), (OcrModelDownloadState::Installed, 0));
    }

    /// The figure comes with the status answer, so the per-frame snapshot reads no disk.
    #[test]
    fn the_status_worker_prices_a_twin_and_skips_an_installed_spec() {
        let mut controller = OcrModelDownloadController::with_parts(
            Jobs { status: missing_probe, download: ok_download, verify: intact_verify },
            super::fakes::NO_ADOPTION,
            AccessCheck { reusable: ninety_reusable, ..GRANTED_ACCESS },
            fresh_record(),
        );
        show_until_settled(&mut controller, FAKE);
        assert_eq!(controller.panel_snapshot(FAKE).missing_bytes, FAKE_SPEC.total_bytes() - 90);

        let mut installed = OcrModelDownloadController::with_parts(
            Jobs { status: installed_probe, download: ok_download, verify: intact_verify },
            super::fakes::NO_ADOPTION,
            AccessCheck { reusable: |_spec| panic!("an installed spec is not priced"), ..GRANTED_ACCESS },
            fresh_record(),
        );
        show_until_settled(&mut installed, FAKE);
        assert_eq!(installed.panel_snapshot(FAKE).missing_bytes, 0);
    }

    /// A gated bundle whose bytes all lie on disk under other names needs no token: no line, no
    /// check, and the job reaches the download, which seeds it.
    #[test]
    fn a_gated_spec_with_nothing_to_transfer_is_not_checked() {
        const GATED_ONLY: &[&ExternalModelSpec] = &[&GATED_SPEC, &GATED_TWIN_SPEC];
        let mut controller = OcrModelDownloadController::with_parts(
            Jobs { status: missing_probe, download: reuse_counted_download, verify: intact_verify },
            super::fakes::NO_ADOPTION,
            AccessCheck { probe: reuse_counting_probe, token: fixed_token, reusable: all_reusable },
            fresh_record(),
        );
        show_until_settled(&mut controller, GATED_ONLY);
        assert_eq!(REUSE_CHECKS.load(Ordering::SeqCst), 0);
        assert!(controller.panel_snapshot(GATED_ONLY).access.is_empty());
        controller.start_download(GATED_ONLY);
        poll_until(&mut controller, |c| !c.is_active());
        assert_eq!(REUSE_CHECKS.load(Ordering::SeqCst), 0, "nothing travels, nothing to refuse");
        assert_eq!(REUSE_DOWNLOADS.load(Ordering::SeqCst), 2);
    }

    /// One byte left to transfer is enough to ask.
    #[test]
    fn a_gated_spec_with_bytes_left_is_still_checked_by_the_job() {
        let jobs = Jobs { status: missing_probe, download: complete_download, verify: intact_verify };
        let access = AccessCheck { probe: |_, _| HfAccess::NoToken, reusable: |spec| spec.total_bytes() - 1, ..GRANTED_ACCESS };
        let result = run_bundle_download(jobs, access, &[&GATED_SPEC], &AtomicBool::new(false), &mut |_| {}, &mut |_| {}, &mut |_, _| {});
        assert!(matches!(result, Err(ExternalModelError::AccessDenied { access: HfAccess::NoToken, .. })), "{result:?}");
    }

    /// L1: no English diagnostic detail reaches the user-facing text.
    #[test]
    fn every_error_variant_maps_to_its_own_key_without_english_detail() {
        const DETAIL: &str = "english-diagnostic-detail";
        let cases: [(ExternalModelError, &str); 11] = [
            (ExternalModelError::NotDownloaded { dir: PathBuf::from("d") }, "translation.ocr_model.not_downloaded_status"),
            (ExternalModelError::Busy { id: "x" }, "translation.ocr_model.busy_error"),
            (ExternalModelError::Cancelled, "translation.ocr_model.cancelled_status"),
            (
                ExternalModelError::Io { path: PathBuf::from("p"), source: std::io::Error::other(DETAIL) },
                "translation.ocr_model.io_error",
            ),
            (ExternalModelError::Http { file: "f", detail: DETAIL.to_owned() }, "translation.ocr_model.http_error"),
            (ExternalModelError::SizeMismatch { file: "f", expected: 1, actual: 2 }, "translation.ocr_model.size_mismatch_error"),
            (
                ExternalModelError::HashMismatch { file: "f", expected: "00", actual: DETAIL.to_owned() },
                "translation.ocr_model.hash_mismatch_error",
            ),
            (ExternalModelError::InvalidSpec(DETAIL.to_owned()), "translation.ocr_model.invalid_spec_error"),
            (ExternalModelError::Unsupported, "translation.ocr_model.unsupported_error"),
            (
                ExternalModelError::AccessDenied { repo_id: "owner/gated", access: HfAccess::TermsNotAccepted },
                "translation.ocr_model.access_terms_status",
            ),
            (
                ExternalModelError::AccessDenied { repo_id: "owner/gated", access: HfAccess::Unreachable { detail: DETAIL.to_owned() } },
                "translation.ocr_model.access_unreachable_status",
            ),
        ];
        for (err, key) in &cases {
            assert_eq!(external_error_key(err), *key, "{err:?}");
            assert!(!external_error_message(err).contains(DETAIL), "{err:?}");
        }
    }

    #[test]
    fn offered_label_exists_only_for_missing_and_partial() {
        assert_eq!(offered_label(&OcrModelDownloadState::Missing, 150), Some(download_button_label(150)));
        for state in [
            OcrModelDownloadState::Unknown,
            OcrModelDownloadState::Checking,
            OcrModelDownloadState::Installed,
            OcrModelDownloadState::Downloading(initial_progress(FAKE, &HashMap::new())),
            OcrModelDownloadState::Unavailable("x".to_owned()),
        ] {
            assert_eq!(offered_label(&state, 150), None, "{state:?}");
        }
        assert_eq!(download_label_for_statuses(&[(&FAKE_SPEC, ExternalModelStatus::Installed)]), download_button_label(FAKE_SPEC.total_bytes()));
    }
}
