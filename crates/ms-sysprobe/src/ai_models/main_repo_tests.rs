/*
File: crates/ms-sysprobe/src/ai_models/main_repo_tests.rs

Purpose:
Unit tests of the main-repository downloader (`ai_models::ensure_files_with` /
`download_hf_file_with`, built on `ms_download::fetch_verified`): publish and `.part`
removal, resume of a `.part` left by an earlier run, a failure that publishes nothing and
keeps the `.part`, progress events, and cancel mid-transfer, mid-backoff and while waiting for
another download of the same file. The characterization tests record the exact ordered URL
list every public `ensure_*` requests on an empty root. The status tests cover
`main_repo_status` / `main_repo_on_disk_bytes` / `main_repo_manifest_size`, the delete tests
`delete_main_repo_with` (the hidden LaMa config, sidecars, `Busy`, the hook).

Key items:
- `main_repo_fetcher()`: the test twin of the fetcher seam in `ai_models.rs`, answering from the
  current thread's scripted server (`record_urls`); without one it panics, so no test can reach
  the network.

Notes:
- The scripted in-memory fetcher comes from `ms_download::test_support` (dev-dependency
  feature `test-support`); the backoff sleep returns at once. No network, no real waiting;
  scratch data lives in a self-removing `tempfile` directory.
*/

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ms_download::busy::BusyGuard;
use ms_download::resumable::{FetchError, FetchResponse, RangeFetcher, RemoteIdentity, RetryPolicy};
use ms_download::test_support::{ScriptedFetcher, Step};
use sha2::{Digest, Sha256};

use crate::ai_models::hf_url::{HF_ENDPOINT_ENV, endpoint_from_env_value};
use crate::ai_models::external::{DeleteError, DeleteReport, DeleteTarget};
use crate::ai_models::registry::{LAMA_ANIME_MANGA_BIG, LAMA_BEST, LAMA_MPE, LAMA_MPE_REMOTE, LAMA_V2_CONFIG, PADDLE_DETECTOR, PADDLE_LANGUAGES};
use crate::ai_models::{
    EnsureCtx, LAMA_MPE_SIZE, MainRepoStatus, MangaOcrOnnxModel, ModelDownloadEvent, ModelDownloadPhase, ModelEnsureError, PROGRESS_STEP_BYTES, VerifiedMarker, busy_key,
    ensure_aot, ensure_comic_text_detector_torch, ensure_files_with, ensure_lama_model, ensure_lama_mpe, ensure_manga_ocr_onnx, ensure_paddle_ocr_detector,
    delete_main_repo_with, ensure_main_repo_entry, ensure_paddle_ocr_full, ensure_pinned_file_with, main_repo_manifest_size, main_repo_on_disk_bytes, main_repo_status, progress_due,
};

/// Deterministic test content of `len` bytes, varied by `seed`.
fn content(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|index| u8::try_from(index % 251).unwrap_or(0).wrapping_add(seed)).collect()
}

fn temp_root() -> tempfile::TempDir {
    match tempfile::Builder::new().prefix("ms-sysprobe-main-repo-").tempdir_in(std::env::temp_dir()) {
        Ok(dir) => dir,
        Err(err) => panic!("cannot create a temp dir: {err}"),
    }
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap_or_else(|err| panic!("write {}: {err}", path.display()));
}

fn file_len(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|metadata| metadata.len())
}

/// A backoff sleep for tests that must never wait.
fn no_sleep(_: Duration) {}

/// The production schedule with a sleep that returns at once.
fn quiet_policy() -> RetryPolicy<'static> {
    RetryPolicy { sleep: &no_sleep, ..RetryPolicy::standard() }
}

/// Runs `ensure_files_with` for `remotes` under `root`; `on_event` sees every event (and may
/// set `cancel`). Returns the result and every event.
fn ensure(
    fetcher: &ScriptedFetcher,
    root: &Path,
    remotes: &[&str],
    cancel: &AtomicBool,
    on_event: &dyn Fn(&ModelDownloadEvent),
) -> (Result<(), ModelEnsureError>, Vec<ModelDownloadEvent>) {
    let mut events = Vec::new();
    let mut progress = |event: &ModelDownloadEvent| {
        on_event(event);
        events.push(event.clone());
    };
    let mut ctx = EnsureCtx { cancel, progress: &mut progress };
    let result = ensure_files_with(fetcher, &quiet_policy(), root, remotes, &mut ctx);
    (result, events)
}

fn ignore(_: &ModelDownloadEvent) {}

#[test]
fn main_repo_download_publishes_the_file_and_removes_the_part() {
    let body = content(200_000, 20);
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(&body, &[Step::Drop(70_000)]);
    let (result, events) = ensure(&fetcher, root.path(), &["ONNX/det.onnx"], &AtomicBool::new(false), &ignore);
    assert_eq!(result, Ok(()));
    assert_eq!(read(&root.path().join("ONNX").join("det.onnx")), body);
    assert!(!root.path().join("ONNX").join("det.onnx.part").exists());
    assert_eq!(fetcher.offsets(), vec![0, 70_000]);
    // The drop is a retry (progress), and every transfer event names the announced size.
    assert!(events.iter().any(|event| matches!(event.phase, ModelDownloadPhase::Retrying { attempt: 1, .. })));
    let last = events.last().expect("events");
    assert_eq!((last.phase, last.staged, last.total), (ModelDownloadPhase::Downloading, 200_000, Some(200_000)));
    assert_eq!((last.file.as_str(), last.file_index, last.file_count), ("ONNX/det.onnx", 0, 1));
}

