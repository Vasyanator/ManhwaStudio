/*
FILE OVERVIEW: crates/ms-sysprobe/src/ai_models.rs
Application-managed AI model resolver and lazy Hugging Face downloader.

Main responsibilities:
- Resolve the ManhwaStudio_AI_Models file layout (the file tables are `registry::MainRepoEntry`
  statics) for Rust callers: `ensure_main_repo_entry` and its thin `ensure_*` wrappers.
- `main_repo_status` / `main_repo_on_disk_bytes` (stat-only, worker threads), `main_repo_own_paths`
  and
  `main_repo_manifest_size` (the generated size listing `ai_models/main_repo_manifest.json`).
- `delete_main_repo_entry`: removes one entry's files and the hidden entries only it needed.
- Download missing files of the `main` revision directly into ManhwaStudio_AI_Models (no HF
  cache blobs or symlinks) through `ms_download::fetch_verified` (`Expected::Announced`):
  `<file>.part` staging next to the target, HTTP `Range` resume, retry with capped backoff,
  connect/read timeouts, cancel, size verified against the server's announcement,
  fsync + rename on success.
- `EnsureCtx` (cancel flag + progress sink), `ModelDownloadEvent` / `ModelDownloadPhase`
  (per-file progress, waits and retries) and `ModelEnsureError` (`Cancelled` / localized
  `Failed`): the contract every `ensure_*` shares.
- Return concrete local paths for Rust model initialization code.

- Mount the `external` (pinned third-party model downloader), `external_catalog`,
  `easyocr`, `hf_url` (Hugging Face resolve URLs), `hf_access` (gated-repository access
  probe), `registry` (the model tree), `store_revision`, `disk_usage`, `reline` and `waifu2x`
  submodules; see `ai_models/MODULE_README.md`.

Notes:
- Third-party models (EasyOCR, Surya, SDXL configs, Baberu, PaddleOCR-VL) are the pinned
  `external` catalog, not this main-repository resolver.
- Callers must invoke this from worker/background code, not the GUI thread.
- The main repository is not pinned (`main`): a file is published once exactly the
  announced number of bytes is staged, its `.part` resumes only while the server names the
  same object (`ms_download` identity binding: the LFS sha256 / git-blob ETag of the first
  response), and an LFS sha256 the server announces is checked before publishing. The one
  pinned file is LaMa-MPE (`LAMA_MPE_SIZE` / `LAMA_MPE_SHA256`, `registry::LAMA_MPE`), trusted
  without hashing only through its `<file>.verified.json` marker (unix: dev + inode + mtime +
  ctime, ctime older than the marker; elsewhere hashed on every call). Requests carry no Hugging
  Face token (the repository is public).
- One download per file per process: each missing file is fetched under the busy id
  `ai-models:<absolute local path>`; a second caller waits (cancellable), then finds the
  file present. Presence is "non-empty regular file".
*/

// The HTTP download stack is native-only (`ureq` is compiled out on wasm); the resolver
// keeps its public signatures on both targets and stubs the actual download on the web
// build.
#[cfg(not(target_arch = "wasm32"))]
use std::fs;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, PoisonError};
use std::sync::atomic::AtomicBool;

#[cfg(not(target_arch = "wasm32"))]
use hf_url::hf_resolve_url;
#[cfg(not(target_arch = "wasm32"))]
use ms_download::busy::BusyGuard;
#[cfg(not(target_arch = "wasm32"))]
use ms_download::resumable::{RangeFetcher, ResumableFetch, RetryPolicy, StreamEvent};
#[cfg(all(not(target_arch = "wasm32"), not(test)))]
use ms_download::resumable::UreqFetcher;
#[cfg(not(target_arch = "wasm32"))]
use ms_download::{DownloadError, Expected, FileEvent, FileRequest, fetch_verified};
use registry::{MainRepoEntry, PADDLE_LANGUAGES, PaddleLanguageSpec};

/// Pinned external (third-party) model downloader and status probe; see `ai_models/MODULE_README.md`.
pub mod external;
/// The pinned external-model catalog (Baberu OCR, PaddleOCR-VL variants, Surya, SDXL).
pub mod external_catalog;
/// EasyOCR: language normalization, recognizer choice (easyocr 1.7.2 mirror) and the pinned
/// per-script specs in one shared directory.
pub mod easyocr;
/// Hugging Face resolve URLs of both downloaders (`HF_ENDPOINT` honoured, no home directory).
#[cfg(not(target_arch = "wasm32"))]
mod hf_url;
/// Gated Hugging Face repository access: the Hub's auth-check probe and the typed
/// per-repository state (`HfAccess`) of the pinned catalog's gated sources.
pub mod hf_access;
/// The model tree (Type -> Model -> Part -> Variant) and the main-repository file tables.
pub mod registry;
/// Process-wide revision of the on-disk model store.
pub mod store_revision;
pub mod disk_usage;
/// Seed by pin: a missing file reuses a catalog twin already on disk.
pub mod seed;
/// Reline upscaling models: the live catalog, the installed files, download and delete.
#[cfg(not(target_arch = "wasm32"))]
pub mod reline;
/// The waifu2x package: its pin, probe, install and delete.
pub mod waifu2x;
/// Tests of the main-repository downloader, its `ensure_*` and its status probes.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod main_repo_tests;

pub const HF_OWNER: &str = "Vasyanator2";
pub const HF_REPO_NAME: &str = "ManhwaStudio_AI_Models";
/// Revision of the app-managed repository the downloader resolves (unpinned branch).
#[cfg(not(target_arch = "wasm32"))]
const HF_REVISION: &str = "main";
/// Log prefix of the main-repository downloader.
#[cfg(not(target_arch = "wasm32"))]
const LOG_TAG: &str = "[ai-models]";

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum MangaOcrOnnxModel {
    Base,
    Model2025,
}

/// Cancel switch and progress sink of one `ensure_*` call.
///
/// `cancel` is polled before every file, during the wait for another download of the same
/// file, before every request, after every read and every 100 ms of a retry backoff; setting
/// it ends the call with [`ModelEnsureError::Cancelled`] and keeps the staged `.part` for a
/// later resume. `progress` is called on the calling (worker) thread.
pub struct EnsureCtx<'a> {
    /// Set by the caller's Stop / supersede / drop path.
    pub cancel: &'a AtomicBool,
    /// Receives the download events of the call (nothing when every file is present),
    /// thinned per [`progress_due`]: every phase change, then every
    /// [`PROGRESS_STEP_BYTES`] of a transfer and its last byte.
    pub progress: &'a mut dyn FnMut(&ModelDownloadEvent),
}

/// One progress report of a model-file download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDownloadEvent {
    /// Repository path of the file (e.g. `ONNX/PaddleOCR/detection/v5/det.onnx`).
    pub file: String,
    /// 0-based index of `file` among the files this call downloads.
    pub file_index: usize,
    /// Number of files this call downloads (present files are not counted).
    pub file_count: usize,
    /// What the download is doing.
    pub phase: ModelDownloadPhase,
    /// Bytes of `file` staged so far.
    pub staged: u64,
    /// Size of `file` as announced by the server, `None` until known.
    pub total: Option<u64>,
}

/// Phase of a [`ModelDownloadEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelDownloadPhase {
    /// Another download in this process is fetching the same file; waiting for it.
    WaitingForOtherDownload,
    /// Bytes are arriving.
    Downloading,
    /// A transient failure: waiting `delay_secs` before retry `attempt` of `max_attempts`
    /// (progress, not a failure).
    Retrying { attempt: u32, max_attempts: u32, delay_secs: u64 },
}

