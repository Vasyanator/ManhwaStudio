/*
File: crates/ms-launcher/src/new_project/reline.rs

Purpose:
Background Reline pipeline bridge for the New Project launcher window.

Main responsibilities:
- save in-memory ribbon pages to temporary PNG files;
- list the Reline models: the installed files plus the live catalog (`ai_models::reline`), read
  on a worker; offline the list still holds what is installed;
- make the chosen model present (a missing one goes through the model job service with visible
  progress) and send its absolute path as `params.upscale.model_path`;
- stop in front of `reline.process` for a checkpoint that can run code when loaded
  (`reline_code_gate`): the question goes to the window and the worker waits for its answer;
- call the already running Python AI backend `reline.process` method;
- load processed PNG output back into ribbon pages;
- keep Reline inference and model downloads away from the egui thread.

Key structures:
- RelineController
- RelineModelCatalogController
- RelineOptions
- RelineInputImage
- RelineEvent

Notes:
This module does not start the Python AI backend. The user or settings runtime must run it
separately; failures are surfaced as backend connectivity errors. The backend downloads nothing.
The download is a job of `ms_model_store::jobs`: it outlives this window and shows in Settings.
*/

use ms_backend_ipc::{self as backend_ipc, CallError};
use ms_config as config;
use crate::new_project::reline_code_gate::{CodeModelAnswer, CodeModelRefusal, ensure_model_allowed};
use ms_model_store::controller::DownloadNotice;
use ms_model_store::display::reline_error_message;
use ms_model_store::jobs::{JobKind, JobPhase, JobProgress, JobService, JobTarget};
use ms_sysprobe::ai_models::reline::{self as model_store, RelineCatalogEntry, RelineInstalled};
use crate::new_project::ribbon::{ImportedImage, RibbonPage, build_ribbon_pages};
use ms_local_ai::backend_health::{ai_backend_offline_error, check_ai_backend_health};
use image::{ImageFormat, RgbaImage};
use ms_thread as thread;
use serde::Serialize;
use serde_json::{Value, json};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, Sender};
use web_time::{Duration, SystemTime, UNIX_EPOCH};

// Reline runs over the v2 framed transport. Endpoint labels are kept only for
// human-readable log/error messages and the display-only `backend_endpoint`.
const RELINE_ENDPOINT: &str = "/reline/process";
// Per-call timeout for the v2 framed `call`: one Reline pass can run for up to an hour on CPU.
const RELINE_PROCESS_CALL_TIMEOUT: Duration = Duration::from_secs(60 * 60);

#[derive(Clone)]
pub struct RelineInputImage {
    pub name: String,
    pub image: RgbaImage,
}

#[derive(Clone, Serialize)]
pub struct RelineOptions {
    pub reader_mode: String,
    pub upscale: RelineUpscaleOptions,
    pub sharp: RelineSharpOptions,
    pub halftone: RelineHalftoneOptions,
    pub resize: RelineResizeOptions,
    pub level: RelineLevelOptions,
    pub cvt_color: RelineCvtColorOptions,
    /// What `upscale.model_path` is resolved from; never on the wire.
    #[serde(skip)]
    pub model_choice: RelineModelChoice,
}

/// The window's model choice when no path was typed. The worker turns it into
/// `RelineUpscaleOptions::model_path` first, because the backend takes an absolute path only.
#[derive(Clone, Default)]
pub struct RelineModelChoice {
    /// Catalog model.
    pub name: String,
    /// Direct URL the user typed.
    pub url: String,
}

#[derive(Clone, Serialize)]
pub struct RelineUpscaleOptions {
    pub enabled: bool,
    /// The checkpoint the backend loads: required and absolute in a request with `enabled`. Empty
    /// in the window's options unless the user typed a path.
    pub model_path: String,
    pub tiler: String,
    pub target_scale: Option<u32>,
    pub dtype: String,
    pub exact_tiler_size: u32,
    pub allow_cpu_upscale: bool,
}

#[derive(Clone, Serialize)]
pub struct RelineSharpOptions {
    pub enabled: bool,
    pub low_input: i32,
    pub high_input: i32,
    pub gamma: f32,
    pub diapason_white: i32,
    pub diapason_black: i32,
    pub canny: bool,
    pub canny_type: String,
}

#[derive(Clone, Serialize)]
pub struct RelineHalftoneOptions {
    pub enabled: bool,
    pub dot_size: i32,
    pub angle: i32,
    pub dot_type: String,
    pub halftone_mode: String,
    pub ssaa_scale: Option<f32>,
    pub ssaa_filter: String,
    pub disable_auto_dot: bool,
}

#[derive(Clone, Serialize)]
pub struct RelineResizeOptions {
    pub enabled: bool,
    pub height: Option<u32>,
    pub width: Option<u32>,
    pub percent: Option<f32>,
    pub filter: String,
    pub gamma_correction: bool,
    pub spread: bool,
    pub spread_size: u32,
}

#[derive(Clone, Serialize)]
pub struct RelineLevelOptions {
    pub enabled: bool,
    pub low_input: i32,
    pub high_input: i32,
    pub low_output: i32,
    pub high_output: i32,
    pub gamma: f32,
}

#[derive(Clone, Serialize)]
pub struct RelineCvtColorOptions {
    pub enabled: bool,
    pub cvt_type: String,
}

#[derive(Debug)]
struct PendingReline {
    rx: Receiver<RelineWorkerEvent>,
    /// The waiting worker's answer channel while a question stands open. Dropping it, the
    /// controller's drop included, answers that nobody can be asked.
    question: Option<Sender<CodeModelAnswer>>,
}

pub struct RelineController {
    pending: Option<PendingReline>,
}