#[test]
fn present_files_are_neither_requested_nor_counted() {
    let body = content(3000, 23);
    let root = temp_root();
    write(&root.path().join("config.json"), b"{}");
    let fetcher = ScriptedFetcher::new(&body, &[]);
    let (result, events) = ensure(&fetcher, root.path(), &["config.json", "model.onnx"], &AtomicBool::new(false), &ignore);
    assert_eq!(result, Ok(()));
    assert_eq!(fetcher.offsets(), vec![0]);
    assert!(events.iter().all(|event| event.file == "model.onnx" && event.file_count == 1));
    assert_eq!(read(&root.path().join("config.json")), b"{}");
}

#[test]
fn a_part_of_an_earlier_run_without_any_identity_restarts() {
    let body = content(10_000, 21);
    let root = temp_root();
    write(&root.path().join("config.json.part"), &body[..2500]);
    // The unpinned repository and a server without a strong ETag: nothing proves the staged
    // bytes are the current file, so the earlier run's prefix is not trusted.
    let fetcher = ScriptedFetcher::new(&body, &[]);
    let (result, _) = ensure(&fetcher, root.path(), &["config.json"], &AtomicBool::new(false), &ignore);
    assert_eq!(result, Ok(()));
    assert_eq!(fetcher.offsets(), vec![2500, 0]);
    assert_eq!(read(&root.path().join("config.json")), body);
}

#[test]
fn main_repo_download_failure_publishes_nothing_and_keeps_the_part() {
    let body = content(10_000, 22);
    let root = temp_root();
    let mut script = vec![Step::Short(4000)];
    script.extend([Step::Status(503, None); 6]);
    let fetcher = ScriptedFetcher::new(&body, &script);
    let (result, _) = ensure(&fetcher, root.path(), &["model.onnx"], &AtomicBool::new(false), &ignore);
    assert!(matches!(result, Err(ModelEnsureError::Failed(_))));
    assert!(!root.path().join("model.onnx").exists());
    assert_eq!(file_len(&root.path().join("model.onnx.part")), Some(4000));
}

#[test]
fn cancel_mid_transfer_ends_as_cancelled_and_keeps_the_part() {
    let body = content(600 * 1024, 24);
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(&body, &[]);
    let cancel = AtomicBool::new(false);
    let stop = |event: &ModelDownloadEvent| {
        if event.phase == ModelDownloadPhase::Downloading && event.staged > 0 {
            cancel.store(true, Ordering::Relaxed);
        }
    };
    let (result, _) = ensure(&fetcher, root.path(), &["big.onnx", "second.onnx"], &cancel, &stop);
    assert_eq!(result, Err(ModelEnsureError::Cancelled));
    assert!(!root.path().join("big.onnx").exists());
    assert!(file_len(&root.path().join("big.onnx.part")).is_some_and(|len| len > 0 && len < 600 * 1024));
    // The second file is never started.
    assert_eq!(fetcher.offsets(), vec![0]);
}

#[test]
fn cancel_during_the_backoff_ends_as_cancelled() {
    let body = content(10_000, 25);
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(&body, &[Step::Short(1000)]);
    let cancel = AtomicBool::new(false);
    let stop = |event: &ModelDownloadEvent| {
        if matches!(event.phase, ModelDownloadPhase::Retrying { .. }) {
            cancel.store(true, Ordering::Relaxed);
        }
    };
    let (result, _) = ensure(&fetcher, root.path(), &["model.onnx"], &cancel, &stop);
    assert_eq!(result, Err(ModelEnsureError::Cancelled));
    assert_eq!(fetcher.offsets(), vec![0]);
    assert_eq!(file_len(&root.path().join("model.onnx.part")), Some(1000));
}

#[test]
fn cancel_while_waiting_for_another_download_of_the_file() {
    let body = content(1000, 26);
    let root = temp_root();
    let held = BusyGuard::try_acquire(&busy_key(&root.path().join("model.onnx"))).expect("free key");
    let fetcher = ScriptedFetcher::new(&body, &[]);
    let cancel = AtomicBool::new(false);
    let stop = |event: &ModelDownloadEvent| {
        if event.phase == ModelDownloadPhase::WaitingForOtherDownload {
            cancel.store(true, Ordering::Relaxed);
        }
    };
    let (result, events) = ensure(&fetcher, root.path(), &["model.onnx"], &cancel, &stop);
    drop(held);
    assert_eq!(result, Err(ModelEnsureError::Cancelled));
    assert_eq!(events.len(), 1, "the wait is reported once");
    assert!(fetcher.offsets().is_empty(), "nothing is requested while another holder runs");
}