/// Transfer progress granularity of [`EnsureCtx::progress`]: one `Downloading` event per this
/// many staged bytes (a read is at most 128 KiB, so an unthinned stream floods a UI channel).
pub const PROGRESS_STEP_BYTES: u64 = 1024 * 1024;

/// Whether an event of `phase` at `staged` (of `total`) is reported, given the last reported
/// `(phase, staged)` of the same file: always on a phase change (including a new retry delay),
/// a restart (fewer bytes) or the last byte; otherwise once per [`PROGRESS_STEP_BYTES`].
#[must_use]
pub fn progress_due(last: Option<(ModelDownloadPhase, u64)>, phase: ModelDownloadPhase, staged: u64, total: Option<u64>) -> bool {
    match last {
        None => true,
        Some((last_phase, last_staged)) => {
            last_phase != phase
                || staged < last_staged
                || total == Some(staged)
                || staged.saturating_sub(last_staged) >= PROGRESS_STEP_BYTES
        }
    }
}

/// Failure of an `ensure_*` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelEnsureError {
    /// The caller's cancel flag was set; nothing was published, staged bytes are kept.
    Cancelled,
    /// The files could not be made present; the payload is the localized user-facing text.
    Failed(String),
}

/// Ensures the shared PaddleOCR detector (`det.onnx` + its config) and returns `det.onnx`.
///
/// # Errors
/// [`ModelEnsureError`]; worker thread only (may download).
pub fn ensure_paddle_ocr_detector(models_root: &Path, ctx: &mut EnsureCtx<'_>) -> Result<PathBuf, ModelEnsureError> {
    ensure_main_repo_entry(models_root, &registry::PADDLE_DETECTOR, ctx)?;
    Ok(models_root.join(registry::PADDLE_DET_ONNX))
}

/// Local paths of the PaddleOCR model files for one language: the shared detector
/// model, the per-language recognizer, and its character dictionary.
///
/// Returned by [`ensure_paddle_ocr_full`] so native callers can build a
/// `PaddleOcrEngine` without re-deriving the on-disk layout.
#[derive(Debug, Clone)]
pub struct PaddleOcrModelPaths {
    /// Shared DB text-detection model (`det.onnx`).
    pub det: PathBuf,
    /// Per-language recognizer model (`rec.onnx`).
    pub rec: PathBuf,
    /// Per-language character dictionary (`dict.txt`).
    pub dict: PathBuf,
}

/// Ensures every PaddleOCR file for `model_key` (shared detector + per-language
/// recognizer + dictionary) is present locally, downloading missing ones, and
/// returns their resolved on-disk paths.
///
/// `model_key` is a PaddleOCR language key (see `registry::PADDLE_LANGUAGES` / the alias
/// map in `paddle_language_spec`).
///
/// # Errors
/// [`ModelEnsureError`]; worker thread only (may download). An unknown `model_key` is
/// `Failed` naming it (logged), before anything is fetched.
pub fn ensure_paddle_ocr_full(models_root: &Path, model_key: &str, ctx: &mut EnsureCtx<'_>) -> Result<PaddleOcrModelPaths, ModelEnsureError> {
    let spec = paddle_language_spec(model_key).map_err(UnknownModelKey::into_ensure_error)?;
    ensure_main_repo_entry(models_root, spec.entry, ctx)?;
    Ok(PaddleOcrModelPaths {
        det: models_root.join(registry::PADDLE_DET_ONNX),
        rec: models_root.join(spec.rec),
        dict: models_root.join(spec.dict),
    })
}

/// Ensures the MangaOCR ONNX export `model` and returns its directory.
///
/// # Errors
/// [`ModelEnsureError`]; worker thread only (may download).
pub fn ensure_manga_ocr_onnx(models_root: &Path, model: MangaOcrOnnxModel, ctx: &mut EnsureCtx<'_>) -> Result<PathBuf, ModelEnsureError> {
    let (dir_name, entry) = match model {
        MangaOcrOnnxModel::Base => ("base", &registry::MANGA_OCR_BASE_ONNX),
        MangaOcrOnnxModel::Model2025 => ("2025", &registry::MANGA_OCR_2025_ONNX),
    };
    ensure_main_repo_entry(models_root, entry, ctx)?;
    Ok(models_root.join("ONNX").join("MangaOCR").join(dir_name))
}

pub fn manga_ocr_model_from_key(model_key: &str) -> Option<MangaOcrOnnxModel> {
    match model_key.trim().to_ascii_lowercase().as_str() {
        "base" | "base_onnx" | "basic" | "default" | "mangaocr_base" | "manga_ocr_base" => {
            Some(MangaOcrOnnxModel::Base)
        }
        "2025" | "2025_onnx" | "mangaocr_2025" | "manga_ocr_2025" => {
            Some(MangaOcrOnnxModel::Model2025)
        }
        _ => None,
    }
}

/// Ensures the ComicTextDetector Torch checkpoint and returns its path.
///
/// # Errors
/// [`ModelEnsureError`]; worker thread only (may download).
pub fn ensure_comic_text_detector_torch(models_root: &Path, ctx: &mut EnsureCtx<'_>) -> Result<PathBuf, ModelEnsureError> {
    ensure_main_repo_entry(models_root, &registry::COMIC_TEXT_DETECTOR, ctx)?;
    Ok(models_root.join(registry::COMIC_TEXT_DETECTOR_REMOTE))
}

/// Ensures the AOT inpainting checkpoint and returns its path.
///
/// # Errors
/// [`ModelEnsureError`]; worker thread only (may download).
pub fn ensure_aot(models_root: &Path, ctx: &mut EnsureCtx<'_>) -> Result<PathBuf, ModelEnsureError> {
    ensure_main_repo_entry(models_root, &registry::AOT, ctx)?;
    Ok(models_root.join(registry::AOT_REMOTE))
}

/// Exact size of the LaMa-MPE checkpoint in bytes. The main-repository copy is byte-identical
/// to the upstream manga-image-translator `beta-0.3` release asset (verified when pinned).
pub const LAMA_MPE_SIZE: u64 = 108_580_583;
/// Lowercase sha256 of the LaMa-MPE checkpoint: the one Rust owner of this value (the backend
/// keeps its own load-time check in `modules/ai_backend/inpaint/lama_mpe.py`).
pub const LAMA_MPE_SHA256: &str = "d625aa1b3e0d0408acfd6928aa84f005867aa8dbb9162480346a4e20660786cc";

/// Ensures the LaMa-MPE checkpoint is present AND is the pinned file ([`LAMA_MPE_SIZE`] +
/// [`LAMA_MPE_SHA256`]), re-downloading a wrong or truncated one, and returns its path.
///
/// Fast path (stat only, no hashing, unix only): the file has the pinned size and its
/// verified-marker sidecar (`<file>.verified.json`, see [`VerifiedMarker`] for the trust
/// boundary) records the pin together with the file's current device, inode, mtime and
/// ctime. Otherwise the file is hashed (worker thread) and kept if it matches, or downloaded
/// again; the marker is then rewritten.
///
/// # Errors
/// [`ModelEnsureError`]; worker thread only (may hash 100 MB and download).
pub fn ensure_lama_mpe(models_root: &Path, ctx: &mut EnsureCtx<'_>) -> Result<PathBuf, ModelEnsureError> {
    ensure_main_repo_entry(models_root, &registry::LAMA_MPE, ctx)?;
    Ok(models_root.join(registry::LAMA_MPE_REMOTE))
}