pub struct RelineSuccess {
    pub pages: Vec<RibbonPage>,
    pub processed_images: usize,
    pub backend_endpoint: String,
}

#[derive(Clone, Debug)]
pub struct RelineModelCatalogEntry {
    pub name: String,
    pub filename: String,
    pub downloaded: bool,
    /// `RelineRow::runs_code_on_load`: the row carries the warning.
    pub runs_code: bool,
}

pub enum RelineEvent {
    Progress {
        stage: String,
        current: usize,
        total: usize,
    },
    /// The checkpoint `file` can run code when loaded and its content is not trusted: the worker
    /// waits for [`RelineController::answer_code_model`].
    CodeModelQuestion {
        file: String,
    },
    /// The user declined `file`: nothing was sent to the backend, the pages are as they were.
    Declined {
        file: String,
    },
    Completed(RelineSuccess),
    Failed {
        user_message: String,
        log_message: String,
    },
    WorkerDisconnected,
}

enum RelineWorkerEvent {
    Progress {
        stage: &'static str,
        current: usize,
        total: usize,
    },
    /// See [`RelineEvent::CodeModelQuestion`]; the answer goes back through `reply`.
    CodeModelQuestion {
        file: String,
        reply: Sender<CodeModelAnswer>,
    },
    Finished(Result<RelineSuccess, RelineStop>),
}

/// Why a run ended without a result.
#[derive(Debug)]
enum RelineStop {
    Failed(RelineError),
    /// The user's choice, not a failure: see [`RelineEvent::Declined`].
    Declined { file: String },
}

impl From<RelineError> for RelineStop {
    fn from(error: RelineError) -> Self {
        Self::Failed(error)
    }
}

impl From<CodeModelRefusal> for RelineStop {
    fn from(refusal: CodeModelRefusal) -> Self {
        match refusal {
            CodeModelRefusal::Declined { file } => Self::Declined { file },
            CodeModelRefusal::NoDialog { file } => Self::Failed(RelineError {
                user_message: tf!("launcher.new_project.reline.code_model_no_dialog_error", file = file),
                log_message: format!("Reline model '{file}' can run code, is not trusted and nobody could be asked"),
            }),
            CodeModelRefusal::Unreadable { path, source } => Self::Failed(RelineError {
                user_message: tf!("launcher.new_project.reline.code_model_unreadable_error", path = path.display()),
                log_message: format!("Reline model '{}' could not be hashed: {source}", path.display()),
            }),
        }
    }
}

#[derive(Debug)]
struct RelineError {
    user_message: String,
    log_message: String,
}

#[derive(Debug)]
struct PendingRelineModelCatalog {
    rx: Receiver<RelineModelCatalogWorkerEvent>,
}

pub struct RelineModelCatalogController {
    pending: Option<PendingRelineModelCatalog>,
}

pub enum RelineModelCatalogEvent {
    /// The list, and the text saying the catalog could not be read when only the installed
    /// models are in it.
    Loaded {
        models: Vec<RelineModelCatalogEntry>,
        catalog_unavailable: Option<String>,
    },
    Failed {
        user_message: String,
        log_message: String,
    },
    WorkerDisconnected,
}

/// What the catalog worker found.
struct RelineModelList {
    models: Vec<RelineModelCatalogEntry>,
    /// User text and log detail of a catalog that could not be read.
    catalog_error: Option<(String, String)>,
}

enum RelineModelCatalogWorkerEvent {
    Finished(Result<RelineModelList, RelineError>),
}

impl RelineController {
    pub fn new() -> Self {
        Self { pending: None }
    }

    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    pub fn begin(&mut self, images: Vec<RelineInputImage>, options: RelineOptions) {
        self.pending = Some(PendingReline {
            rx: spawn_reline_worker(images, options),
            question: None,
        });
    }