/// Transfer events are thinned to one per step, while phase changes, restarts and the last
/// byte always go through.
#[test]
fn progress_is_thinned_but_keeps_phase_changes_and_the_last_byte() {
    let down = ModelDownloadPhase::Downloading;
    let retry = ModelDownloadPhase::Retrying { attempt: 1, max_attempts: 5, delay_secs: 2 };
    assert!(progress_due(None, down, 10, None));
    assert!(!progress_due(Some((down, 10)), down, 20, Some(100 * PROGRESS_STEP_BYTES)));
    assert!(progress_due(Some((down, 10)), down, 10 + PROGRESS_STEP_BYTES, None));
    assert!(progress_due(Some((down, 10)), down, 50, Some(50)));
    assert!(progress_due(Some((down, 500)), down, 0, None));
    assert!(progress_due(Some((down, 10)), retry, 10, None));
    let next = ModelDownloadPhase::Retrying { attempt: 1, max_attempts: 5, delay_secs: 1 };
    assert!(progress_due(Some((retry, 10)), next, 10, None));
    assert!(!progress_due(Some((retry, 10)), retry, 10, None));
}

/// A long transfer reports about one event per step, not one per read.
#[test]
fn a_long_transfer_reports_per_step_not_per_read() {
    let len = usize::try_from(3 * PROGRESS_STEP_BYTES).unwrap_or(usize::MAX);
    let body = content(len, 27);
    let root = temp_root();
    let fetcher = ScriptedFetcher::new(&body, &[]);
    let (result, events) = ensure(&fetcher, root.path(), &["model.onnx"], &AtomicBool::new(false), &ignore);
    assert_eq!(result, Ok(()));
    assert!(events.len() <= 5, "{} events", events.len());
    assert_eq!(events.last().map(|event| event.staged), Some(3 * PROGRESS_STEP_BYTES));
}

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn etag(tag: &str) -> Option<RemoteIdentity> {
    RemoteIdentity::from_headers(None, Some(tag))
}

#[test]
fn a_part_of_another_upstream_version_is_restarted_not_spliced() {
    let old = content(50_000, 40);
    let new = content(50_000, 41);
    let root = temp_root();
    let first = ScriptedFetcher::new(&old, &[Step::Short(20_000), Step::Status(404, None)]).with_identity(etag("\"blob-old\""));
    let (result, _) = ensure(&first, root.path(), &["model.onnx"], &AtomicBool::new(false), &ignore);
    assert!(matches!(result, Err(ModelEnsureError::Failed(_))));
    assert_eq!(file_len(&root.path().join("model.onnx.part")), Some(20_000));

    let replaced = ScriptedFetcher::new(&new, &[]).with_identity(etag("\"blob-new\""));
    let (result, _) = ensure(&replaced, root.path(), &["model.onnx"], &AtomicBool::new(false), &ignore);
    assert_eq!(result, Ok(()));
    assert_eq!(replaced.offsets(), vec![20_000, 0]);
    assert_eq!(read(&root.path().join("model.onnx")), new);
}

#[test]
fn a_part_of_the_same_upstream_version_resumes() {
    let body = content(50_000, 42);
    let root = temp_root();
    let first = ScriptedFetcher::new(&body, &[Step::Short(20_000), Step::Status(404, None)]).with_identity(etag("\"blob\""));
    let (result, _) = ensure(&first, root.path(), &["model.onnx"], &AtomicBool::new(false), &ignore);
    assert!(result.is_err());
    let again = ScriptedFetcher::new(&body, &[]).with_identity(etag("\"blob\""));
    let (result, _) = ensure(&again, root.path(), &["model.onnx"], &AtomicBool::new(false), &ignore);
    assert_eq!(result, Ok(()));
    assert_eq!(again.offsets(), vec![20_000]);
    assert_eq!(read(&root.path().join("model.onnx")), body);
}

#[test]
fn an_announced_lfs_sha256_that_does_not_match_publishes_nothing() {
    let body = content(30_000, 43);
    let root = temp_root();
    let lying = RemoteIdentity::from_headers(Some(&format!("\"{}\"", sha_hex(b"other"))), None);
    let fetcher = ScriptedFetcher::new(&body, &[]).with_identity(lying);
    let (result, _) = ensure(&fetcher, root.path(), &["model.onnx"], &AtomicBool::new(false), &ignore);
    assert!(matches!(result, Err(ModelEnsureError::Failed(_))), "{result:?}");
    assert!(!root.path().join("model.onnx").exists());
    assert!(!root.path().join("model.onnx.part").exists());
}

/// Runs the pinned ensure for `remote` with `body`'s size and sha256 as the pin.
fn ensure_pinned(fetcher: &ScriptedFetcher, root: &Path, remote: &str, body: &[u8]) -> Result<(), ModelEnsureError> {
    let mut progress = |_: &ModelDownloadEvent| {};
    let cancel = AtomicBool::new(false);
    let mut ctx = EnsureCtx { cancel: &cancel, progress: &mut progress };
    let size = u64::try_from(body.len()).unwrap_or(u64::MAX);
    ensure_pinned_file_with(fetcher, &quiet_policy(), root, remote, size, &sha_hex(body), &mut ctx)
}

/// Lets the coarse filesystem clock tick, so a later write gets a later ctime than an
/// earlier one (the verified marker refuses "racy" same-tick stamps).
fn let_the_clock_tick() {
    std::thread::sleep(Duration::from_millis(50));
}