/// Ensures the LaMa-v2 config plus the checkpoint `model_file_name` and returns the checkpoint
/// path.
///
/// # Errors
/// [`ModelEnsureError`]; worker thread only (may download). A name that is not a LaMa-v2
/// checkpoint is `Failed` naming it (logged), before anything is fetched.
pub fn ensure_lama_model(models_root: &Path, model_file_name: &str, ctx: &mut EnsureCtx<'_>) -> Result<PathBuf, ModelEnsureError> {
    let (entry, remote) = canonical_lama_checkpoint(model_file_name).map_err(UnknownModelKey::into_ensure_error)?;
    ensure_main_repo_entry(models_root, entry, ctx)?;
    Ok(models_root.join(remote))
}

/// Makes `entry` present under `models_root`: a pinned entry is verified against its pin (see
/// [`ensure_lama_mpe`]), any other one needs its `requires` files and its own to be non-empty
/// regular files, and the missing ones are fetched in that order. What the model manager's
/// explicit download runs, and the one body of every `ensure_*` wrapper.
///
/// Holds the read side of the main-repository transaction lock for the whole call, `requires`
/// included: a delete between two of its files could otherwise remove a `requires` file and leave
/// this call answering `Ok` for an entry that cannot run. It takes the lock once, here: nothing
/// below calls it again.
///
/// # Errors
/// [`ModelEnsureError`]; worker thread only (may hash and download).
pub fn ensure_main_repo_entry(models_root: &Path, entry: &MainRepoEntry, ctx: &mut EnsureCtx<'_>) -> Result<(), ModelEnsureError> {
    // A poisoned lock guards no data: only a panic elsewhere, nothing to recover.
    let _transaction = main_repo_transaction_lock().read().unwrap_or_else(PoisonError::into_inner); // RAII: held until return
    match entry.pin {
        Some(pin) => entry.files.iter().try_for_each(|remote| ensure_pinned_remote_file(models_root, remote, pin.size, pin.sha256, ctx)),
        None => ensure_remote_files(models_root, &entry.files_with_requires(), ctx),
    }
}

/// One main-repository ensure or delete at a time per kind: any number of ensures hold the read
/// side, a delete the write side. Per-file busy keys alone leave a gap between two files of one
/// ensure. Coarse on purpose: a delete refused while a download runs is the whole cost.
#[cfg(not(all(test, not(target_arch = "wasm32"))))]
static MAIN_REPO_TRANSACTION: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// The transaction lock (see [`MAIN_REPO_TRANSACTION`]).
#[cfg(not(all(test, not(target_arch = "wasm32"))))]
fn main_repo_transaction_lock() -> &'static std::sync::RwLock<()> {
    &MAIN_REPO_TRANSACTION
}

// Tests run in parallel and each uses its own root, so each thread gets its own lock.
#[cfg(all(not(target_arch = "wasm32"), test))]
use main_repo_tests::main_repo_transaction_lock;

/// Stat-only install state of one main-repository entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainRepoStatus {
    /// Its own files and everything it `requires` are present.
    Present,
    /// Some of its OWN bytes are on disk, but the entry cannot run yet: a file or a `requires`
    /// file is missing. An entry whose own files are all absent is never `Partial`, whatever
    /// its `requires` hold, so one shared detector does not mark every recognizer as started.
    Partial {
        /// [`main_repo_on_disk_bytes`] of the entry.
        bytes_on_disk: u64,
        /// How many of its own files are present.
        files_present: usize,
    },
    /// None of its own bytes are on disk.
    Missing,
}

/// The stat-only install state of `entry` under `models_root` (pass `ms_config::models_dir()`).
///
/// A file is present when it is a non-empty regular file, or for a pinned entry a regular file
/// of the pinned size. Hashes nothing and never touches the network; still filesystem I/O, so
/// worker threads only, never the GUI thread.
#[must_use]
pub fn main_repo_status(models_root: &Path, entry: &MainRepoEntry) -> MainRepoStatus {
    if main_repo_entry_complete(models_root, entry) {
        return MainRepoStatus::Present;
    }
    let files_present = entry.files.iter().filter(|remote| main_repo_file_present(models_root, entry, remote)).count();
    let bytes_on_disk = main_repo_on_disk_bytes(models_root, entry);
    if files_present == 0 && bytes_on_disk == 0 {
        MainRepoStatus::Missing
    } else {
        MainRepoStatus::Partial { bytes_on_disk, files_present }
    }
}

/// Bytes `entry`'s OWN files occupy under `models_root`: each regular file, its `.part` and its
/// `.verified.json`. The `requires` entries are not counted, so a sum over entries counts a
/// shared file once. Stat-only; worker threads only, never the GUI thread.
#[must_use]
pub fn main_repo_on_disk_bytes(models_root: &Path, entry: &MainRepoEntry) -> u64 {
    main_repo_own_paths(models_root, entry).iter().fold(0_u64, |total, path| total.saturating_add(external::file_len(path).unwrap_or(0)))
}

/// Every path where `entry`'s OWN bytes can lie under `models_root`: each file, its `.part` and its
/// `.verified.json`. The paths need not exist. Touches no file, so any thread may call it.
#[must_use]
pub fn main_repo_own_paths(models_root: &Path, entry: &MainRepoEntry) -> Vec<PathBuf> {
    entry
        .files
        .iter()
        .flat_map(|remote| {
            let local = models_root.join(remote);
            let (staged, verified) = (part_path_for(&local), verified_marker_path(&local));
            [Some(local), staged, Some(verified)]
        })
        .flatten()
        .collect()
}

/// Deletes `entry` from `models_root`: every file of it with its `.part`, the `.part`'s identity
/// sidecar and its `.verified.json`, then each entry in its `requires` that is NOT a registry
/// leaf and that no other entry with bytes on disk requires (the last LaMa-v2 checkpoint takes the
/// hidden config with it; the Paddle detector is a leaf of its own and stays), then the
/// directories that became empty. Idempotent; no tombstone: `ensure_*` downloads a deleted file
/// again on use, by design.
///
/// Before any file changes: the write side of the transaction lock and the busy id of every file
/// (the one a download of it takes) are claimed, every directory below `models_root` on the way is
/// checked for links, the hook runs, and the claim is taken again. The hook runs between two
/// claims, never under one: a load blocked in an ensure by a held lock could be just what the
/// hook is waiting for. So `Busy`, `Symlinked` and `Unload` leave every file alone, though a `Busy`
/// of the second claim comes after an unload. A claim is one attempt: a transfer can take hours,
/// which no delete should wait for. A final-file link is removed as a link. Blocking, worker
/// threads only; bumps `store_revision`.
///
/// # Errors
/// [`DeleteError::Busy`], [`DeleteError::Symlinked`], [`DeleteError::Unload`]; `InUse` / `Io` for
/// the first failure after every other file of `entry` was tried, its `requires` left alone. On
/// wasm always `Unsupported`.
#[cfg(not(target_arch = "wasm32"))]
pub fn delete_main_repo_entry(models_root: &Path, entry: &MainRepoEntry) -> Result<external::DeleteReport, external::DeleteError> {
    delete_main_repo_with(models_root, entry, external::before_delete_hook())
}

/// Web build: there is no blocking file job here, so a delete is rejected explicitly.
///
/// # Errors
/// Always `DeleteError::Unsupported`.
#[cfg(target_arch = "wasm32")]
pub fn delete_main_repo_entry(_models_root: &Path, _entry: &MainRepoEntry) -> Result<external::DeleteReport, external::DeleteError> {
    Err(external::DeleteError::Unsupported)
}