    /// Answers the open [`RelineEvent::CodeModelQuestion`]: `run` loads the file and remembers its
    /// content, anything else ends the run with [`RelineEvent::Declined`]. No open question: no-op.
    pub fn answer_code_model(&mut self, run: bool) {
        let Some(reply) = self.pending.as_mut().and_then(|pending| pending.question.take()) else {
            return;
        };
        if reply.send(if run { CodeModelAnswer::Run } else { CodeModelAnswer::Cancel }).is_err() {
            ms_log::runtime_log::log_warn("[new-project] the Reline worker left before the answer about its model");
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> Option<RelineEvent> {
        let mut pending = self.pending.take()?;
        let mut last_progress = None;
        loop {
            match pending.rx.try_recv() {
                Ok(RelineWorkerEvent::Progress {
                    stage,
                    current,
                    total,
                }) => {
                    ctx.request_repaint();
                    last_progress = Some(RelineEvent::Progress {
                        stage: stage.to_string(),
                        current,
                        total,
                    });
                }
                Ok(RelineWorkerEvent::CodeModelQuestion { file, reply }) => {
                    ctx.request_repaint();
                    pending.question = Some(reply);
                    self.pending = Some(pending);
                    return Some(RelineEvent::CodeModelQuestion { file });
                }
                Ok(RelineWorkerEvent::Finished(result)) => match result {
                    Ok(success) => {
                        ctx.request_repaint();
                        return Some(RelineEvent::Completed(success));
                    }
                    Err(RelineStop::Declined { file }) => {
                        ctx.request_repaint();
                        return Some(RelineEvent::Declined { file });
                    }
                    Err(RelineStop::Failed(err)) => {
                        return Some(RelineEvent::Failed {
                            user_message: err.user_message,
                            log_message: err.log_message,
                        });
                    }
                },
                Err(mpsc::TryRecvError::Empty) => {
                    self.pending = Some(pending);
                    return last_progress;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Some(RelineEvent::WorkerDisconnected);
                }
            }
        }
    }
}

impl RelineModelCatalogController {
    pub fn new() -> Self {
        Self { pending: None }
    }

    pub fn is_loading(&self) -> bool {
        self.pending.is_some()
    }

    pub fn begin(&mut self) {
        if self.pending.is_some() {
            return;
        }
        self.pending = Some(PendingRelineModelCatalog {
            rx: spawn_reline_model_catalog_worker(),
        });
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> Option<RelineModelCatalogEvent> {
        let pending = self.pending.take()?;
        match pending.rx.try_recv() {
            Ok(RelineModelCatalogWorkerEvent::Finished(result)) => {
                ctx.request_repaint();
                match result {
                    Ok(list) => {
                        let catalog_unavailable = list.catalog_error.map(|(user_message, log_message)| {
                            ms_log::runtime_log::log_warn(format!("[new-project] the Reline catalog was not read: {log_message}"));
                            user_message
                        });
                        Some(RelineModelCatalogEvent::Loaded { models: list.models, catalog_unavailable })
                    }
                    Err(err) => Some(RelineModelCatalogEvent::Failed {
                        user_message: err.user_message,
                        log_message: err.log_message,
                    }),
                }
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.pending = Some(pending);
                None
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(RelineModelCatalogEvent::WorkerDisconnected)
            }
        }
    }
}

fn spawn_reline_model_catalog_worker() -> Receiver<RelineModelCatalogWorkerEvent> {
    let (tx, rx) = mpsc::channel();
    let tx_worker = tx.clone();
    match thread::Builder::new()
        .name("new-project-reline-models".to_string())
        .spawn(move || {
            let list = fetch_reline_model_catalog();
            if tx_worker
                .send(RelineModelCatalogWorkerEvent::Finished(Ok(list)))
                .is_err()
            {
                ms_log::runtime_log::log_warn(
                    "[new-project] failed to send Reline model catalog result to UI",
                );
            }
        }) {
        Ok(_) => {}
        Err(err) => {
            ms_log::runtime_log::log_error(format!(
                "[new-project] failed to spawn Reline model catalog worker: {err}"
            ));
            if tx
                .send(RelineModelCatalogWorkerEvent::Finished(Err(RelineError {
                    user_message: t!("launcher.new_project.reline.load_models_error").to_string(),
                    log_message: format!("failed to spawn Reline model catalog worker: {err}"),
                })))
                .is_err()
            {
                ms_log::runtime_log::log_warn(
                    "[new-project] failed to deliver Reline model catalog spawn error",
                );
            }
        }
    }
    rx
}

/// The installed models, then the live catalog: a failed catalog read costs the list its
/// undownloaded models, never the ones on disk, and says so through `catalog_error`.
fn fetch_reline_model_catalog() -> RelineModelList {
    let root = config::reline_models_dir();
    let installed = model_store::installed_models(&root);
    // Nothing can stop this read but the fetcher's own timeouts: the list is small and capped.
    let cancel = AtomicBool::new(false);
    match model_store::fetch_catalog(&cancel) {
        Ok(catalog) => RelineModelList { models: model_list_rows(&catalog, installed), catalog_error: None },
        Err(err) => RelineModelList { models: model_list_rows(&[], installed), catalog_error: Some((reline_error_message(&err), err.to_string())) },
    }
}

/// The rows the window lists: one per model, the same join the Settings pane reads.
fn model_list_rows(catalog: &[RelineCatalogEntry], installed: Vec<RelineInstalled>) -> Vec<RelineModelCatalogEntry> {
    model_store::merge_rows(catalog, installed)
        .into_iter()
        .map(|row| RelineModelCatalogEntry { runs_code: row.runs_code_on_load(), downloaded: row.installed.is_some(), name: row.entry.name, filename: row.entry.filename })
        .collect()
}

/// Maps a v2 `CallError` from a Reline call to a `RelineError`, preserving the
/// previous UX: `Error` surfaces the backend message; `Interrupted` is a
/// transient abort; `Transport` is the backend-offline path.
fn map_reline_call_error(err: CallError, endpoint: &str, what: &str) -> RelineError {
    match err {
        CallError::Error(msg) => RelineError {
            user_message: tf!("launcher.new_project.reline.backend_error", msg = msg),
            log_message: format!("Reline endpoint '{endpoint}' returned error: {msg}"),
        },
        CallError::Interrupted(msg) => RelineError {
            user_message: tf!("launcher.new_project.reline.request_aborted", what = what),
            log_message: format!("Reline endpoint '{endpoint}' interrupted: {msg}"),
        },
        CallError::Transport(msg) => RelineError {
            user_message: ai_backend_offline_error().to_string(),
            log_message: format!("Reline endpoint '{endpoint}' transport error: {msg}"),
        },
    }
}

fn spawn_reline_worker(
    images: Vec<RelineInputImage>,
    options: RelineOptions,
) -> Receiver<RelineWorkerEvent> {
    let (tx, rx) = mpsc::channel();
    let tx_worker = tx.clone();
    match thread::Builder::new()
        .name("new-project-reline".to_string())
        .spawn(move || {
            let result = run_reline(images, options, &tx_worker);
            if tx_worker.send(RelineWorkerEvent::Finished(result)).is_err() {
                ms_log::runtime_log::log_warn("[new-project] failed to send Reline result to UI");
            }
        }) {
        Ok(_) => {}
        Err(err) => {
            ms_log::runtime_log::log_error(format!(
                "[new-project] failed to spawn Reline worker: {err}"
            ));
            if tx
                .send(RelineWorkerEvent::Finished(Err(RelineStop::Failed(RelineError {
                    user_message: t!("launcher.new_project.reline.start_error").to_string(),
                    log_message: format!("failed to spawn Reline worker: {err}"),
                }))))
                .is_err()
            {
                ms_log::runtime_log::log_warn("[new-project] failed to deliver Reline spawn error");
            }
        }
    }
    rx
}

/// Turns the window's model choice into the checkpoint path the backend loads, and fills it into
/// `upscale`. A path the user typed must be absolute (the backend expands no `~`); a model on disk
/// needs nothing; anything else is looked up and handed to `download`, which returns the file.
/// `catalog` is asked only then. Blocking, the worker's thread only.
fn resolve_upscale_model(
    upscale: &mut RelineUpscaleOptions,
    choice: &RelineModelChoice,
    root: &Path,
    catalog: &dyn Fn() -> Result<Vec<RelineCatalogEntry>, RelineError>,
    download: &mut dyn FnMut(RelineCatalogEntry) -> Result<PathBuf, RelineError>,
) -> Result<(), RelineError> {
    if !upscale.enabled {
        return Ok(());
    }
    if !upscale.model_path.is_empty() {
        return require_absolute(Path::new(&upscale.model_path));
    }
    let name = choice.name.trim();
    let from_url = match choice.url.trim() {
        "" => None,
        url => Some(model_store::entry_from_url(url).ok_or_else(|| RelineError {
            user_message: tf!("launcher.new_project.reline.model_url_error", url = url),
            log_message: format!("Reline model URL has no file name: '{url}'"),
        })?),
    };
    let wanted = if name.is_empty() { from_url.as_ref().map_or("", |entry| entry.filename.as_str()) } else { name };
    if wanted.is_empty() {
        return Err(RelineError { user_message: t!("launcher.new_project.reline.no_model_error").to_string(), log_message: "Reline upscale without a model".to_string() });
    }
    let path = match model_store::find_installed(root, wanted) {
        Some(path) => path,
        None => {
            let entry = match from_url {
                Some(entry) => entry,
                None => model_store::find_catalog_entry(&catalog()?, wanted).cloned().ok_or_else(|| RelineError {
                    user_message: tf!("launcher.new_project.reline.model_not_in_catalog_error", model = wanted),
                    log_message: format!("Reline model '{wanted}' is neither installed nor in the catalog"),
                })?,
            };
            download(entry)?
        }
    };
    require_absolute(&path)?;
    upscale.model_path = path.to_str().map(str::to_owned).ok_or_else(|| RelineError {
        user_message: tf!("translation.ocr.model_path_not_utf8_error", path = path.display()),
        log_message: format!("Reline model path is not UTF-8: '{}'", path.display()),
    })?;
    Ok(())
}

/// Refuses a model path the backend would refuse: `reline.process` takes an absolute one only.
fn require_absolute(path: &Path) -> Result<(), RelineError> {
    if path.is_absolute() {
        return Ok(());
    }
    Err(RelineError {
        user_message: tf!("launcher.new_project.reline.model_path_not_absolute_error", path = path.display()),
        log_message: format!("Reline model path is not absolute: '{}'", path.display()),
    })
}

/// The catalog as the worker needs it: a failure is an error here, the model cannot be found.
fn read_catalog() -> Result<Vec<RelineCatalogEntry>, RelineError> {
    // As in `fetch_reline_model_catalog`: nothing cancels this short capped read.
    model_store::fetch_catalog(&AtomicBool::new(false)).map_err(|err| RelineError { user_message: reline_error_message(&err), log_message: err.to_string() })
}

/// One report of the model job as the window's stage and counters: bytes of the file, or the retry
/// number while the downloader waits out a network failure.
fn model_download_stage(progress: &JobProgress) -> (&'static str, usize, usize) {
    match progress.phase {
        JobPhase::Retrying { attempt, max_attempts, .. } => ("download_reline_model_retry", saturating_usize(u64::from(attempt)), saturating_usize(u64::from(max_attempts))),
        JobPhase::Downloading | JobPhase::Verifying | JobPhase::Adopting | JobPhase::WaitingForOtherDownload => ("download_reline_model", saturating_usize(progress.file_done), saturating_usize(progress.file_total.unwrap_or(0))),
    }
}

fn saturating_usize(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

/// Why a finished model job left no model, `None` when it did all it was asked.
fn download_failure(notice: Option<&DownloadNotice>) -> Option<String> {
    match notice? {
        DownloadNotice::Cancelled => Some(t!("launcher.new_project.reline.model_download_cancelled_error").to_string()),
        DownloadNotice::Failed(text) => Some(text.clone()),
        // Only pinned targets end in these.
        DownloadNotice::VerifyIntact
        | DownloadNotice::VerifyRemoved { .. }
        | DownloadNotice::VerifyCancelled
        | DownloadNotice::AdoptMismatch { .. }
        | DownloadNotice::AdoptFailed(_)
        | DownloadNotice::AdoptCancelled
        | DownloadNotice::Access { .. } => Some(t!("launcher.new_project.reline.model_download_failed_error").to_string()),
    }
}

/// Downloads `entry` through the job service and returns the checkpoint. The same model already
/// downloading (from Settings, or an earlier run) is waited for instead of refused. Blocks.
fn download_model_job(entry: RelineCatalogEntry, root: &Path, progress_tx: &Sender<RelineWorkerEvent>) -> Result<PathBuf, RelineError> {
    let service = JobService::global();
    let target = JobTarget::Reline(entry.clone());
    let key = target.key();
    let seq = match service.start(JobKind::Download, target) {
        Ok(job) => job.seq,
        Err(err) => match service.snapshot().running.filter(|running| running.job.key == key && running.job.kind == JobKind::Download) {
            Some(running) => running.job.seq,
            None => return Err(RelineError { user_message: err.user_message(), log_message: format!("Reline model job refused: {err:?}") }),
        },
    };
    let finished = service.wait_for(seq, &mut |progress| {
        let (stage, current, total) = model_download_stage(progress);
        send_progress(progress_tx, stage, current, total);
    });
    if let Some(text) = finished.as_ref().and_then(|job| download_failure(job.notice.as_ref())) {
        return Err(RelineError { log_message: format!("Reline model download of '{}' failed: {text}", entry.name), user_message: text });
    }
    // Asked of the disk: the finish can only be missing after dozens of later jobs.
    model_store::find_installed(root, &entry.filename).ok_or_else(|| RelineError {
        user_message: t!("launcher.new_project.reline.model_download_failed_error").to_string(),
        log_message: format!("Reline model '{}' is not in {} after its download", entry.filename, root.display()),
    })
}

/// Asks the window about `file` and waits for the answer. The window's controller gone, or a window
/// that never answers before it closes, is [`CodeModelAnswer::NoDialog`]: the wait ends with it.
fn ask_window_about_model(progress_tx: &Sender<RelineWorkerEvent>, file: &str) -> CodeModelAnswer {
    let (reply, answer) = mpsc::channel();
    if progress_tx.send(RelineWorkerEvent::CodeModelQuestion { file: file.to_owned(), reply }).is_err() {
        return CodeModelAnswer::NoDialog;
    }
    answer.recv().unwrap_or(CodeModelAnswer::NoDialog)
}

/// The gate in front of the backend for the resolved `upscale`: a disabled upscale loads no model,
/// whatever path it names. `store` is the `user_config` document. Blocking, may wait for the user.
fn check_upscale_model(upscale: &RelineUpscaleOptions, store: &Path, ask: &mut dyn FnMut(&str) -> CodeModelAnswer) -> Result<(), CodeModelRefusal> {
    if !upscale.enabled {
        return Ok(());
    }
    ensure_model_allowed(Path::new(&upscale.model_path), store, ask)
}

fn run_reline(
    images: Vec<RelineInputImage>,
    mut options: RelineOptions,
    progress_tx: &Sender<RelineWorkerEvent>,
) -> Result<RelineSuccess, RelineStop> {
    if images.is_empty() {
        return Err(RelineError {
            user_message: t!("launcher.new_project.open_or_download_first_error").to_string(),
            log_message: "Reline started without input images".to_string(),
        }
        .into());
    }

    check_ai_backend_health().map_err(|err| RelineError {
        user_message: t!("launcher.new_project.reline.backend_unavailable_error")
            .to_string(),
        log_message: format!("Reline backend health check failed: {err}"),
    })?;

    let total = images.len();
    send_progress(progress_tx, "prepare", 0, total);
    let models_root = config::reline_models_dir();
    let model_choice = options.model_choice.clone();
    resolve_upscale_model(&mut options.upscale, &model_choice, &models_root, &read_catalog, &mut |entry| download_model_job(entry, &models_root, progress_tx))?;
    // After the resolve: only a finished download names the final file, and before the first temp
    // file: a refusal leaves nothing behind.
    check_upscale_model(&options.upscale, &config::user_config_path(), &mut |file| ask_window_about_model(progress_tx, file))?;
    let work_dir = create_work_dir()?;
    // Display-only label: AF_UNIX socket path plus the Reline endpoint.
    let endpoint = format!(
        "{}{RELINE_ENDPOINT}",
        backend_ipc::backend_socket_path().display()
    );
    let mut processed = Vec::with_capacity(total);

    let result: Result<(), RelineError> = (|| {
        for (index, input) in images.iter().enumerate() {
            send_progress(progress_tx, "reline", index + 1, total);
            let stem = format!("{:04}_{}", index + 1, sanitize_file_stem(&input.name));
            let input_path = work_dir.join(format!("{stem}_input.png"));
            let output_path = work_dir.join(format!("{stem}_output.png"));
            save_rgba_png(&input_path, &input.image)?;
            process_one_image(&input_path, &output_path, &options)?;
            // The output is a source image of any size (an upscaled page may exceed the page
            // limits): decoded through the intake decoder; the page limits gate only the save.
            let output_image = ms_page_ops::page_decode::open_intake_image(&output_path, crate::new_project::intake_decode::admit_reserved)
                .map_err(|err| RelineError {
                    user_message: crate::new_project::intake_decode::exceeds_memory_message(&err, &input.name).unwrap_or_else(|| t!("launcher.new_project.reline.corrupt_image_error").to_string()),
                    log_message: format!(
                        "failed to decode Reline output '{}': {err}",
                        output_path.display()
                    ),
                })?
                .to_rgba8();
            processed.push(ImportedImage {
                name: input.name.clone(),
                image: image::DynamicImage::ImageRgba8(output_image),
            });
        }
        Ok(())
    })();

    if let Err(err) = fs::remove_dir_all(&work_dir) {
        ms_log::runtime_log::log_warn(format!(
            "[new-project] failed to remove Reline temp dir '{}': {err}",
            work_dir.display()
        ));
    }

    result?;
    send_progress(progress_tx, "preview", total, total);
    Ok(RelineSuccess {
        pages: build_ribbon_pages(processed),
        processed_images: total,
        backend_endpoint: endpoint,
    })
}

fn process_one_image(
    input_path: &Path,
    output_path: &Path,
    options: &RelineOptions,
) -> Result<(), RelineError> {
    let header_fields = reline_process_header(input_path, output_path, options);
    let client = backend_ipc::shared_client().map_err(|err| RelineError {
        user_message: ai_backend_offline_error().to_string(),
        log_message: format!("Reline backend offline: {err}"),
    })?;
    // `reline.process` returns the backend service result dict verbatim in the
    // response header (`status:"ok"` already guarantees `ok`); the processed PNG
    // is written to `output_path` on disk — no image bytes cross the socket.
    let (_header, _blob) = client
        .call(
            backend_ipc::protocol::METHOD_RELINE_PROCESS,
            header_fields,
            &[],
            RELINE_PROCESS_CALL_TIMEOUT,
        )
        .map_err(|err| map_reline_call_error(err, RELINE_ENDPOINT, t!("launcher.new_project.reline.processing_image_label")))?;
    if !output_path.is_file() {
        return Err(RelineError {
            user_message: t!("launcher.new_project.reline.no_output_image_error").to_string(),
            log_message: format!(
                "Reline response ok but output path is missing: '{}'",
                output_path.display()
            ),
        });
    }
    Ok(())
}

/// Builds the inline `reline.process` request header: the on-disk `image_path`
/// (required), an optional `output_path`, and the serialized `RelineOptions` as
/// `params`. No image bytes are carried — Reline reads/writes the on-disk paths.
fn reline_process_header(input_path: &Path, output_path: &Path, options: &RelineOptions) -> Value {
    json!({
        "image_path": input_path,
        "output_path": output_path,
        "params": options,
    })
}

fn save_rgba_png(path: &Path, image: &RgbaImage) -> Result<(), RelineError> {
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(image.clone())
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .map_err(|err| RelineError {
            user_message: t!("launcher.new_project.reline.prepare_png_error").to_string(),
            log_message: format!("failed to encode Reline input PNG: {err}"),
        })?;
    fs::write(path, bytes).map_err(|err| RelineError {
        user_message: t!("launcher.new_project.reline.write_temp_error").to_string(),
        log_message: format!("failed to write Reline input '{}': {err}", path.display()),
    })
}

fn create_work_dir() -> Result<PathBuf, RelineError> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!(
        "manhwastudio_reline_{}_{}",
        std::process::id(),
        millis
    ));
    fs::create_dir_all(&path).map_err(|err| RelineError {
        user_message: t!("launcher.new_project.reline.prepare_temp_dir_error").to_string(),
        log_message: format!(
            "failed to create Reline temp dir '{}': {err}",
            path.display()
        ),
    })?;
    Ok(path)
}

fn send_progress(
    progress_tx: &Sender<RelineWorkerEvent>,
    stage: &'static str,
    current: usize,
    total: usize,
) {
    if progress_tx
        .send(RelineWorkerEvent::Progress {
            stage,
            current,
            total,
        })
        .is_err()
    {
        ms_log::runtime_log::log_warn("[new-project] failed to send Reline progress to UI");
    }
}

fn sanitize_file_stem(name: &str) -> String {
    let stem = Path::new(name)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("image");
    let sanitized: String = stem
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "image".to_string()
    } else {
        sanitized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_options() -> RelineOptions {
        RelineOptions {
            reader_mode: "default".to_string(),
            upscale: RelineUpscaleOptions {
                enabled: false,
                model_path: String::new(),
                tiler: "tiler".to_string(),
                target_scale: None,
                dtype: "fp16".to_string(),
                exact_tiler_size: 0,
                allow_cpu_upscale: false,
            },
            sharp: RelineSharpOptions {
                enabled: false,
                low_input: 0,
                high_input: 255,
                gamma: 1.0,
                diapason_white: 0,
                diapason_black: 0,
                canny: false,
                canny_type: "type".to_string(),
            },
            halftone: RelineHalftoneOptions {
                enabled: false,
                dot_size: 1,
                angle: 0,
                dot_type: "type".to_string(),
                halftone_mode: "mode".to_string(),
                ssaa_scale: None,
                ssaa_filter: "filter".to_string(),
                disable_auto_dot: false,
            },
            resize: RelineResizeOptions {
                enabled: false,
                height: None,
                width: None,
                percent: None,
                filter: "filter".to_string(),
                gamma_correction: false,
                spread: false,
                spread_size: 0,
            },
            level: RelineLevelOptions {
                enabled: false,
                low_input: 0,
                high_input: 255,
                low_output: 0,
                high_output: 255,
                gamma: 1.0,
            },
            cvt_color: RelineCvtColorOptions {
                enabled: false,
                cvt_type: "type".to_string(),
            },
            model_choice: RelineModelChoice::default(),
        }
    }

    #[test]
    fn reline_process_header_carries_paths_and_params() {
        let header = reline_process_header(
            Path::new("/tmp/in.png"),
            Path::new("/tmp/out.png"),
            &sample_options(),
        );
        assert_eq!(
            header.get("image_path").and_then(Value::as_str),
            Some("/tmp/in.png")
        );
        assert_eq!(
            header.get("output_path").and_then(Value::as_str),
            Some("/tmp/out.png")
        );
        // `params` mirrors the serialized RelineOptions (RelineOptions: Serialize).
        let params = header.get("params").expect("params present");
        assert_eq!(
            params.get("reader_mode").and_then(Value::as_str),
            Some("default")
        );
        assert_eq!(
            params
                .get("upscale")
                .and_then(|u| u.get("enabled"))
                .and_then(Value::as_bool),
            Some(false)
        );
    }

    fn upscale(path: &str) -> RelineUpscaleOptions {
        let mut upscale = sample_options().upscale;
        upscale.enabled = true;
        path.clone_into(&mut upscale.model_path);
        upscale
    }

    fn choice(name: &str, url: &str) -> RelineModelChoice {
        RelineModelChoice { name: name.to_string(), url: url.to_string() }
    }

    fn no_catalog() -> Result<Vec<RelineCatalogEntry>, RelineError> {
        panic!("the catalog must not be read here")
    }

    fn catalog_with_model() -> Result<Vec<RelineCatalogEntry>, RelineError> {
        Ok(vec![RelineCatalogEntry { name: "4x_model".to_string(), filename: "4x_model.tar.xz".to_string(), url: Some("https://bucket.invalid/4x_model.tar.xz".to_string()), source_page: None, size: Some(9) }])
    }

    fn no_download(entry: RelineCatalogEntry) -> Result<PathBuf, RelineError> {
        panic!("nothing to download, asked for {}", entry.name)
    }

    fn temp_root() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("ms-launcher-reline-").tempdir_in(std::env::temp_dir()).expect("a temp dir")
    }

    /// The contract of protocol v26: the name and the URL never reach the backend.
    #[test]
    fn the_wire_carries_the_model_path_only() {
        let mut options = sample_options();
        options.upscale = upscale("/models/model.pth");
        options.model_choice = choice("model", "https://bucket.invalid/model.pth");
        let header = reline_process_header(Path::new("/tmp/in.png"), Path::new("/tmp/out.png"), &options);
        let wire = &header["params"]["upscale"];
        assert_eq!(wire["model_path"], json!("/models/model.pth"));
        assert!(wire.get("model_name").is_none() && wire.get("model_url").is_none(), "{wire}");
    }

    #[test]
    fn a_typed_path_and_a_disabled_upscale_stay_as_they_are() {
        let root = temp_root();
        let typed_path = root.path().join("mine.pth");
        let typed_path = typed_path.to_str().expect("a UTF-8 temp path");
        let mut typed = upscale(typed_path);
        resolve_upscale_model(&mut typed, &choice("ignored", ""), root.path(), &no_catalog, &mut no_download).expect("nothing to resolve");
        assert_eq!(typed.model_path, typed_path);

        let mut off = upscale("");
        off.enabled = false;
        resolve_upscale_model(&mut off, &choice("model", ""), root.path(), &no_catalog, &mut no_download).expect("nothing to resolve");
        assert!(off.model_path.is_empty());
    }

    /// The backend expands no `~` and takes no relative path: refused here, with a clear text.
    #[test]
    fn a_typed_path_that_is_not_absolute_is_refused() {
        let root = temp_root();
        for path in ["~/models/mine.pth", "models/mine.pth"] {
            let err = resolve_upscale_model(&mut upscale(path), &RelineModelChoice::default(), root.path(), &no_catalog, &mut no_download).expect_err("refused");
            assert_eq!(err.user_message, tf!("launcher.new_project.reline.model_path_not_absolute_error", path = path));
        }
    }

    #[test]
    fn an_installed_model_goes_out_by_its_path_without_any_request() {
        let root = temp_root();
        let file = root.path().join("4x_model.pth");
        fs::write(&file, b"weights").expect("the fixture");
        let mut wanted = upscale("");
        resolve_upscale_model(&mut wanted, &choice("4x_model", ""), root.path(), &no_catalog, &mut no_download).expect("installed");
        assert_eq!(wanted.model_path, file.to_str().expect("a UTF-8 temp path"));
    }

    #[test]
    fn a_missing_model_is_downloaded_first_and_then_named_by_its_file() {
        let root = temp_root();
        let mut wanted = upscale("");
        let mut asked = Vec::new();
        resolve_upscale_model(&mut wanted, &choice("4x_model", ""), root.path(), &catalog_with_model, &mut |entry| {
            asked.push(entry.filename.clone());
            Ok(root.path().join("4x_model.pth"))
        })
        .expect("downloaded");
        assert_eq!(asked, ["4x_model.tar.xz"]);
        assert!(wanted.model_path.ends_with("4x_model.pth"), "{}", wanted.model_path);
    }

    #[test]
    fn a_typed_url_downloads_without_the_catalog() {
        let root = temp_root();
        let mut wanted = upscale("");
        let mut asked = Vec::new();
        resolve_upscale_model(&mut wanted, &choice("", "https://bucket.invalid/deep/typed.pth"), root.path(), &no_catalog, &mut |entry| {
            asked.push(entry.url.clone());
            Ok(root.path().join("typed.pth"))
        })
        .expect("downloaded");
        assert_eq!(asked, [Some("https://bucket.invalid/deep/typed.pth".to_string())]);
    }

    #[test]
    fn a_model_nobody_knows_is_refused_by_name() {
        let root = temp_root();
        let mut wanted = upscale("");
        let err = resolve_upscale_model(&mut wanted, &choice("unknown", ""), root.path(), &catalog_with_model, &mut no_download).expect_err("refused");
        assert_eq!(err.user_message, tf!("launcher.new_project.reline.model_not_in_catalog_error", model = "unknown"));

        let mut none = upscale("");
        let err = resolve_upscale_model(&mut none, &RelineModelChoice::default(), root.path(), &no_catalog, &mut no_download).expect_err("refused");
        assert_eq!(err.user_message, t!("launcher.new_project.reline.no_model_error"));
    }

    #[test]
    fn the_model_list_marks_downloaded_and_keeps_local_files_offline() {
        let installed = |name: &str| RelineInstalled { name: name.to_string(), path: Path::new("/models").join(format!("{name}.pth")), bytes: 1 };
        let catalog = catalog_with_model().expect("the fixture");
        let rows = model_list_rows(&catalog, vec![installed("4x_model")]);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].downloaded);
        assert_eq!(rows[0].filename, "4x_model.tar.xz");