#[test]
fn a_wrong_pinned_file_of_the_right_size_is_downloaded_again() {
    let body = content(40_000, 44);
    let root = temp_root();
    let local = root.path().join("lama.ckpt");
    write(&local, &content(40_000, 45));
    let fetcher = ScriptedFetcher::new(&body, &[]);
    assert_eq!(ensure_pinned(&fetcher, root.path(), "lama.ckpt", &body), Ok(()));
    assert_eq!(fetcher.offsets(), vec![0]);
    assert_eq!(read(&local), body);
    // The repaired file is kept by the next call without any request.
    let again = ScriptedFetcher::new(&body, &[Step::Status(500, None)]);
    assert_eq!(ensure_pinned(&again, root.path(), "lama.ckpt", &body), Ok(()));
    assert!(again.offsets().is_empty());
}

#[test]
fn a_correct_pinned_file_is_kept_and_then_trusted_by_its_marker() {
    let body = content(40_000, 46);
    let root = temp_root();
    let local = root.path().join("lama.ckpt");
    write(&local, &body);
    let_the_clock_tick();
    let fetcher = ScriptedFetcher::new(&body, &[]);
    assert_eq!(ensure_pinned(&fetcher, root.path(), "lama.ckpt", &body), Ok(()));
    assert!(fetcher.offsets().is_empty(), "a file that hashes to the pin needs no request");
    if cfg!(unix) {
        assert!(VerifiedMarker::confirms(&local, 40_000, &sha_hex(&body)));
    } else {
        assert!(!VerifiedMarker::confirms(&local, 40_000, &sha_hex(&body)), "no cheap identity: always hashed");
    }
    // A pin change is not confirmed by the old marker.
    assert!(!VerifiedMarker::confirms(&local, 40_000, &sha_hex(b"new pin")));
}

#[test]
fn a_same_size_rewrite_with_restored_mtime_is_no_longer_trusted() {
    let body = content(40_000, 47);
    let root = temp_root();
    let local = root.path().join("lama.ckpt");
    write(&local, &body);
    let_the_clock_tick();
    let fetcher = ScriptedFetcher::new(&body, &[]);
    assert_eq!(ensure_pinned(&fetcher, root.path(), "lama.ckpt", &body), Ok(()));
    let original_mtime = std::fs::metadata(&local).and_then(|metadata| metadata.modified()).expect("mtime");
    let_the_clock_tick();
    // What `cp -p` / a backup restore does: other bytes, same size, same mtime.
    write(&local, &content(40_000, 48));
    let handle = std::fs::OpenOptions::new().write(true).open(&local).expect("open");
    handle.set_modified(original_mtime).expect("set mtime");
    drop(handle);
    assert!(!VerifiedMarker::confirms(&local, 40_000, &sha_hex(&body)));
    let again = ScriptedFetcher::new(&body, &[]);
    assert_eq!(ensure_pinned(&again, root.path(), "lama.ckpt", &body), Ok(()));
    assert_eq!(again.offsets(), vec![0]);
    assert_eq!(read(&local), body);
}

thread_local! {
    /// The scripted server the public `ensure_*` of this thread talk to (`record_urls`).
    static SCRIPTED_SERVER: RefCell<Option<Arc<ScriptedFetcher>>> = const { RefCell::new(None) };
}

/// A `RangeFetcher` over the shared scripted server, so the test keeps reading its URL record.
struct SharedServer(Arc<ScriptedFetcher>);

impl RangeFetcher for SharedServer {
    fn fetch(&self, url: &str, offset: u64) -> Result<FetchResponse, FetchError> {
        BEFORE_FETCH.with_borrow(|before| before.as_ref().map(|run| run(url)));
        self.0.fetch(url, offset)
    }
}

/// A test's action right before a request.
type BeforeFetch = Box<dyn Fn(&str)>;

std::thread_local! {
    /// Runs right before a request, so a test can act in the exact gap between two files.
    static BEFORE_FETCH: RefCell<Option<BeforeFetch>> = const { RefCell::new(None) };
    /// This test's transaction lock.
    static TRANSACTION: &'static RwLock<()> = Box::leak(Box::new(RwLock::new(())));
}

/// Test twin of the transaction lock in `ai_models.rs`: one per thread, because the tests run in
/// parallel and an ensure of one would make a delete of another `Busy`.
pub(super) fn main_repo_transaction_lock() -> &'static RwLock<()> {
    TRANSACTION.with(|lock| *lock)
}

/// Test twin of the fetcher seam in `ai_models.rs`.
///
/// # Panics
/// When the thread has no scripted server: a test must never reach the real client.
pub(super) fn main_repo_fetcher() -> Box<dyn RangeFetcher> {
    let server = SCRIPTED_SERVER.with_borrow(Clone::clone).expect("the public ensure_* ran outside record_urls");
    Box::new(SharedServer(server))
}