/// The non-leaf entries `entry` reaches through `requires`, parents first. A leaf stops the walk:
/// it is deleted only as itself.
#[cfg(not(target_arch = "wasm32"))]
fn hidden_requires(entry: &MainRepoEntry) -> Vec<&'static MainRepoEntry> {
    entry.requires.iter().copied().filter(|required| registry::leaf(required.id).is_none()).flat_map(|required| std::iter::once(required).chain(hidden_requires(required))).collect()
}

/// Core of [`delete_main_repo_entry`] with the hook injected, so parallel tests do not share the
/// process-global one.
#[cfg(not(target_arch = "wasm32"))]
fn delete_main_repo_with(models_root: &Path, entry: &MainRepoEntry, hook: Option<external::BeforeDeleteHook>) -> Result<external::DeleteReport, external::DeleteError> {
    let hidden = hidden_requires(entry);
    let touched = entry.files.iter().chain(hidden.iter().flat_map(|required| required.files)).copied().collect::<Vec<&'static str>>();
    drop(claim_main_repo_files(models_root, entry, &touched)?);
    external::refuse_symlinked_dirs(models_root, touched.iter().filter_map(|remote| Path::new(remote).parent().map(Path::to_path_buf)))?;
    external::run_before_delete(hook, &external::DeleteTarget::MainRepo(entry))?;
    let _claim = claim_main_repo_files(models_root, entry, &touched)?; // RAII: held until return
    ms_log::runtime_log::log_info(format!("{LOG_TAG} delete start: id={} files={} dir={}", entry.id, entry.files.len(), models_root.display()));
    let mut report = external::DeleteReport::default();
    let mut failed = Vec::new();
    delete_main_repo_files(models_root, entry, &mut report, &mut failed);
    if failed.is_empty() {
        let others = registry::all_main_repo_entries();
        let mut gone = vec![entry.id];
        for required in hidden.iter().copied() {
            let needed = others.iter().any(|other| !gone.contains(&other.id) && other.requires.iter().any(|needs| needs.id == required.id) && main_repo_status(models_root, other) != MainRepoStatus::Missing);
            if needed {
                report.kept_shared.extend(required.files.iter().copied().filter(|remote| models_root.join(remote).exists()));
            } else {
                delete_main_repo_files(models_root, required, &mut report, &mut failed);
                gone.push(required.id);
            }
        }
    }
    // By the file tables, not by `removed`: a re-run after a failure finds its files gone.
    external::prune_empty_dirs(models_root, touched.iter().copied());
    store_revision::bump();
    external::log_delete_result(entry.id, models_root, &report, &failed);
    external::finish_delete(report, failed)
}

/// The write side of the transaction lock plus the busy key of every file in `touched`.
#[cfg(not(target_arch = "wasm32"))]
struct MainRepoClaim {
    _transaction: std::sync::RwLockWriteGuard<'static, ()>,
    _files: Vec<BusyGuard>,
}

/// Claims `touched` for a delete of `entry`, one attempt each.
///
/// # Errors
/// `DeleteError::Busy` when an ensure runs or a file's key is held.
#[cfg(not(target_arch = "wasm32"))]
fn claim_main_repo_files(models_root: &Path, entry: &MainRepoEntry, touched: &[&str]) -> Result<MainRepoClaim, external::DeleteError> {
    let busy = || external::DeleteError::Busy { id: entry.id };
    let transaction = match main_repo_transaction_lock().try_write() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return Err(busy()),
    };
    let files = touched.iter().map(|remote| BusyGuard::try_acquire(&busy_key(&models_root.join(remote)))).collect::<Result<Vec<_>, _>>().map_err(|_held| busy())?;
    Ok(MainRepoClaim { _transaction: transaction, _files: files })
}

/// Removes every file of `entry` with its staging and sidecars, recording what happened.
#[cfg(not(target_arch = "wasm32"))]
fn delete_main_repo_files(models_root: &Path, entry: &MainRepoEntry, report: &mut external::DeleteReport, failed: &mut Vec<(PathBuf, std::io::Error)>) {
    for remote in entry.files.iter().rev() {
        let local = models_root.join(remote);
        // The cache hint goes first: it must never outlive the file it speaks for.
        external::remove_file_recording(&verified_marker_path(&local), failed);
        if let Some(part) = part_path_for(&local) {
            let mut identity = part.clone().into_os_string();
            // `<part>.identity`: `ms_download::file` keeps a resume's server identity there.
            identity.push(".identity");
            external::remove_file_recording(&PathBuf::from(identity), failed);
            external::remove_file_recording(&part, failed);
        }
        if external::remove_file_recording(&local, failed) {
            report.removed.push(remote);
        }
    }
}

/// Whether `entry`'s own files and those of everything it `requires` are present.
fn main_repo_entry_complete(models_root: &Path, entry: &MainRepoEntry) -> bool {
    entry.files.iter().all(|remote| main_repo_file_present(models_root, entry, remote)) && entry.requires.iter().all(|required| main_repo_entry_complete(models_root, required))
}

/// Whether the file `remote` of `entry` is present (see [`main_repo_status`]).
fn main_repo_file_present(models_root: &Path, entry: &MainRepoEntry, remote: &str) -> bool {
    let local = models_root.join(remote);
    match entry.pin {
        Some(pin) => external::file_len(&local) == Some(pin.size),
        None => is_nonempty_file(&local),
    }
}

/// The generated size listing of the main repository, repository path -> bytes.
const MAIN_REPO_MANIFEST: &str = include_str!("ai_models/main_repo_manifest.json");

/// Parses the shape of [`MAIN_REPO_MANIFEST`].
fn parse_main_repo_manifest(text: &str) -> Result<HashMap<String, u64>, serde_json::Error> {
    serde_json::from_str(text)
}

/// Size of the repository file `path` per the generated listing, for display next to a file
/// not on disk yet; `None` when it is not listed. The repository is unpinned, so this is an
/// estimate, never a check. Parses the embedded listing once; no I/O.
#[must_use]
pub fn main_repo_manifest_size(path: &str) -> Option<u64> {
    static SIZES: OnceLock<HashMap<String, u64>> = OnceLock::new();
    SIZES
        .get_or_init(|| {
            parse_main_repo_manifest(MAIN_REPO_MANIFEST).unwrap_or_else(|error| {
                ms_log::runtime_log::log_error(format!("[ai-models] the embedded main_repo_manifest.json is invalid, sizes are unknown: {error}"));
                HashMap::new()
            })
        })
        .get(path)
        .copied()
}

/// Web stub: the Hugging Face download stack is compiled out on wasm, so model
/// files cannot be fetched or verified. Returns a clear typed error instead of a
/// fake success so callers surface "unavailable on web".
#[cfg(target_arch = "wasm32")]
fn ensure_remote_files(_models_root: &Path, _remote_files: &[&str], _ctx: &mut EnsureCtx<'_>) -> Result<(), ModelEnsureError> {
    Err(ModelEnsureError::Failed(t!("ai_models.web_unavailable").to_string()))
}

/// Web stub of [`ensure_pinned_remote_file`]: nothing can be fetched or verified on wasm.
#[cfg(target_arch = "wasm32")]
fn ensure_pinned_remote_file(_models_root: &Path, _remote: &str, _size: u64, _sha256: &str, _ctx: &mut EnsureCtx<'_>) -> Result<(), ModelEnsureError> {
    Err(ModelEnsureError::Failed(t!("ai_models.web_unavailable").to_string()))
}