        let offline = model_list_rows(&[], vec![installed("mine")]);
        assert_eq!((offline[0].name.as_str(), offline[0].filename.as_str(), offline[0].downloaded), ("mine", "mine.pth", true));
    }

    #[test]
    fn the_model_list_says_which_files_run_code() {
        let installed = |file: &str| RelineInstalled { name: "4x_model".to_string(), path: Path::new("/models").join(file), bytes: 1 };
        let catalog = catalog_with_model().expect("the fixture");
        assert!(!model_list_rows(&catalog, Vec::new())[0].runs_code, "an archive of unknown content");
        assert!(!model_list_rows(&catalog, vec![installed("4x_model.pth")])[0].runs_code);
        assert!(model_list_rows(&catalog, vec![installed("4x_model.pt")])[0].runs_code, "decided on the final file");
    }

    #[test]
    fn a_disabled_upscale_loads_nothing_so_nothing_is_asked() {
        let root = temp_root();
        let mut off = upscale(root.path().join("absent.pt").to_str().expect("a UTF-8 temp path"));
        off.enabled = false;
        check_upscale_model(&off, &root.path().join("user_config.json"), &mut |file| panic!("{file}")).expect("no gate");
    }

    /// A typed path and a resolved catalog or URL model reach the gate the same way.
    #[test]
    fn an_enabled_upscale_of_a_pt_goes_through_the_gate() {
        let root = temp_root();
        let file = root.path().join("typed.pt");
        fs::write(&file, b"weights").expect("the fixture");
        let wanted = upscale(file.to_str().expect("a UTF-8 temp path"));
        let refused = check_upscale_model(&wanted, &root.path().join("user_config.json"), &mut |_| CodeModelAnswer::Cancel).expect_err("refused");
        assert!(matches!(RelineStop::from(refused), RelineStop::Declined { file } if file == "typed.pt"));
    }

    /// A flow without a dialog gets a typed error saying where to allow the file, never a run.
    #[test]
    fn a_refusal_without_a_dialog_says_to_run_it_in_the_window() {
        let stop = RelineStop::from(CodeModelRefusal::NoDialog { file: "typed.pt".to_string() });
        let RelineStop::Failed(err) = stop else { panic!("{stop:?}") };
        assert_eq!(err.user_message, tf!("launcher.new_project.reline.code_model_no_dialog_error", file = "typed.pt"));
    }

    #[test]
    fn the_question_waits_for_the_window_and_a_dropped_window_ends_the_wait() {
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || ask_window_about_model(&tx, "model.pt"));
        let Ok(RelineWorkerEvent::CodeModelQuestion { file, reply }) = rx.recv() else { panic!("no question") };
        assert_eq!(file, "model.pt");
        reply.send(CodeModelAnswer::Run).expect("the worker waits");
        assert_eq!(worker.join().expect("the worker"), CodeModelAnswer::Run);

        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || ask_window_about_model(&tx, "model.pt"));
        let question = rx.recv().expect("the question");
        drop(question);
        assert_eq!(worker.join().expect("the worker"), CodeModelAnswer::NoDialog);
    }

    #[test]
    fn the_controller_answers_an_open_question_once_and_closing_it_refuses() {
        let (reply, answer) = mpsc::channel();
        let (_tx, rx) = mpsc::channel();
        let mut controller = RelineController { pending: Some(PendingReline { rx, question: Some(reply) }) };
        controller.answer_code_model(false);
        assert_eq!(answer.try_recv().ok(), Some(CodeModelAnswer::Cancel));
        controller.answer_code_model(true);
        assert!(answer.try_recv().is_err(), "no second answer");

        let (reply, answer) = mpsc::channel::<CodeModelAnswer>();
        let (_tx, rx) = mpsc::channel();
        drop(RelineController { pending: Some(PendingReline { rx, question: Some(reply) }) });
        assert!(answer.recv().is_err(), "a closed window answers nothing, so the worker stops");
    }

    #[test]
    fn job_progress_reads_as_a_window_stage() {
        let progress = JobProgress { file_index: 0, file_count: 1, file_path: "m.pth".into(), phase: JobPhase::Downloading, file_done: 5, file_total: Some(9), total_done: 5, total_bytes: None };
        assert_eq!(model_download_stage(&progress), ("download_reline_model", 5, 9));
        let retry = JobProgress { phase: JobPhase::Retrying { attempt: 2, max_attempts: 8, delay_secs: 4 }, ..progress };
        assert_eq!(model_download_stage(&retry), ("download_reline_model_retry", 2, 8));
    }

    #[test]
    fn a_failed_or_cancelled_job_is_an_error_and_a_clean_one_is_not() {
        assert_eq!(download_failure(None), None);
        assert_eq!(download_failure(Some(&DownloadNotice::Failed("boom".to_string()))).as_deref(), Some("boom"));
        assert_eq!(download_failure(Some(&DownloadNotice::Cancelled)).as_deref(), Some(t!("launcher.new_project.reline.model_download_cancelled_error")));
    }

    #[test]
    fn map_reline_call_error_maps_each_variant() {
        let err =
            map_reline_call_error(CallError::Error("boom".to_string()), "/reline/process", "x");
        assert_eq!(
            err.user_message,
            tf!("launcher.new_project.reline.backend_error", msg = "boom"),
        );

        let err = map_reline_call_error(
            CallError::Interrupted("c".to_string()),
            "/reline/process",
            "x",
        );
        assert_eq!(
            err.user_message,
            tf!("launcher.new_project.reline.request_aborted", what = "x"),
        );

        let err = map_reline_call_error(
            CallError::Transport("dead".to_string()),
            "/reline/process",
            "x",
        );
        assert_eq!(err.user_message, ai_backend_offline_error());
    }
}