/// Runs a public `ensure_*` on an empty root against a server scripted with `script` and
/// returns the root, its result and every requested URL in order.
fn record_urls<R>(script: &[Step], call: impl FnOnce(&Path, &mut EnsureCtx<'_>) -> Result<R, ModelEnsureError>) -> (tempfile::TempDir, Result<R, ModelEnsureError>, Vec<String>) {
    let root = temp_root();
    let server = Arc::new(ScriptedFetcher::new(&content(64, 50), script));
    SCRIPTED_SERVER.set(Some(Arc::clone(&server)));
    let cancel = AtomicBool::new(false);
    let mut progress = |_: &ModelDownloadEvent| {};
    let mut ctx = EnsureCtx { cancel: &cancel, progress: &mut progress };
    let result = call(root.path(), &mut ctx);
    SCRIPTED_SERVER.set(None);
    (root, result, server.urls())
}

/// The resolve URLs of repository paths on the configured endpoint (`HF_ENDPOINT` may be set on
/// a developer's machine); everything after the endpoint is spelled out.
fn resolve_urls(paths: &[&str]) -> Vec<String> {
    let configured = std::env::var(HF_ENDPOINT_ENV).ok();
    let endpoint = endpoint_from_env_value(configured.as_deref());
    paths.iter().map(|path| format!("{endpoint}/Vasyanator2/ManhwaStudio_AI_Models/resolve/main/{path}")).collect()
}

#[test]
fn ensure_paddle_ocr_detector_requests_its_exact_urls() {
    let (root, result, urls) = record_urls(&[], ensure_paddle_ocr_detector);
    assert_eq!(result, Ok(root.path().join("ONNX/PaddleOCR/detection/v5/det.onnx")));
    assert_eq!(urls, resolve_urls(&["ONNX/PaddleOCR/detection/v5/config.json", "ONNX/PaddleOCR/detection/v5/det.onnx"]));
}

#[test]
fn ensure_paddle_ocr_full_requests_its_exact_urls() {
    let (root, result, urls) = record_urls(&[], |root, ctx| ensure_paddle_ocr_full(root, "korean_v5", ctx));
    let paths = result.expect("ensure");
    assert_eq!(paths.det, root.path().join("ONNX/PaddleOCR/detection/v5/det.onnx"));
    assert_eq!(paths.rec, root.path().join("ONNX/PaddleOCR/languages/korean/rec.onnx"));
    assert_eq!(paths.dict, root.path().join("ONNX/PaddleOCR/languages/korean/dict.txt"));
    assert_eq!(
        urls,
        resolve_urls(&[
            "ONNX/PaddleOCR/detection/v5/config.json",
            "ONNX/PaddleOCR/detection/v5/det.onnx",
            "ONNX/PaddleOCR/languages/korean/config.json",
            "ONNX/PaddleOCR/languages/korean/dict.txt",
            "ONNX/PaddleOCR/languages/korean/rec.onnx",
        ])
    );
}

#[test]
fn ensure_manga_ocr_onnx_base_requests_its_exact_urls() {
    let (root, result, urls) = record_urls(&[], |root, ctx| ensure_manga_ocr_onnx(root, MangaOcrOnnxModel::Base, ctx));
    assert_eq!(result, Ok(root.path().join("ONNX").join("MangaOCR").join("base")));
    assert_eq!(
        urls,
        resolve_urls(&[
            "ONNX/MangaOCR/base/README.md",
            "ONNX/MangaOCR/base/config.json",
            "ONNX/MangaOCR/base/decoder_model.onnx",
            "ONNX/MangaOCR/base/encoder_model.onnx",
            "ONNX/MangaOCR/base/generation_config.json",
            "ONNX/MangaOCR/base/preprocessor_config.json",
        ])
    );
}

#[test]
fn ensure_manga_ocr_onnx_2025_requests_its_exact_urls() {
    let (root, result, urls) = record_urls(&[], |root, ctx| ensure_manga_ocr_onnx(root, MangaOcrOnnxModel::Model2025, ctx));
    assert_eq!(result, Ok(root.path().join("ONNX").join("MangaOCR").join("2025")));
    assert_eq!(
        urls,
        resolve_urls(&[
            "ONNX/MangaOCR/2025/README.md",
            "ONNX/MangaOCR/2025/config.json",
            "ONNX/MangaOCR/2025/decoder_model.onnx",
            "ONNX/MangaOCR/2025/encoder_model.onnx",
            "ONNX/MangaOCR/2025/generation_config.json",
            "ONNX/MangaOCR/2025/preprocessor_config.json",
            "ONNX/MangaOCR/2025/special_tokens_map.json",
            "ONNX/MangaOCR/2025/tokenizer.json",
            "ONNX/MangaOCR/2025/tokenizer_config.json",
            "ONNX/MangaOCR/2025/vocab.txt",
        ])
    );
}

#[test]
fn ensure_comic_text_detector_torch_requests_its_exact_urls() {
    let (root, result, urls) = record_urls(&[], ensure_comic_text_detector_torch);
    assert_eq!(result, Ok(root.path().join("Torch/ComicTextDetector/comictextdetector.pt")));
    assert_eq!(urls, resolve_urls(&["Torch/ComicTextDetector/comictextdetector.pt"]));
}

#[test]
fn ensure_aot_requests_its_exact_urls() {
    let (root, result, urls) = record_urls(&[], ensure_aot);
    assert_eq!(result, Ok(root.path().join("Torch/AOT/inpainting.ckpt")));
    assert_eq!(urls, resolve_urls(&["Torch/AOT/inpainting.ckpt"]));
}

/// The server answers 404: the pin cannot be met by scripted bytes and a permanent failure ends
/// the call after its one request, without any backoff.
#[test]
fn ensure_lama_mpe_requests_its_exact_url() {
    let (_root, result, urls) = record_urls(&[Step::Status(404, None)], ensure_lama_mpe);
    assert!(matches!(result, Err(ModelEnsureError::Failed(_))), "{result:?}");
    assert_eq!(urls, resolve_urls(&["Torch/LaMa_MPE/inpainting_lama_mpe.ckpt"]));
}

#[test]
fn ensure_lama_model_requests_the_config_then_the_named_checkpoint() {
    for (name, file) in [
        ("best.ckpt", "best.ckpt"),
        ("lama_large_512px.ckpt", "lama_large_512px.ckpt"),
        ("anime-manga-big-lama.pt", "anime-manga-big-lama.pt"),
        ("1anime-manga-big-lama.pt", "1anime-manga-big-lama.pt"),
        (" best.ckpt ", "best.ckpt"),
    ] {
        let (root, result, urls) = record_urls(&[], |root, ctx| ensure_lama_model(root, name, ctx));
        let checkpoint = format!("Torch/LaMa/models/{file}");
        assert_eq!(result.map(PathBuf::into_os_string), Ok(root.path().join(&checkpoint).into_os_string()), "{name}");
        assert_eq!(urls, resolve_urls(&["Torch/LaMa/config.yaml", &checkpoint]), "{name}");
    }
}

#[test]
fn unknown_model_keys_are_refused_before_any_request() {
    let _locale = super::english_locale_for_test();
    let (_root, result, urls) = record_urls(&[], |root, ctx| ensure_lama_model(root, "unknown.ckpt", ctx));
    assert!(matches!(&result, Err(ModelEnsureError::Failed(text)) if text.contains("unknown.ckpt")), "{result:?}");
    assert!(urls.is_empty(), "{urls:?}");
    let (_root, result, urls) = record_urls(&[], |root, ctx| ensure_paddle_ocr_full(root, "klingon_v5", ctx));
    assert!(matches!(&result, Err(ModelEnsureError::Failed(text)) if text.contains("klingon_v5")), "{result:?}");
    assert!(urls.is_empty(), "{urls:?}");
}

/// Writes `bytes` to the repository path `remote` under `root`, creating its directories.
fn put(root: &Path, remote: &str, bytes: &[u8]) {
    let path = root.join(remote);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap_or_else(|err| panic!("create {}: {err}", parent.display()));
    }
    write(&path, bytes);
}