/// Makes `remote` present under `models_root` as exactly the pinned file (`size` +
/// lowercase `sha256`): a verified marker that still describes the file is enough, otherwise
/// the file is hashed and kept, or downloaded again from the main repository.
#[cfg(not(target_arch = "wasm32"))]
fn ensure_pinned_remote_file(models_root: &Path, remote: &str, size: u64, sha256: &str, ctx: &mut EnsureCtx<'_>) -> Result<(), ModelEnsureError> {
    if VerifiedMarker::confirms(&models_root.join(remote), size, sha256) {
        return Ok(());
    }
    fs::create_dir_all(models_root).map_err(|err| {
        ModelEnsureError::Failed(tf!("ai_models.create_root_error", models_root = models_root.display(), err = err))
    })?;
    let fetcher = main_repo_fetcher();
    let retry = RetryPolicy::standard();
    ensure_pinned_file_with(fetcher.as_ref(), &retry, models_root, remote, size, sha256, ctx)
}

/// Core of [`ensure_pinned_remote_file`] over an injected fetcher and retry schedule (tests).
///
/// Under the same busy id as [`ensure_files_with`] ([`busy_key`]): re-check the marker, then
/// `fetch_verified` with `Expected::SizeSha256` — which keeps an existing file that hashes to
/// the pin without any request, and otherwise resumes or restarts `<file>.part` and publishes
/// only verified bytes — and finally record the marker. A marker that cannot be written is a
/// logged warning (the next call hashes again), not a failure.
#[cfg(not(target_arch = "wasm32"))]
fn ensure_pinned_file_with(
    fetcher: &dyn RangeFetcher,
    retry: &RetryPolicy<'_>,
    models_root: &Path,
    remote: &str,
    size: u64,
    sha256: &str,
    ctx: &mut EnsureCtx<'_>,
) -> Result<(), ModelEnsureError> {
    let local = models_root.join(remote);
    let mut last_reported: Option<(ModelDownloadPhase, u64)> = None;
    let mut report = |phase: ModelDownloadPhase, staged: u64, total: Option<u64>| {
        if progress_due(last_reported, phase, staged, total) {
            last_reported = Some((phase, staged));
            (ctx.progress)(&ModelDownloadEvent { file: remote.to_string(), file_index: 0, file_count: 1, phase, staged, total });
        }
    };
    let key = busy_key(&local);
    let _guard = BusyGuard::acquire_waiting(&key, ctx.cancel, retry, &mut || report(ModelDownloadPhase::WaitingForOtherDownload, 0, None))
        .map_err(|error| map_download_error(remote, error))?;
    if VerifiedMarker::confirms(&local, size, sha256) {
        return Ok(());
    }
    let url = hf_resolve_url(&format!("{HF_OWNER}/{HF_REPO_NAME}"), HF_REVISION, remote);
    download_hf_file_with(fetcher, retry, ctx.cancel, &HfFile { url: &url, local_path: &local, remote, expected: Expected::SizeSha256 { size, sha256 } }, &mut report)?;
    store_revision::bump();
    if let Err(error) = VerifiedMarker::record(&local, size, sha256) {
        ms_log::runtime_log::log_warn(format!("{LOG_TAG} verified marker not written (the file is hashed again next time): file={remote} error={error}"));
    }
    Ok(())
}

/// Path of the [`VerifiedMarker`] sidecar of `file`.
fn verified_marker_path(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_os_string();
    name.push(".verified.json");
    PathBuf::from(name)
}

/// Sidecar `<file>.verified.json` saying "this exact file version was verified against
/// this pin". It is a CACHE HINT that lets a presence check skip hashing, never a proof that
/// outlives a change of the file.
///
/// Trust boundary: the marker records the pin, the size and, on unix, the file's device,
/// inode, mtime and ctime. ctime cannot be set by user tools (`touch`, `cp -p`, archive
/// extraction and backup restores all leave a NEW ctime), and every content write, rename
/// onto the path or metadata restore changes it, so a recorded ctime pins one version of one
/// inode. A change in the same clock tick as the verification ("racy" stamp) is excluded by
/// trusting the marker only when the file's ctime is strictly older than the marker's own
/// mtime. Not covered: a deliberate attacker with root rights resetting the system clock.
/// On platforms without a stable cheap identity (non-unix: std exposes no file index or
/// change time on stable) nothing is ever trusted unhashed: the file is hashed on every call.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct VerifiedMarker {
    /// Pinned (and verified) size in bytes.
    size: u64,
    /// Pinned (and verified) lowercase sha256.
    sha256: String,
    /// Device id of the verified file.
    dev: u64,
    /// Inode number of the verified file.
    ino: u64,
    /// Modification time of the verified file (seconds, nanoseconds since the epoch).
    mtime: (i64, i64),
    /// Status-change time of the verified file (seconds, nanoseconds since the epoch).
    ctime: (i64, i64),
}

#[cfg(not(target_arch = "wasm32"))]
impl VerifiedMarker {
    /// The marker the file at `file` would need now; `None` when it is not a regular file of
    /// the pinned size, or the platform gives no cheap identity (then nothing is trusted
    /// unhashed).
    #[cfg(unix)]
    fn describe(file: &Path, size: u64, sha256: &str) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;