#[test]
fn main_repo_status_reads_missing_partial_and_present() {
    let root = temp_root();
    let root = root.path();
    assert_eq!(main_repo_status(root, &PADDLE_DETECTOR), MainRepoStatus::Missing);
    assert_eq!(main_repo_on_disk_bytes(root, &PADDLE_DETECTOR), 0);

    // A `.part` alone is a started download.
    put(root, "ONNX/PaddleOCR/detection/v5/det.onnx.part", &[1; 100]);
    assert_eq!(main_repo_status(root, &PADDLE_DETECTOR), MainRepoStatus::Partial { bytes_on_disk: 100, files_present: 0 });

    put(root, "ONNX/PaddleOCR/detection/v5/config.json", &[2; 10]);
    assert_eq!(main_repo_status(root, &PADDLE_DETECTOR), MainRepoStatus::Partial { bytes_on_disk: 110, files_present: 1 });

    put(root, "ONNX/PaddleOCR/detection/v5/det.onnx", &[3; 5]);
    assert_eq!(main_repo_status(root, &PADDLE_DETECTOR), MainRepoStatus::Present);
    assert_eq!(main_repo_on_disk_bytes(root, &PADDLE_DETECTOR), 115);
}

#[test]
fn an_empty_main_repo_file_is_not_present() {
    let root = temp_root();
    put(root.path(), "Torch/LaMa/config.yaml", b"");
    assert_eq!(main_repo_status(root.path(), &LAMA_V2_CONFIG), MainRepoStatus::Missing);
}

/// A shared file alone does not make every entry that requires it look started, and an entry
/// that lost a required file can no longer run.
#[test]
fn main_repo_status_of_an_entry_with_requires() {
    let root = temp_root();
    let root = root.path();
    put(root, "Torch/LaMa/config.yaml", b"config");
    assert_eq!(main_repo_status(root, &LAMA_BEST), MainRepoStatus::Missing);
    assert_eq!(main_repo_on_disk_bytes(root, &LAMA_BEST), 0, "a required file is counted by its own entry");

    put(root, "Torch/LaMa/models/best.ckpt", &[4; 8]);
    assert_eq!(main_repo_status(root, &LAMA_BEST), MainRepoStatus::Present);
    assert_eq!(main_repo_on_disk_bytes(root, &LAMA_BEST), 8);

    std::fs::remove_file(root.join("Torch/LaMa/config.yaml")).expect("remove");
    assert_eq!(main_repo_status(root, &LAMA_BEST), MainRepoStatus::Partial { bytes_on_disk: 8, files_present: 1 });
}

#[test]
fn a_pinned_main_repo_file_is_present_only_at_its_pinned_size() {
    let root = temp_root();
    let root = root.path();
    put(root, LAMA_MPE_REMOTE, &[5; 16]);
    assert_eq!(main_repo_status(root, &LAMA_MPE), MainRepoStatus::Partial { bytes_on_disk: 16, files_present: 0 });

    // Sparse: stat-only probes never read it.
    let file = std::fs::OpenOptions::new().write(true).open(root.join(LAMA_MPE_REMOTE)).expect("open");
    file.set_len(LAMA_MPE_SIZE).expect("set_len");
    drop(file);
    put(root, &format!("{LAMA_MPE_REMOTE}.verified.json"), &[6; 32]);
    assert_eq!(main_repo_status(root, &LAMA_MPE), MainRepoStatus::Present);
    assert_eq!(main_repo_on_disk_bytes(root, &LAMA_MPE), LAMA_MPE_SIZE + 32);
}

/// Unknown paths read `None`, whatever the shipped listing holds.
#[test]
fn main_repo_manifest_size_of_an_unlisted_path_is_none() {
    assert_eq!(main_repo_manifest_size("no/such/file.bin"), None);
}

/// Delete of `entry` without a hook.
fn delete(root: &Path, entry: &crate::ai_models::registry::MainRepoEntry) -> Result<DeleteReport, DeleteError> {
    delete_main_repo_with(root, entry, None)
}

/// Puts the LaMa config and two v2 checkpoints under a fresh root.
fn two_lama_checkpoints() -> tempfile::TempDir {
    let root = temp_root();
    for remote in [LAMA_V2_CONFIG.files[0], LAMA_BEST.files[0], LAMA_ANIME_MANGA_BIG.files[0]] {
        put(root.path(), remote, b"data");
    }
    root
}

#[test]
fn the_hidden_lama_config_stays_while_a_checkpoint_is_present_and_goes_with_the_last() {
    let root = two_lama_checkpoints();
    let config = root.path().join(LAMA_V2_CONFIG.files[0]);

    let report = delete(root.path(), &LAMA_BEST).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(report.removed, vec![LAMA_BEST.files[0]]);
    assert_eq!(report.kept_shared, vec![LAMA_V2_CONFIG.files[0]]);
    assert!(config.exists());

    let report = delete(root.path(), &LAMA_ANIME_MANGA_BIG).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(report.removed, vec![LAMA_ANIME_MANGA_BIG.files[0], LAMA_V2_CONFIG.files[0]]);
    assert!(report.kept_shared.is_empty());
    assert!(!root.path().join("Torch").exists(), "the directories that became empty are pruned");

    assert_eq!(delete(root.path(), &LAMA_ANIME_MANGA_BIG).unwrap_or_else(|err| panic!("{err}")), DeleteReport::default());
}

#[test]
fn a_checkpoint_part_keeps_the_hidden_config() {
    let root = two_lama_checkpoints();
    delete(root.path(), &LAMA_ANIME_MANGA_BIG).unwrap_or_else(|err| panic!("{err}"));
    let local = root.path().join(LAMA_BEST.files[0]);
    let mut part = local.clone().into_os_string();
    part.push(".part");
    std::fs::rename(&local, PathBuf::from(part)).unwrap_or_else(|err| panic!("{err}"));
    put(root.path(), "Torch/LaMa/models/anime-manga-big-lama.pt", b"data");

    let report = delete(root.path(), &LAMA_ANIME_MANGA_BIG).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(report.kept_shared, vec![LAMA_V2_CONFIG.files[0]], "the unfinished checkpoint still needs it");
}

#[test]
fn a_recognizer_delete_keeps_the_shared_detector_a_leaf_of_its_own() {
    let root = temp_root();
    let entry = PADDLE_LANGUAGES[0].entry;
    for remote in PADDLE_DETECTOR.files.iter().chain(entry.files) {
        put(root.path(), remote, b"data");
    }

    let report = delete(root.path(), entry).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(report.removed.len(), entry.files.len());
    assert!(report.kept_shared.is_empty());
    assert_eq!(main_repo_status(root.path(), &PADDLE_DETECTOR), MainRepoStatus::Present);
}

#[test]
fn delete_removes_the_part_its_identity_and_the_verified_marker() {
    let root = temp_root();
    let remote = LAMA_MPE.files[0];
    let names = ["", ".verified.json", ".part", ".part.identity"];
    for suffix in names {
        put(root.path(), &format!("{remote}{suffix}"), b"data");
    }

    let report = delete(root.path(), &LAMA_MPE).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(report.removed, vec![remote]);
    for suffix in names {
        assert!(!root.path().join(format!("{remote}{suffix}")).exists(), "{suffix}");
    }
    assert_eq!(main_repo_status(root.path(), &LAMA_MPE), MainRepoStatus::Missing);
}