        let metadata = fs::metadata(file).ok().filter(fs::Metadata::is_file)?;
        if metadata.len() != size {
            return None;
        }
        Some(Self {
            size,
            sha256: sha256.to_owned(),
            dev: metadata.dev(),
            ino: metadata.ino(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    /// Non-unix: no stable cheap file identity, so never trusted unhashed.
    #[cfg(not(unix))]
    fn describe(_file: &Path, _size: u64, _sha256: &str) -> Option<Self> {
        None
    }

    /// Modification time of the marker file itself, `(seconds, nanoseconds)`.
    #[cfg(unix)]
    fn marker_written_at(marker: &Path) -> Option<(i64, i64)> {
        use std::os::unix::fs::MetadataExt;

        fs::metadata(marker).ok().map(|metadata| (metadata.mtime(), metadata.mtime_nsec()))
    }

    #[cfg(not(unix))]
    fn marker_written_at(_marker: &Path) -> Option<(i64, i64)> {
        None
    }

    /// Whether `file` has the pinned size and a marker that matches the pin and the file's
    /// current identity, with the file's ctime strictly older than the marker (see the type
    /// comment). Stat + one small read; never hashes.
    fn confirms(file: &Path, size: u64, sha256: &str) -> bool {
        let Some(expected) = Self::describe(file, size, sha256) else { return false };
        let marker = verified_marker_path(file);
        let Some(written_at) = Self::marker_written_at(&marker) else { return false };
        let recorded = fs::read(&marker).ok().and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok());
        expected.ctime < written_at && recorded == Some(expected)
    }

    /// Writes the marker for the just-verified `file` through the owner recipe
    /// (`ms_atomic_file`: hidden sibling temp, contents fsynced, rename; the temp is removed on
    /// failure). On a platform without a cheap identity it writes nothing (`Ok`): the file is
    /// hashed on every call. The identical-bytes skip is OFF: [`Self::confirms`] trusts a
    /// marker only when its OWN mtime is newer than the file's ctime, so an unchanged marker
    /// left from a racy stamp must still be rewritten to get a fresh mtime. Worker thread only.
    fn record(file: &Path, size: u64, sha256: &str) -> Result<(), String> {
        let Some(marker) = Self::describe(file, size, sha256) else { return Ok(()) };
        let bytes = serde_json::to_vec(&marker).map_err(|err| err.to_string())?;
        let options = ms_atomic_file::AtomicWriteOptions { skip_if_identical: false, ..ms_atomic_file::AtomicWriteOptions::new(ms_atomic_file::Durability::Contents) };
        ms_atomic_file::write_atomic_with(&verified_marker_path(file), &bytes, &options).map_err(|err| err.to_string())
    }
}

/// The fetcher of the public `ensure_*` calls: the real HTTP client, without a token.
#[cfg(all(not(target_arch = "wasm32"), not(test)))]
fn main_repo_fetcher() -> Box<dyn RangeFetcher> {
    Box::new(UreqFetcher::new(None))
}

// Tests replace the HTTP client, so they drive the public `ensure_*` without any network.
#[cfg(all(not(target_arch = "wasm32"), test))]
use main_repo_tests::main_repo_fetcher;

/// Makes every `remote_files` entry present under `models_root` (a present file is a
/// non-empty regular file), downloading the missing ones from the main repository.
#[cfg(not(target_arch = "wasm32"))]
fn ensure_remote_files(models_root: &Path, remote_files: &[&str], ctx: &mut EnsureCtx<'_>) -> Result<(), ModelEnsureError> {
    if remote_files.iter().all(|remote| is_nonempty_file(&models_root.join(remote))) {
        return Ok(());
    }
    fs::create_dir_all(models_root).map_err(|err| {
        ModelEnsureError::Failed(tf!("ai_models.create_root_error", models_root = models_root.display(), err = err))
    })?;
    // The main repository is public: no token (only pinned external models use the user's
    // Hugging Face token).
    let fetcher = main_repo_fetcher();
    let retry = RetryPolicy::standard();
    ensure_files_with(fetcher.as_ref(), &retry, models_root, remote_files, ctx)
}

/// Core of [`ensure_remote_files`] over an injected fetcher and retry schedule (tests).
///
/// Per missing file: take the process-wide busy id [`busy_key`] (waiting, cancellable, sending
/// `WaitingForOtherDownload`), re-check presence (the holder may just have published it), then
/// `fetch_verified` with the server-announced size into `<file>.part` next to the target and
/// rename it into place.
#[cfg(not(target_arch = "wasm32"))]
fn ensure_files_with(
    fetcher: &dyn RangeFetcher,
    retry: &RetryPolicy<'_>,
    models_root: &Path,
    remote_files: &[&str],
    ctx: &mut EnsureCtx<'_>,
) -> Result<(), ModelEnsureError> {
    let missing = remote_files
        .iter()
        .copied()
        .filter(|remote| !is_nonempty_file(&models_root.join(remote)))
        .collect::<Vec<_>>();
    let repo_id = format!("{HF_OWNER}/{HF_REPO_NAME}");
    let file_count = missing.len();
    for (file_index, remote) in missing.into_iter().enumerate() {
        let local = models_root.join(remote);
        let mut last_reported: Option<(ModelDownloadPhase, u64)> = None;
        let mut report = |phase: ModelDownloadPhase, staged: u64, total: Option<u64>| {
            if progress_due(last_reported, phase, staged, total) {
                last_reported = Some((phase, staged));
                (ctx.progress)(&ModelDownloadEvent { file: remote.to_string(), file_index, file_count, phase, staged, total });
            }
        };
        let key = busy_key(&local);
        let _guard = BusyGuard::acquire_waiting(&key, ctx.cancel, retry, &mut || report(ModelDownloadPhase::WaitingForOtherDownload, 0, None))
            .map_err(|error| map_download_error(remote, error))?;
        if is_nonempty_file(&local) {
            continue;
        }
        let url = hf_resolve_url(&repo_id, HF_REVISION, remote);
        download_hf_file_with(fetcher, retry, ctx.cancel, &HfFile { url: &url, local_path: &local, remote, expected: Expected::Announced }, &mut report)?;
        if !is_nonempty_file(&local) {
            return Err(ModelEnsureError::Failed(tf!("ai_models.file_missing_after_download", local = local.display())));
        }
        // Per file, not per call: a later failure keeps the files already published.
        store_revision::bump();
    }
    Ok(())
}

/// The busy id of one main-repository file: `ai-models:` + its absolute local path (symlinks
/// not resolved), so two callers of the same file serialize and different model roots do not.
#[cfg(not(target_arch = "wasm32"))]
fn busy_key(local: &Path) -> String {
    // `absolute` fails only for an empty path or an unreadable current directory; the path as
    // given is then still a stable key for every caller that spells it the same way.
    let absolute = std::path::absolute(local).unwrap_or_else(|_| local.to_path_buf());
    format!("ai-models:{}", absolute.display())
}

/// One main-repository file to download: resolve `url`, published path `local_path`, repository
/// path `remote` (messages and logs) and what the content is checked against.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy)]
struct HfFile<'a> {
    url: &'a str,
    local_path: &'a Path,
    remote: &'a str,
    expected: Expected<'a>,
}

/// Downloads `url` into `local_path` through `<file name>.part` next to it with
/// `ms_download::fetch_verified` against `expected` (`Announced` for the unpinned files, a
/// pin for LaMa-MPE; resume, retry, cancel and the resume binding to the server's object
/// identity per the engine) and reports progress through `report(phase, staged, total)`.
/// `remote` is the repository path, for messages and logs only. A failed download keeps the
/// `.part` unless its bytes were proven wrong.
///
/// # Errors
/// [`ModelEnsureError::Cancelled`], or `Failed` with a localized `ai_models.*` message.
#[cfg(not(target_arch = "wasm32"))]
fn download_hf_file_with(
    fetcher: &dyn RangeFetcher,
    retry: &RetryPolicy<'_>,
    cancel: &AtomicBool,
    file: &HfFile<'_>,
    report: &mut dyn FnMut(ModelDownloadPhase, u64, Option<u64>),
) -> Result<(), ModelEnsureError> {
    let HfFile { url, local_path, remote, expected } = *file;
    let part = part_path_for(local_path)
        .ok_or_else(|| ModelEnsureError::Failed(tf!("ai_models.invalid_model_path", local_path = local_path.display())))?;
    let offset = part.metadata().map(|metadata| if metadata.is_file() { metadata.len() } else { 0 }).unwrap_or(0);
    ms_log::runtime_log::log_info(format!("{LOG_TAG} download start: file={remote} resume_from={offset} url={url}"));

    let log_context = format!("file={remote}");
    let engine = ResumableFetch { fetcher, retry, cancel, log_tag: LOG_TAG, log_context: &log_context };
    let request = FileRequest { url, part: &part, dest: local_path, expected };
    let result = fetch_verified(&engine, &request, &mut |event| match event {
        FileEvent::Waiting => report(ModelDownloadPhase::WaitingForOtherDownload, 0, None),
        // Hashing a pinned file (LaMa-MPE) or an LFS file whose sha256 the server announced;
        // shown as progress over the known length.
        FileEvent::Verifying { done, total } => report(ModelDownloadPhase::Downloading, done, Some(total)),
        FileEvent::Stream(StreamEvent::Downloading { staged, total }) => report(ModelDownloadPhase::Downloading, staged, total),
        FileEvent::Stream(StreamEvent::Retrying { attempt, max_attempts, delay_secs, staged }) => {
            report(ModelDownloadPhase::Retrying { attempt, max_attempts, delay_secs }, staged, None);
        }
    });
    match result {
        Ok(size) => {
            ms_log::runtime_log::log_info(format!("{LOG_TAG} download complete: file={remote} bytes={size}"));
            Ok(())
        }
        Err(DownloadError::Cancelled) => {
            ms_log::runtime_log::log_info(format!("{LOG_TAG} download cancelled: file={remote} part={}", part.display()));
            Err(ModelEnsureError::Cancelled)
        }
        Err(error) => {
            ms_log::runtime_log::log_error(format!("{LOG_TAG} download failed: file={remote} part={} error={error:?}", part.display()));
            Err(map_download_error(remote, error))
        }
    }
}

/// Maps an engine failure of `remote` to the typed ensure error (localized text for `Failed`).
#[cfg(not(target_arch = "wasm32"))]
fn map_download_error(remote: &str, error: DownloadError) -> ModelEnsureError {
    match error {
        DownloadError::Cancelled => ModelEnsureError::Cancelled,
        DownloadError::Io { path, source } => ModelEnsureError::Failed(tf!("ai_models.write_error", tmp_path = path.display(), err = source)),
        DownloadError::Http { detail, .. } => ModelEnsureError::Failed(tf!("ai_models.download_error", remote = remote, err = detail)),
        other @ (DownloadError::Busy { .. }
        | DownloadError::InvalidRequest { .. }
        | DownloadError::SizeMismatch { .. }
        | DownloadError::HashMismatch { .. }
        | DownloadError::Archive { .. }) => ModelEnsureError::Failed(tf!("ai_models.download_error", remote = remote, err = other)),
    }
}

/// `<file name>.part` next to `local_path`; `None` when the path has no file name.
fn part_path_for(local_path: &Path) -> Option<PathBuf> {
    let mut name = local_path.file_name()?.to_os_string();
    name.push(".part");
    Some(local_path.with_file_name(name))
}

fn is_nonempty_file(path: &Path) -> bool {
    path.metadata()
        .map(|metadata| metadata.is_file() && metadata.len() > 0)
        .unwrap_or(false)
}

/// A persisted model key that no mapping of this resolver knows: refused, never replaced by a
/// default (`CLAUDE.md` §14), so a run cannot silently use a model the user did not choose.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UnknownModelKey {
    /// A PaddleOCR language key outside `PADDLE_LANGUAGES` and its aliases.
    PaddleLanguage(String),
    /// A LaMa-v2 checkpoint file name outside the main repository's checkpoints.
    LamaCheckpoint(String),
}