#[test]
fn a_held_file_key_is_busy_and_touches_nothing() {
    let root = two_lama_checkpoints();
    let local = root.path().join(LAMA_V2_CONFIG.files[0]);
    let guard = BusyGuard::try_acquire(&busy_key(&local)).unwrap_or_else(|_busy| panic!("key is free"));
    assert!(matches!(delete(root.path(), &LAMA_BEST), Err(DeleteError::Busy { id: "lama_best" })));
    drop(guard);
    assert_eq!(main_repo_status(root.path(), &LAMA_BEST), MainRepoStatus::Present);
}

#[test]
fn a_delete_in_the_gap_between_two_files_of_an_ensure_is_busy() {
    // The checkpoint being ensured has no bytes yet, so only the lock stands between the delete
    // of its sibling and the config this ensure has just fetched.
    let root = temp_root();
    put(root.path(), LAMA_ANIME_MANGA_BIG.files[0], b"data");
    let sibling_root = root.path().to_path_buf();
    SCRIPTED_SERVER.set(Some(Arc::new(ScriptedFetcher::new(&content(64, 51), &[]))));
    BEFORE_FETCH.set(Some(Box::new(move |url: &str| {
        if url.ends_with("best.ckpt") {
            assert!(sibling_root.join(LAMA_V2_CONFIG.files[0]).exists(), "the config came first");
            assert_eq!(main_repo_status(&sibling_root, &LAMA_BEST), MainRepoStatus::Missing, "this is the gap");
            let result = delete(&sibling_root, &LAMA_ANIME_MANGA_BIG);
            assert!(matches!(result, Err(DeleteError::Busy { id: "lama_anime_manga_big" })), "{result:?}");
        }
    })));
    let cancel = AtomicBool::new(false);
    let mut progress = |_: &ModelDownloadEvent| {};
    let result = ensure_main_repo_entry(root.path(), &LAMA_BEST, &mut EnsureCtx { cancel: &cancel, progress: &mut progress });
    BEFORE_FETCH.set(None);
    SCRIPTED_SERVER.set(None);

    assert_eq!(result, Ok(()));
    assert_eq!(main_repo_status(root.path(), &LAMA_BEST), MainRepoStatus::Present);
    assert_eq!(main_repo_status(root.path(), &LAMA_ANIME_MANGA_BIG), MainRepoStatus::Present, "nothing was removed");
    delete(root.path(), &LAMA_ANIME_MANGA_BIG).unwrap_or_else(|err| panic!("the ensure ended, so the lock is free: {err}"));
}

/// Asserts the delete holds no lock an ensure could block on while it unloads.
fn hook_outside_the_lock(_target: &DeleteTarget<'_>) -> Result<(), String> {
    assert!(main_repo_transaction_lock().try_read().is_ok(), "the hook runs between the claims");
    Ok(())
}

#[test]
fn the_hook_runs_outside_the_transaction_lock() {
    let root = two_lama_checkpoints();
    delete_main_repo_with(root.path(), &LAMA_BEST, Some(hook_outside_the_lock)).unwrap_or_else(|err| panic!("{err}"));
}

#[cfg(unix)]
#[test]
fn a_symlinked_directory_refuses_the_delete_and_its_target_is_untouched() {
    let (root, outside) = (temp_root(), temp_root());
    write(&outside.path().join("best.ckpt"), b"precious");
    std::fs::create_dir_all(root.path().join("Torch/LaMa")).expect("create dir");
    std::os::unix::fs::symlink(outside.path(), root.path().join("Torch/LaMa/models")).expect("symlink");

    let result = delete(root.path(), &LAMA_BEST);
    assert!(matches!(&result, Err(DeleteError::Symlinked { path }) if path.ends_with("Torch/LaMa/models")), "{result:?}");
    assert_eq!(read(&outside.path().join("best.ckpt")), b"precious");
}

#[cfg(unix)]
#[test]
fn a_final_file_symlink_of_an_entry_is_unlinked_and_its_target_stays() {
    let (root, outside) = (temp_root(), temp_root());
    write(&outside.path().join("aot.ckpt"), b"precious");
    let local = root.path().join(crate::ai_models::registry::AOT.files[0]);
    std::fs::create_dir_all(local.parent().expect("a parent")).expect("create dir");
    std::os::unix::fs::symlink(outside.path().join("aot.ckpt"), &local).expect("symlink");

    delete(root.path(), &crate::ai_models::registry::AOT).unwrap_or_else(|err| panic!("{err}"));
    assert!(std::fs::symlink_metadata(&local).is_err());
    assert_eq!(read(&outside.path().join("aot.ckpt")), b"precious");
}

/// Refuses every delete.
fn refusing_hook(_target: &DeleteTarget<'_>) -> Result<(), String> {
    Err("still loaded".to_owned())
}

#[test]
fn a_hook_failure_touches_nothing_and_a_delete_moves_the_revision() {
    let root = two_lama_checkpoints();
    let result = delete_main_repo_with(root.path(), &LAMA_BEST, Some(refusing_hook));
    assert!(matches!(&result, Err(DeleteError::Unload(text)) if text == "still loaded"), "{result:?}");
    assert_eq!(main_repo_status(root.path(), &LAMA_BEST), MainRepoStatus::Present);

    let before = crate::ai_models::store_revision::current();
    delete(root.path(), &LAMA_BEST).unwrap_or_else(|err| panic!("{err}"));
    assert!(crate::ai_models::store_revision::current() > before);
}