impl UnknownModelKey {
    /// Logs the refusal and turns it into the localized ensure failure naming the bad value.
    fn into_ensure_error(self) -> ModelEnsureError {
        match self {
            Self::PaddleLanguage(value) => {
                ms_log::runtime_log::log_error(format!("[ai-models] refused unknown PaddleOCR language key: key={value:?} (known: the PaddleOCR language table and its legacy aliases)"));
                ModelEnsureError::Failed(tf!("ai_models.unknown_paddle_language_error", key = value))
            }
            Self::LamaCheckpoint(value) => {
                ms_log::runtime_log::log_error(format!("[ai-models] refused unknown LaMa-v2 checkpoint name: name={value:?} (known: best.ckpt, lama_large_512px.ckpt, anime-manga-big-lama.pt, 1anime-manga-big-lama.pt)"));
                ModelEnsureError::Failed(tf!("ai_models.unknown_lama_checkpoint_error", name = value))
            }
        }
    }
}

/// The canonical PaddleOCR language key (`PADDLE_LANGUAGES`) that a persisted key selects: the
/// key itself, or an alias some earlier build stored (the PaddleOCR model names of the first 3.x
/// builds, the bare language codes of the 3.x panel's normalizer and of the 2.x panel). Case and
/// surrounding whitespace are ignored. `None` for any other key: callers keep such a value and
/// refuse to run it, never substitute a default (`CLAUDE.md` §14).
///
/// The one alias table: the OCR panel normalizes its selection through this, and
/// [`ensure_paddle_ocr_full`] resolves through it.
#[must_use]
pub fn canonical_paddle_language_key(model_key: &str) -> Option<&'static str> {
    let canonical = match model_key.trim().to_ascii_lowercase().as_str() {
        // Model names that no longer have a recognizer of their own.
        "japan_v5" | "chinese_cht_v5" => "chinese_v5",
        "cyrillic_v3" => "eslav_v5",
        "devanagari_v3" => "hindi_v3",
        // Bare language codes of older panels (3.x normalizer, 2.x language list).
        "korean" | "ko" => "korean_v5",
        "ch" | "japan" | "chinese_cht" => "chinese_v5",
        "en" => "english_v5",
        "latin" => "latin_v5",
        "eslav" => "eslav_v5",
        "thai" | "th" => "thai_v5",
        "greek" | "el" => "greek_v5",
        "arabic" => "arabic_v3",
        "hindi" => "hindi_v3",
        "telugu" | "te" => "telugu_v3",
        "tamil" | "ta" => "tamil_v3",
        // Per-language codes of the 2.x panel (`paddle.langs`), each mapped to the recognizer of
        // its script by PaddleOCR's own grouping: `paddleocr/_utils/langs.py` (`LATIN_LANGS`,
        // `ARABIC_LANGS`, `ESLAV_LANGS`, `CYRILLIC_LANGS`, `DEVANAGARI_LANGS`) as used by
        // `paddleocr/_pipelines/ocr.py` `_get_ocr_model_names`, PaddleOCR commit
        // `dab3fe35379033fdcb2d0e9572fac0b36c9a9ebf`. `ku` is in both the Latin and the Arabic
        // group; PaddleOCR tests Latin first, and so does this table. The Cyrillic group has no
        // recognizer of its own here and follows the `cyrillic_v3` alias above. `ka` (Georgian)
        // has no recognizer at all and stays unknown.
        "af" | "az" | "bs" | "cs" | "cy" | "da" | "de" | "es" | "et" | "fr" | "french" | "ga" | "german" | "hr" | "hu" | "id" | "is" | "it" | "ku" | "la" | "lt" | "lv" | "mi" | "ms" | "mt" | "nl" | "no" | "oc" | "pi" | "pl" | "pt" | "ro" | "rs_latin" | "sk" | "sl" | "sq" | "sv" | "sw" | "tl" | "tr" | "uz" | "vi" => "latin_v5",
        "ar" | "fa" | "ug" | "ur" => "arabic_v3",
        "ru" | "be" | "uk" => "eslav_v5",
        "rs_cyrillic" | "bg" | "mn" | "abq" | "ady" | "kbd" | "ava" | "dar" | "inh" | "che" | "lbe" | "lez" | "tab" => "eslav_v5",
        "hi" | "mr" | "ne" | "bh" | "mai" | "ang" | "bho" | "mah" | "sck" | "new" | "gom" | "sa" | "bgc" => "hindi_v3",
        "english_v5" => "english_v5",
        "latin_v5" => "latin_v5",
        "eslav_v5" => "eslav_v5",
        "korean_v5" => "korean_v5",
        "chinese_v5" => "chinese_v5",
        "thai_v5" => "thai_v5",
        "greek_v5" => "greek_v5",
        "arabic_v3" => "arabic_v3",
        "hindi_v3" => "hindi_v3",
        "telugu_v3" => "telugu_v3",
        "tamil_v3" => "tamil_v3",
        _ => return None,
    };
    PADDLE_LANGUAGES.iter().find(|spec| spec.key == canonical).map(|spec| spec.key)
}

/// The Paddle language a persisted key selects (see [`canonical_paddle_language_key`]).
///
/// # Errors
/// [`UnknownModelKey::PaddleLanguage`] for a key outside the table and its aliases; nothing is
/// defaulted.
fn paddle_language_spec(model_key: &str) -> Result<PaddleLanguageSpec, UnknownModelKey> {
    canonical_paddle_language_key(model_key)
        .and_then(|canonical| PADDLE_LANGUAGES.iter().copied().find(|spec| spec.key == canonical))
        .ok_or_else(|| UnknownModelKey::PaddleLanguage(model_key.to_string()))
}

/// The registry entry and the repository path of the LaMa-v2 checkpoint named
/// `model_file_name` (surrounding whitespace ignored).
///
/// # Errors
/// [`UnknownModelKey::LamaCheckpoint`] for a name that is not one of the four checkpoints;
/// nothing is defaulted.
fn canonical_lama_checkpoint(model_file_name: &str) -> Result<(&'static MainRepoEntry, &'static str), UnknownModelKey> {
    match model_file_name.trim() {
        "best.ckpt" => Ok((&registry::LAMA_BEST, registry::LAMA_BEST_REMOTE)),
        "lama_large_512px.ckpt" => Ok((&registry::LAMA_LARGE_512PX, registry::LAMA_LARGE_512PX_REMOTE)),
        "anime-manga-big-lama.pt" => Ok((&registry::LAMA_ANIME_MANGA_BIG, registry::LAMA_ANIME_MANGA_BIG_REMOTE)),
        "1anime-manga-big-lama.pt" => Ok((&registry::LAMA_1ANIME_MANGA_BIG, registry::LAMA_1ANIME_MANGA_BIG_REMOTE)),
        _ => Err(UnknownModelKey::LamaCheckpoint(model_file_name.to_string())),
    }
}

/// Test-only: takes the process-wide locale lock and installs the embedded English catalog, for a
/// test that asserts on `tf!` text. Nothing else in this crate's test binary installs a catalog, so
/// without it `tf!` answers the bare key and an interpolated value never appears.
#[cfg(test)]
pub(crate) fn english_locale_for_test() -> std::sync::MutexGuard<'static, ()> {
    let guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let tag = ms_i18n::LocaleTag::parse("en").unwrap_or_else(|err| panic!("the `en` tag parses: {err:?}"));
    ms_i18n::set_locale(&tag).unwrap_or_else(|err| panic!("the embedded English catalog installs: {err:?}"));
    guard
}

#[cfg(test)]
mod tests {
    use super::{MangaOcrOnnxModel, ModelEnsureError, PADDLE_LANGUAGES, UnknownModelKey, canonical_lama_checkpoint, manga_ocr_model_from_key, paddle_language_spec, registry};

    #[test]
    fn paddle_aliases_map_to_local_dirs() {
        assert_eq!(paddle_language_spec("cyrillic_v3").map(|spec| spec.key), Ok("eslav_v5"));
        assert_eq!(paddle_language_spec("devanagari_v3").map(|spec| spec.dir_name), Ok("hindi"));
        assert_eq!(paddle_language_spec(" Korean ").map(|spec| spec.key), Ok("korean_v5"));
        assert_eq!(paddle_language_spec("chinese_cht").map(|spec| spec.key), Ok("chinese_v5"));
        assert_eq!(paddle_language_spec("te").map(|spec| spec.key), Ok("telugu_v3"));
    }

    #[test]
    fn the_public_alias_table_answers_canonical_keys_or_none() {
        assert_eq!(super::canonical_paddle_language_key(" JAPAN_v5 "), Some("chinese_v5"));
        assert_eq!(super::canonical_paddle_language_key("en"), Some("english_v5"));
        assert_eq!(super::canonical_paddle_language_key("klingon"), None);
    }

    /// A sample of the 2.x per-language codes, one or more per PaddleOCR script group.
    #[test]
    fn legacy_2x_language_codes_map_to_the_recognizer_of_their_script() {
        for (code, expected) in [
            ("fr", Some("latin_v5")),
            ("german", Some("latin_v5")),
            ("rs_latin", Some("latin_v5")),
            ("ku", Some("latin_v5")),
            ("vi", Some("latin_v5")),
            ("fa", Some("arabic_v3")),
            ("ur", Some("arabic_v3")),
            ("ru", Some("eslav_v5")),
            ("uk", Some("eslav_v5")),
            ("bg", Some("eslav_v5")),
            ("rs_cyrillic", Some("eslav_v5")),
            ("mr", Some("hindi_v3")),
            ("sa", Some("hindi_v3")),
            ("ka", None),
        ] {
            assert_eq!(super::canonical_paddle_language_key(code), expected, "{code}");
        }
    }

    #[test]
    fn every_paddle_language_key_maps_to_itself() {
        for spec in &PADDLE_LANGUAGES {
            assert_eq!(paddle_language_spec(spec.key).map(|found| found.key), Ok(spec.key));
        }
    }

    #[test]
    fn unknown_paddle_language_is_refused_naming_the_value() {
        assert_eq!(paddle_language_spec("unknown"), Err(UnknownModelKey::PaddleLanguage("unknown".to_string())));
        assert_eq!(paddle_language_spec(""), Err(UnknownModelKey::PaddleLanguage(String::new())));
        // `ka` (Georgian) was listed by the 2.x panel but never had a recognizer.
        assert!(paddle_language_spec("ka").is_err());
        let _locale = super::english_locale_for_test();
        let ModelEnsureError::Failed(text) = UnknownModelKey::PaddleLanguage("klingon".to_string()).into_ensure_error() else {
            panic!("an unknown key must be a failure, not a cancel");
        };
        assert!(text.contains("klingon"), "the message must name the bad value: {text}");
    }

    #[test]
    fn lama_checkpoints_map_and_unknown_names_are_refused() {
        assert_eq!(canonical_lama_checkpoint(" best.ckpt ").map(|(_, remote)| remote), Ok(registry::LAMA_BEST_REMOTE));
        assert_eq!(canonical_lama_checkpoint("anime-manga-big-lama.pt").map(|(_, remote)| remote), Ok(registry::LAMA_ANIME_MANGA_BIG_REMOTE));
        assert_eq!(canonical_lama_checkpoint("1anime-manga-big-lama.pt").map(|(_, remote)| remote), Ok(registry::LAMA_1ANIME_MANGA_BIG_REMOTE));
        assert_eq!(canonical_lama_checkpoint("lama_large_512px.ckpt").map(|(_, remote)| remote), Ok(registry::LAMA_LARGE_512PX_REMOTE));
        assert_eq!(canonical_lama_checkpoint("big-lama.pt").map(|_| ()), Err(UnknownModelKey::LamaCheckpoint("big-lama.pt".to_string())));
        let _locale = super::english_locale_for_test();
        let ModelEnsureError::Failed(text) = UnknownModelKey::LamaCheckpoint("big-lama.pt".to_string()).into_ensure_error() else {
            panic!("an unknown name must be a failure, not a cancel");
        };
        assert!(text.contains("big-lama.pt"), "the message must name the bad value: {text}");
    }

    #[test]
    fn manga_ocr_keys_only_match_onnx_models() {
        assert_eq!(
            manga_ocr_model_from_key("base_onnx"),
            Some(MangaOcrOnnxModel::Base)
        );
        assert_eq!(
            manga_ocr_model_from_key("2025_onnx"),
            Some(MangaOcrOnnxModel::Model2025)
        );
        assert_eq!(manga_ocr_model_from_key("base_torch"), None);
    }
}
