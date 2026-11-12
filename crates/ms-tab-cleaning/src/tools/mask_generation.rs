/*
File: cleaning/tools/mask_generation.rs

Purpose:
The host-neutral core of «Сгенерировать маску»: the catalog of backend mask sources, the
availability rules that decide which of them may run right now, the worker call that asks the
Python backend for a mask, and the conversion of its answer into a binary mask in REGION pixel
coordinates. It owns no editor state and draws no layout of its own, so every mask-carrying
tool can offer the same generation without a copy of any of it.

Two hosts consume it and neither may fork it:
- `base.rs::RegionMaskInpaintToolBase`, the detached region-editor window of the classic
  mask-inpaint tools;
- `region_edit_v2/host.rs`, the generic region-editing host behind «ИИ-редактор области»,
  which writes the answer into the selected layer of its `RegionFrame`'s mask stack.

Main responsibilities:
- name the four sources and say what each of them needs (Torch, a running backend)
- hold the parameters a host persists nowhere and re-reads every frame (`MaskGenerationState`)
- show the watermark models' state (`WatermarkDownloads`) with an explicit download block
- run the detection on a worker thread and hand back a 0/255 alpha buffer
- draw the two reusable controls: the source picker and the source's own parameters

Key structures:
- `MaskSource`: the four backend sources, with `label()` and `requires_torch()`
- `MaskGenerationParams`: source, mask dilation, watermark model — one `Copy` bundle
- `MaskGenerationState`: the params plus the watermark catalog state and the live progress
- `GeneratedMask`: a validated 0/255 alpha buffer with its size
- `MaskGenerationJob`: a running detection (message channel + cancel flag + its latest
  model-download event); dropping it is the cancel — it sets the flag, which stops a model
  download the detection runs
- `MaskGenerationMessage`: what the worker sends (model-download events, the final answer)
- `MaskGenerationPoll`: what a host learns from one poll of a running job
- `MaskGenerationSpawner`: the type of `spawn_mask_generation`, so a host can hold the spawner
  in a field and its unit tests can install a stub instead of starting the real detector
- `WatermarkProgress`, `WatermarkModelSpec`, `WatermarkDownloads`: the watermark source's extras,
  shared with the standalone `watermark_removal/` tool

Key functions:
- `spawn_mask_generation` / `poll_mask_generation`: the whole worker lifecycle
- `generate_mask`: the blocking detection, called only from the worker
- `draw_source_picker` / `draw_source_params` / `draw_progress` / `generate_button_hover_text`:
  the shared UI (`draw_progress` also shows a running job's model download through
  `ms_tab_translation::model_download_status`)
- `detect_watermark_mask`: the streaming watermark call; `resolve_watermark_dir`: the run gate
  and the `model_dir` of every watermark request, on the worker

Notes:
NOTHING here may be called on the GUI thread except the `draw_*` helpers, `poll_*` and
`spawn_*`: every other function performs a blocking IPC round trip.

Contracts:
- Availability: every source except PaddleOCR requires Torch (`MaskSource::requires_torch`), and
  the whole section requires a reachable backend. `MaskSource::is_available` is the ONLY place
  that rule lives; a host that also blocks for a reason of its own (a busy worker, a locked
  frame) adds that reason beside it, never instead of it.
- Text-detector sources go through the translation module's typed detector helpers; the
  watermark source calls `watermark.detect` itself under the same contract: the answer is binary
  alpha in REGION coordinates — an L8 mask PNG at the region resolution, decoded through
  `region_png::decode_mask_png` (the `ms_tools::png_wire` decoder plus the `ms_text_detect::mask`
  0/255 normalization and guard).
- Watermark model ids (`slbr` / `wdnet` / `splitnet`) are wire values and the persisted selection
  identity, so they stay literals; only the display label is an i18n key resolved at render time
  (the same split as `LamaModelSpec`). The catalog lives ONCE, here (`WATERMARK_MODEL_SPECS`); the
  mask source and the standalone `watermark_removal/` tool both read it from here.
- A unit test never starts a real detection: `spawn_mask_generation` reaches the backend and, for
  the Torch sources, downloads weights into `config::models_dir()` — for a test binary, whatever
  directory it was launched from. A host that starts detections holds the spawner in a
  `MaskGenerationSpawner` field defaulted to `spawn_mask_generation`, and its tests install a stub;
  the default is always the real spawner, so no product path changes.
- Detector model downloads are cancellable: `MaskGenerationJob` owns the `EnsureCtx` flag and sets
  it when dropped (both hosts' «cancel generation», editor / host drop); download events arrive as
  `ModelDownload` messages, the job keeps the latest and `draw_progress` draws it through
  `ms_tab_translation::model_download_status`, the one owner of that text and bar.
*/
use ms_backend_ipc as backend_ipc;
use ms_config as config;
use ms_local_ai::backend_health::ai_backend_offline_error;
use ms_model_store::controller::{OcrModelDownloadController, OcrModelDownloadState, download_label_for_statuses};
use ms_model_store::download_block::{ModelDownloadAction, draw_ocr_model_download};
use ms_sysprobe::ai_models::external::{ExternalModelSpec, ExternalModelStatus, external_model_status};
use ms_sysprobe::ai_models::external_catalog::{WatermarkModel, watermark_package_specs, watermark_weights_spec};
use ms_sysprobe::ai_models::{EnsureCtx, ModelDownloadEvent};
use ms_tab_translation::model_download_status::{ModelDownloadStatus, draw_model_download_status};
use ms_tab_translation::text_detector::{
    DetectFailure, TextDetectorAiCtdOptions, TextDetectorPaddleOcrOptions, detect_ai_ctd_mask_for_image,
    detect_paddle_mask_for_image, detect_surya_mask_for_image,
};
use super::region_png::{decode_mask_png, encode_color_image_png_rgba};
use ms_widgets::{WheelComboBox, WheelSlider};
use eframe::egui;
use egui::Color32;
use ms_thread as thread;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use web_time::Duration;

/// Per-message timeout of the streaming `watermark.detect` call. `wait_streaming`
/// restarts it on every frame received, so this bounds the gap BETWEEN frames.
const WATERMARK_DETECT_CALL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Long side the backend downscales the region to before running the detector.
/// The mask branch has to see the whole watermark at once, so the pass is not
/// tiled (`dev-docs/watermark_removal_plan.md` §3.3).
pub(super) const WATERMARK_DETECT_DOWNSCALE_TO: u32 = 512;
/// Binarization threshold the backend applies to the predicted soft mask.
const WATERMARK_DETECT_THRESHOLD: f32 = 0.5;
/// Default watermark model: best PSNR / mask F1 of the three (plan §7.2).
pub(super) const DEFAULT_WATERMARK_MODEL: &str = "slbr";
/// Inclusive range the mask-dilation control offers, in region pixels.
const MASK_DILATE_RANGE: std::ops::RangeInclusive<i32> = 0..=30;

/// One entry of the watermark-detector catalog.
///
/// `id` is the WIRE value sent as `params.model` and the persisted selection
/// identity, so it stays a literal; only `display_key` (an i18n catalog key
/// resolved at render time) is localized — same split as `LamaModelSpec`,
/// see `dev-docs/i18n_exclusions.md` §A5.
///
/// Shared with the standalone `watermark_removal/` tool, which selects from the
/// same catalog — the catalog must never be duplicated per tool.
#[derive(Debug, Clone, Copy)]
pub(super) struct WatermarkModelSpec {
    pub(super) id: &'static str,
    /// The catalog's model: its pinned files and display facts (a test checks the `id`).
    pub(super) model: WatermarkModel,
    display_key: &'static str,
}

impl WatermarkModelSpec {
    /// Localized display name of the model; falls back to the catalog key when
    /// the key is missing from the active locale.
    pub(super) fn display_name(self) -> &'static str {
        ms_i18n::lookup(self.display_key).unwrap_or(self.display_key)
    }
}

/// Fixed watermark-detector catalog, mirroring the backend's supported models.
pub(super) const WATERMARK_MODEL_SPECS: [WatermarkModelSpec; 3] = [
    WatermarkModelSpec {
        id: "slbr",
        model: WatermarkModel::Slbr,
        display_key: "cleaning.tools.watermark.model_slbr",
    },
    WatermarkModelSpec {
        id: "wdnet",
        model: WatermarkModel::Wdnet,
        display_key: "cleaning.tools.watermark.model_wdnet",
    },
    WatermarkModelSpec {
        id: "splitnet",
        model: WatermarkModel::SplitNet,
        display_key: "cleaning.tools.watermark.model_splitnet",
    },
];

/// The watermark models' download state, shared by the mask source and the standalone tool: one
/// controller over the pinned bundles (weights + network code). The job belongs to the job
/// service; a dropped view leaves it running.
#[derive(Debug, Default)]
pub(super) struct WatermarkDownloads {
    controller: OcrModelDownloadController,
}

impl WatermarkDownloads {
    /// Per-frame status and job upkeep: the selected model gets the full probe (adoption of files
    /// found on disk included), the others a status for their dropdown mark. Never touches the
    /// disk here.
    pub(super) fn poll(&mut self, ctx: &egui::Context, selected: WatermarkModelSpec) {
        self.controller.probe_unknown(&watermark_package_specs(selected.model));
        for spec in WATERMARK_MODEL_SPECS {
            for model_spec in watermark_package_specs(spec.model) {
                if self.controller.state_for(model_spec.id) == OcrModelDownloadState::Unknown {
                    self.controller.request_status(model_spec);
                }
            }
        }
        if self.controller.poll() || self.controller.is_active() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    /// The bundle's aggregated state.
    fn state(&self, spec: WatermarkModelSpec) -> OcrModelDownloadState {
        self.controller.panel_snapshot(&watermark_package_specs(spec.model)).state
    }

    /// Draws the download block of the selected model and carries out its click.
    pub(super) fn draw_block(&mut self, ui: &mut egui::Ui, selected: WatermarkModelSpec) {
        let specs = watermark_package_specs(selected.model);
        match draw_ocr_model_download(ui, &self.controller.panel_snapshot(&specs)) {
            ModelDownloadAction::Download => self.controller.start_download(&specs),
            ModelDownloadAction::Verify => self.controller.start_verify(&specs),
            ModelDownloadAction::Cancel => self.controller.cancel(),
            ModelDownloadAction::None => {}
        }
    }
}

/// The directory a run of `spec` sends under `side_models_root` (it holds the checkpoint and the
/// network code). Stat-only, worker threads only.
///
/// # Errors
/// See [`watermark_dir_with`].
pub(super) fn resolve_watermark_dir(side_models_root: &Path, spec: WatermarkModelSpec) -> Result<String, String> {
    watermark_dir_with(side_models_root, spec, &|model_spec| external_model_status(side_models_root, model_spec))
}

/// [`resolve_watermark_dir`] over injected probe answers.
///
/// # Errors
/// The localized refusal naming the exact caption the download block shows for these answers, or
/// a path that is not UTF-8.
fn watermark_dir_with(side_models_root: &Path, spec: WatermarkModelSpec, status: &dyn Fn(&ExternalModelSpec) -> ExternalModelStatus) -> Result<String, String> {
    let specs = watermark_package_specs(spec.model);
    let statuses: Vec<(&ExternalModelSpec, ExternalModelStatus)> = specs.iter().map(|model_spec| (*model_spec, status(model_spec))).collect();
    if let Some((model_spec, answer)) = statuses.iter().find(|(_, answer)| *answer != ExternalModelStatus::Installed) {
        ms_log::runtime_log::log_info(format!("[cleaning] watermark run refused, '{}' is not installed ({answer:?})", model_spec.id));
        return Err(tf!("cleaning.tools.watermark.model_not_downloaded_error", button = download_label_for_statuses(&statuses)));
    }
    let dir = watermark_weights_spec(spec.model).local_dir(side_models_root);
    dir.to_str().map(str::to_owned).ok_or_else(|| tf!("translation.ocr.model_path_not_utf8_error", path = dir.display()))
}

/// Live progress of a streaming `watermark.*` call, shared between the worker
/// that runs it and the editor UI that renders the progress bar.
///
/// Written by the mask-generation worker of this module and by the standalone
/// `watermark_removal/` tool, which streams `watermark.remove` with the same
/// step contract.
#[derive(Debug, Default)]
pub(super) struct WatermarkProgress {
    pub(super) active: bool,
    pub(super) step: u64,
    pub(super) total: u64,
    pub(super) label: String,
}

/// One backend source a mask can be generated from.
///
/// The three text detectors reach the backend through the translation module's typed helpers;
/// the watermark source streams `watermark.detect`. What the resulting mask MEANS is the
/// consuming tool's business — this enum only says where the pixels come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MaskSource {
    ComicTextDetector,
    PaddleOcr,
    Surya,
    Watermark,
}

/// Every source, in the order the picker offers them: the cheapest first, the watermark
/// detector — whose model is downloaded with its own block — last.
pub(super) const MASK_SOURCES: [MaskSource; 4] = [
    MaskSource::PaddleOcr,
    MaskSource::Surya,
    MaskSource::ComicTextDetector,
    MaskSource::Watermark,
];

impl MaskSource {
    /// UI label of the source. Detector names are brand names and stay literal
    /// (`dev-docs/i18n_exclusions.md`); the watermark source is a description and
    /// is localized.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::ComicTextDetector => "ComicTextDetector",
            Self::PaddleOcr => "PaddleOCR",
            Self::Surya => "Surya",
            Self::Watermark => t!("cleaning.mask_editor.source.watermark"),
        }
    }

    /// True when the source runs a Torch model in the Python backend and must
    /// therefore be disabled while the backend reports no Torch.
    pub(super) fn requires_torch(self) -> bool {
        match self {
            Self::PaddleOcr => false,
            Self::ComicTextDetector | Self::Surya | Self::Watermark => true,
        }
    }

    /// Whether this source could run right now: the backend answers, and Torch is present
    /// when the source needs it.
    ///
    /// This is the ONLY availability rule; a host that disables the button for a reason of
    /// its own (a busy worker, a locked frame) adds that reason beside this one and never
    /// instead of it.
    #[must_use]
    pub(super) fn is_available(self, backend_available: bool, torch_available: bool) -> bool {
        backend_available && (torch_available || !self.requires_torch())
    }
}

/// Everything a generation run needs beyond the pixels themselves.
#[derive(Debug, Clone, Copy)]
pub(super) struct MaskGenerationParams {
    pub(super) source: MaskSource,
    /// Dilation applied to the detected mask, in region pixels.
    pub(super) dilate_size: i32,
    /// Wire id of the selected watermark model; only used by the watermark source.
    pub(super) watermark_model: &'static str,
}

impl Default for MaskGenerationParams {
    fn default() -> Self {
        Self {
            source: MaskSource::ComicTextDetector,
            dilate_size: 7,
            watermark_model: DEFAULT_WATERMARK_MODEL,
        }
    }
}

/// Mask-generation state of one host: the shared parameters plus the watermark-source extras
/// (model state and streaming progress).
///
/// The running job is deliberately NOT part of it: a host owns the receiver, because what a
/// finished job may still be written into is the host's own state and its lifetime is the
/// host's to decide.
#[derive(Debug)]
pub(super) struct MaskGenerationState {
    pub(super) params: MaskGenerationParams,
    watermark_downloads: WatermarkDownloads,
    pub(super) watermark_progress: Arc<Mutex<WatermarkProgress>>,
}

impl Default for MaskGenerationState {
    fn default() -> Self {
        Self {
            params: MaskGenerationParams::default(),
            watermark_downloads: WatermarkDownloads::default(),
            watermark_progress: Arc::new(Mutex::new(WatermarkProgress::default())),
        }
    }
}

impl MaskGenerationState {
    /// Keeps the watermark models' state current while that source is selected. Call once per
    /// frame from the host's UI pass.
    pub(super) fn refresh_watermark_catalog(&mut self, ctx: &egui::Context) {
        if self.params.source == MaskSource::Watermark {
            self.watermark_downloads.poll(ctx, watermark_model_spec(self.params.watermark_model));
        }
    }
}

/// A validated detection answer: one byte per pixel, `0` (kept) or `255` (masked), row-major.
///
/// The buffer is binarized and its length is checked against `size` at construction, which is
/// what lets a consumer write it straight into an L8 mask layer.
#[derive(Clone)]
pub(super) struct GeneratedMask {
    size: [usize; 2],
    alpha: Vec<u8>,
}

// Hand-written: the payload is a megapixel buffer, and a derived `Debug` would dump all of it
// into a log line or a test failure. The geometry and the set-pixel count are what identify it.
impl std::fmt::Debug for GeneratedMask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeneratedMask")
            .field("size", &self.size)
            .field("set_px", &self.alpha.iter().filter(|value| **value != 0).count())
            .finish()
    }
}

impl GeneratedMask {
    /// `[width, height]` of the mask in region pixels.
    #[must_use]
    pub(super) fn size(&self) -> [usize; 2] {
        self.size
    }

    /// The 0/255 alpha buffer, `width * height` bytes, row-major.
    #[must_use]
    pub(super) fn alpha(&self) -> &[u8] {
        &self.alpha
    }

    /// Builds a mask from parts without a backend round trip.
    ///
    /// TEST ONLY, and deliberately unchecked: a consumer's tests must be able to hand their
    /// host a mask of a DELIBERATELY wrong shape to prove the refusal, which the production
    /// constructor ([`generate_mask`]) makes impossible by validating first.
    #[cfg(test)]
    #[must_use]
    pub(super) fn from_parts_for_test(size: [usize; 2], alpha: Vec<u8>) -> Self {
        Self { size, alpha }
    }

    /// The same mask as an opaque-white-over-transparent `ColorImage`, which is how the
    /// detached region editors of `base.rs` store their mask.
    #[must_use]
    pub(super) fn to_color_image(&self) -> egui::ColorImage {
        let mut mask = egui::ColorImage::filled(self.size, Color32::TRANSPARENT);
        for (dst, alpha) in mask.pixels.iter_mut().zip(&self.alpha) {
            if *alpha != 0 {
                *dst = Color32::from_rgba_unmultiplied(255, 255, 255, 255);
            }
        }
        mask
    }
}

/// What one poll of a mask-generation job tells its host.
///
/// `Failed` already carries the FULL localized sentence to show the user: a backend failure
/// and a dead worker read differently, and folding them into one message at the call site is
/// how the two hosts drifted apart before this module existed.
#[derive(Debug)]
pub(super) enum MaskGenerationPoll {
    /// No job is in flight.
    Idle,
    /// A job is running; the host should keep repainting.
    Running,
    Done(GeneratedMask),
    Failed(String),
}

/// One message of a mask-generation worker.
#[derive(Debug)]
pub(super) enum MaskGenerationMessage {
    /// A (thinned) model-download event of the detection; retries are progress, not failures.
    /// Drained by [`poll_mask_generation`] into the job's latest download.
    ModelDownload(ModelDownloadEvent),
    /// The detection's answer; the last message of a job.
    Finished(Result<GeneratedMask, String>),
}

/// A running detection: its message channel, its cancel flag and its latest model download.
///
/// Dropping the job IS the cancel: both hosts' «cancel generation», closing the editor and
/// dropping the host all drop it, and the drop sets the flag, so a model download the worker
/// runs stops (the staged bytes are kept for the next run) instead of finishing for nobody.
/// The detection call itself (a backend round trip) cannot be interrupted; its answer is
/// discarded on arrival.
#[derive(Debug)]
pub(super) struct MaskGenerationJob {
    rx: Receiver<MaskGenerationMessage>,
    cancel: Arc<AtomicBool>,
    download: ModelDownloadStatus,
}

impl MaskGenerationJob {
    /// A job over `rx` whose worker polls `cancel`.
    pub(super) fn new(rx: Receiver<MaskGenerationMessage>, cancel: Arc<AtomicBool>) -> Self {
        Self { rx, cancel, download: ModelDownloadStatus::default() }
    }

    /// The model download the detection is performing, if any (for `draw_progress`).
    pub(super) fn download(&self) -> Option<&ModelDownloadEvent> {
        self.download.current()
    }

    /// Blocks for the job's final answer, skipping download events; `None` when the worker
    /// is gone without one. Test helper: hosts poll instead.
    #[cfg(test)]
    pub(super) fn recv_finished(&self) -> Option<Result<GeneratedMask, String>> {
        loop {
            match self.rx.recv().ok()? {
                MaskGenerationMessage::ModelDownload(_) => {}
                MaskGenerationMessage::Finished(result) => return Some(result),
            }
        }
    }
}

impl Drop for MaskGenerationJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Signature of [`spawn_mask_generation`], so a host can hold the spawner instead of naming it
/// at the call site.
///
/// It exists for ONE reason: a host's unit tests must be able to exercise their own
/// mask-generation path without starting the real detector, which performs a backend round
/// trip and, for the Torch sources, a model download into the runtime data root. A host stores
/// this pointer, defaults it to `spawn_mask_generation` and lets its tests install a stub — see
/// `region_edit_v2::host::RegionEditHost::spawn_detection`.
pub(super) type MaskGenerationSpawner = fn(egui::ColorImage, MaskGenerationParams, Arc<Mutex<WatermarkProgress>>) -> MaskGenerationJob;

/// Starts a detection on a worker thread and returns the job (channel + cancel flag).
///
/// `image` is moved into the worker: the detection encodes it to PNG, which must not happen on
/// the GUI thread. `progress` is written only by the watermark source. Model-download events
/// of the detector sources go into the job's channel; dropping the job stops such a download.
#[must_use]
pub(super) fn spawn_mask_generation(
    image: egui::ColorImage,
    params: MaskGenerationParams,
    progress: Arc<Mutex<WatermarkProgress>>,
) -> MaskGenerationJob {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    thread::spawn(move || {
        let events = tx.clone();
        let mut forward = |event: &ModelDownloadEvent| {
            // A gone receiver means the job was dropped, which also set the cancel flag.
            let _ = events.send(MaskGenerationMessage::ModelDownload(event.clone()));
        };
        let mut ctx = EnsureCtx { cancel: &worker_cancel, progress: &mut forward };
        let result = generate_mask(&image, params, &progress, &mut ctx);
        // The receiver is gone when the host abandoned the job; there is nothing to report.
        let _ = tx.send(MaskGenerationMessage::Finished(result));
    });
    MaskGenerationJob::new(rx, cancel)
}

/// Polls a running job, clearing `job` on any terminal answer so the caller cannot poll a
/// finished job twice. Model-download events are drained into the job's latest download (the
/// job is `Running` meanwhile).
pub(super) fn poll_mask_generation(job: &mut Option<MaskGenerationJob>) -> MaskGenerationPoll {
    loop {
        let Some(running) = job.as_mut() else {
            return MaskGenerationPoll::Idle;
        };
        match running.rx.try_recv() {
            Ok(MaskGenerationMessage::ModelDownload(event)) => running.download.record(event),
            Ok(MaskGenerationMessage::Finished(Ok(mask))) => {
                *job = None;
                return MaskGenerationPoll::Done(mask);
            }
            Ok(MaskGenerationMessage::Finished(Err(err))) => {
                *job = None;
                return MaskGenerationPoll::Failed(tf!("cleaning.mask_editor.mask_gen_error", err = err));
            }
            Err(TryRecvError::Empty) => return MaskGenerationPoll::Running,
            Err(TryRecvError::Disconnected) => {
                *job = None;
                return MaskGenerationPoll::Failed(
                    t!("cleaning.mask_editor.mask_gen_thread_crashed_error").to_string(),
                );
            }
        }
    }
}

/// Runs the selected mask source on `image` and returns a binary mask in REGION coordinates.
///
/// Blocking: it performs a backend round trip and must only ever be called from a worker
/// thread. `watermark_progress` is written only by the watermark source. `ctx` carries the
/// job's cancel flag and download sink into the detector sources (their app-managed models).
///
/// # Errors
/// Returns a user-facing message when the backend fails, when the returned mask does not match
/// the region size, or when its buffer length is wrong. A cancelled model download becomes the
/// "generation cancelled" sentence; it only ever reaches a job its host already dropped.
pub(super) fn generate_mask(
    image: &egui::ColorImage,
    params: MaskGenerationParams,
    watermark_progress: &Arc<Mutex<WatermarkProgress>>,
    ctx: &mut EnsureCtx<'_>,
) -> Result<GeneratedMask, String> {
    let method_label = params.source.label();
    let (mask_size, mask_alpha) = match params.source {
        MaskSource::ComicTextDetector => {
            let options = TextDetectorAiCtdOptions {
                mask_dilate_size: params.dilate_size,
                ..TextDetectorAiCtdOptions::default()
            };
            detect_ai_ctd_mask_for_image(image, &options, ctx).map_err(detect_failure_text)?
        }
        MaskSource::PaddleOcr => {
            let options = TextDetectorPaddleOcrOptions {
                mask_dilate_size: params.dilate_size,
            };
            detect_paddle_mask_for_image(image, &options, ctx).map_err(detect_failure_text)?
        }
        MaskSource::Surya => detect_surya_mask_for_image(image, params.dilate_size, ctx).map_err(detect_failure_text)?,
        MaskSource::Watermark => detect_watermark_mask(image, params, watermark_progress)?,
    };
    let mask_w = usize::try_from(mask_size[0])
        .map_err(|_| tf!("cleaning.mask_editor.mask_width_too_large_error", method_label = method_label))?;
    let mask_h = usize::try_from(mask_size[1])
        .map_err(|_| tf!("cleaning.mask_editor.mask_height_too_large_error", method_label = method_label))?;
    if [mask_w, mask_h] != image.size {
        return Err(tf!("cleaning.mask_editor.mask_size_error", method_label = method_label, mask_w = mask_w, mask_h = mask_h, image = image.size[0], image_2 = image.size[1]));
    }
    let expected_len = mask_w.saturating_mul(mask_h);
    if expected_len != mask_alpha.len() {
        return Err(tf!("cleaning.mask_editor.mask_length_error", method_label = method_label, actual_len = mask_alpha.len(), expected_len = expected_len));
    }
    // Binarize here rather than at each consumer: an L8 mask layer's invariant is that it
    // holds only 0 and 255, and a soft edge from a detector would break the set-pixel counter
    // that the region frame derives its lock from.
    let alpha = mask_alpha
        .into_iter()
        .map(|value| if value == 0 { 0u8 } else { 255u8 })
        .collect();
    Ok(GeneratedMask {
        size: [mask_w, mask_h],
        alpha,
    })
}

/// The user-facing text of a detector failure (see [`generate_mask`] for the cancelled case).
fn detect_failure_text(failure: DetectFailure) -> String {
    match failure {
        DetectFailure::Cancelled => t!("cleaning.mask_editor.generation_cancelled_status").to_string(),
        DetectFailure::Failed(text) => text,
    }
}

impl MaskGenerationState {
    /// Draws the source picker: a `WheelComboBox` over [`MASK_SOURCES`], with the Torch-gated
    /// entries disabled and explaining themselves on hover.
    ///
    /// `id_salt` must be stable across frames and unique per host instance — the labels are
    /// localized, so the popup's open/closed state would otherwise be lost on a language switch
    /// (`egui-docs/05-ids-and-i18n.md` §2).
    pub(super) fn draw_source_picker(
        &mut self,
        ui: &mut egui::Ui,
        id_salt: impl std::hash::Hash + std::fmt::Debug,
        torch_available: bool,
    ) {
        let source = &mut self.params.source;
        WheelComboBox::from_id_salt(id_salt)
            .selected_text(source.label())
            .show_ui(ui, |ui| {
                for entry in MASK_SOURCES {
                    draw_mask_source_entry(ui, source, entry, torch_available);
                }
            });
    }

    /// Draws the parameters of the selected source: the shared mask dilation, and the model
    /// picker of the watermark source.
    pub(super) fn draw_source_params(&mut self, ui: &mut egui::Ui) {
        // Split borrow: the model picker writes the selection while reading the catalog
        // snapshot beside it, and both live in this struct.
        let Self {
            params,
            watermark_downloads,
            ..
        } = self;
        ui.add(
            WheelSlider::new(&mut params.dilate_size, MASK_DILATE_RANGE)
                .text(t!("cleaning.common.mask_expand_label")),
        );
        if params.source == MaskSource::Watermark {
            draw_watermark_model_picker_ui(ui, &mut params.watermark_model, watermark_downloads);
        }
    }

    /// Draws the download block of the watermark source (outside the host's foldable
    /// parameters: a refused run names its button), the model download of the running `job`
    /// (if it performs one), then the progress bar of a running watermark detection. The host's
    /// «cancel generation» drops the job, which stops that download.
    pub(super) fn draw_progress(&mut self, ui: &mut egui::Ui, job: Option<&MaskGenerationJob>) {
        if self.params.source == MaskSource::Watermark {
            self.watermark_downloads.draw_block(ui, watermark_model_spec(self.params.watermark_model));
        }
        if let Some(event) = job.and_then(MaskGenerationJob::download) {
            draw_model_download_status(ui, event);
        }
        draw_watermark_progress_ui(ui, &self.watermark_progress);
    }
}

/// Draws one entry of the mask-source dropdown and applies a click to `selected`.
///
/// Torch-backed sources are disabled while the backend reports no Torch and
/// explain that on hover, matching the tab-level AI gating.
fn draw_mask_source_entry(
    ui: &mut egui::Ui,
    selected: &mut MaskSource,
    source: MaskSource,
    torch_available: bool,
) {
    let enabled = torch_available || !source.requires_torch();
    let response = ui.add_enabled(
        enabled,
        egui::Button::new(source.label()).selected(*selected == source),
    );
    let response = if enabled {
        response
    } else {
        response.on_disabled_hover_text(
            egui::RichText::new(t!("cleaning.common.pytorch_not_installed_status"))
                .color(ms_theme::status::ERROR),
        )
    };
    if response.clicked() {
        *selected = source;
    }
}

/// Hover text of the «Сгенерировать маску» button: names the blocking condition
/// (backend offline, Torch missing) or describes what the selected source does.
pub(super) fn generate_button_hover_text(
    source: MaskSource,
    backend_available: bool,
    torch_available: bool,
) -> String {
    if !backend_available {
        return t!("cleaning.mask_editor.backend_unavailable_status").to_string();
    }
    if source.requires_torch() && !torch_available {
        return t!("cleaning.common.pytorch_not_installed_status").to_string();
    }
    match source {
        MaskSource::Watermark => t!("cleaning.tools.watermark.send_region_hint").to_string(),
        MaskSource::ComicTextDetector | MaskSource::PaddleOcr | MaskSource::Surya => {
            t!("cleaning.mask_editor.send_region_hint").to_string()
        }
    }
}

/// Model row of the watermark source: a `WheelComboBox` over the fixed catalog with each
/// model's ✓/«скачать» mark, plus the note that a run needs the explicit download.
pub(super) fn draw_watermark_model_picker_ui(
    ui: &mut egui::Ui,
    selected_model: &mut &'static str,
    downloads: &WatermarkDownloads,
) {
    ui.horizontal(|ui| {
        ui.label(t!("cleaning.tools.watermark.model_label"));
        let selected = watermark_model_spec(selected_model);
        let selected_text = watermark_model_label(selected, &downloads.state(selected));
        WheelComboBox::from_id_salt("cleaning_watermark_model_picker")
            .selected_text(selected_text)
            .show_ui(ui, |ui| {
                for spec in WATERMARK_MODEL_SPECS {
                    let label = watermark_model_label(spec, &downloads.state(spec));
                    let _changed = ui.selectable_value(selected_model, spec.id, label).changed();
                }
            });
    });
    ui.small(t!("cleaning.tools.watermark.explicit_download_hint"));
}

/// Dropdown label of a watermark model: `✓` when its code and weights are installed, a
/// «скачать» hint while they are known not to be, and the plain (localized) name otherwise.
fn watermark_model_label(spec: WatermarkModelSpec, state: &OcrModelDownloadState) -> String {
    let name = spec.display_name();
    match state {
        OcrModelDownloadState::Installed => format!("{name} ✓"),
        OcrModelDownloadState::Missing | OcrModelDownloadState::Partial { .. } => tf!("cleaning.tools.watermark.model_download_label", model = name),
        OcrModelDownloadState::Unknown
        | OcrModelDownloadState::Checking
        | OcrModelDownloadState::Downloading(_)
        | OcrModelDownloadState::Verifying(_)
        | OcrModelDownloadState::Unavailable(_) => name.to_string(),
    }
}

/// Catalog entry for a wire model id, falling back to the default model when the
/// id is unknown (a stored selection from a newer catalog must not break the UI).
pub(super) fn watermark_model_spec(model_id: &str) -> WatermarkModelSpec {
    WATERMARK_MODEL_SPECS
        .iter()
        .copied()
        .find(|spec| spec.id == model_id)
        .unwrap_or(WATERMARK_MODEL_SPECS[0])
}

/// Draws the progress bar of a running watermark detection; a no-op while idle.
pub(super) fn draw_watermark_progress_ui(ui: &mut egui::Ui, progress: &Mutex<WatermarkProgress>) {
    let (active, step, total, label) = {
        let guard = lock_watermark_progress(progress);
        (
            guard.active,
            guard.step,
            guard.total,
            guard.label.clone(),
        )
    };
    if !active {
        return;
    }
    // Step counters are far below 2^53, so the f64 conversion used for the fraction is exact.
    let fraction = if total > 0 {
        (step as f64 / total as f64).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let text = if total > 0 {
        tf!("cleaning.common.step_progress_status", step = step, total = total)
    } else {
        label
    };
    ui.add(egui::ProgressBar::new(fraction).text(text));
    ui.ctx().request_repaint();
}

/// Locks the shared watermark progress, recovering from a poisoned mutex: the
/// payload is display-only state, so a panicked writer must not kill the editor.
pub(super) fn lock_watermark_progress(
    progress: &Mutex<WatermarkProgress>,
) -> MutexGuard<'_, WatermarkProgress> {
    match progress.lock() {
        Ok(guard) => guard,
        Err(poison) => poison.into_inner(),
    }
}

/// Request header of a `watermark.detect` call. `model` is the wire id of the
/// catalog entry; `dilate_px` reuses the editor's shared mask-expansion control,
/// while the detection scale and threshold stay at the backend defaults (their
/// controls belong to the dedicated watermark tool).
fn watermark_detect_header(params: MaskGenerationParams, model_dir: &str) -> Value {
    json!({
        backend_ipc::protocol::HEADER_WATERMARK_MODEL_DIR: model_dir,
        "params": {
            "model": params.watermark_model,
            "downscale_to": WATERMARK_DETECT_DOWNSCALE_TO,
            "threshold": WATERMARK_DETECT_THRESHOLD,
            "dilate_px": params.dilate_size.clamp(0, 30),
        }
    })
}

/// Streams a `watermark.detect` call for `image` and returns the predicted mask
/// as `([w, h], alpha)` in region pixel coordinates (alpha is 0/255).
///
/// The response blob is an L8 PNG at the input resolution. `progress` is updated
/// from the `progress` frames and is always cleared before returning, including
/// on failure, so the editor never keeps a stuck progress bar.
///
/// # Errors
/// Returns the backend error message, the abort notice for an interrupted call,
/// or the unified offline message when the transport fails.
fn detect_watermark_mask(
    image: &egui::ColorImage,
    params: MaskGenerationParams,
    progress: &Arc<Mutex<WatermarkProgress>>,
) -> Result<([u32; 2], Vec<u8>), String> {
    if image.size[0] == 0 || image.size[1] == 0 {
        return Ok(([0, 0], Vec::new()));
    }
    // Before any encoding: a run without its files stops here, naming the button to press.
    let model_dir = resolve_watermark_dir(&config::side_models_dir(), watermark_model_spec(params.watermark_model))?;
    let image_png = encode_color_image_png_rgba(image)?;
    let header = watermark_detect_header(params, &model_dir);

    {
        let mut guard = lock_watermark_progress(progress);
        guard.active = true;
        guard.step = 0;
        guard.total = 0;
        guard.label = t!("cleaning.tools.watermark.preparing_status").to_string();
    }
    let stream_result =
        watermark_detect_stream_call(header, &image_png, |step, total, label| {
            let mut guard = lock_watermark_progress(progress);
            guard.step = step;
            guard.total = total;
            guard.label = label;
        });
    {
        let mut guard = lock_watermark_progress(progress);
        guard.active = false;
    }

    let (_response_header, mask_blob) = stream_result?;
    if mask_blob.is_empty() {
        return Err(t!("cleaning.tools.watermark.no_mask_result_error").to_string());
    }
    decode_mask_png(&mask_blob)
}

/// Issues the streaming `watermark.detect` request. Each `progress` frame carries
/// `step`/`total`/`label` in its header and no blob.
fn watermark_detect_stream_call<F>(
    header: Value,
    blob: &[u8],
    mut on_progress: F,
) -> Result<(Value, Vec<u8>), String>
where
    F: FnMut(u64, u64, String),
{
    let client = backend_ipc::shared_client().map_err(|_| ai_backend_offline_error().to_string())?;
    client
        .call_streaming(
            backend_ipc::protocol::METHOD_WATERMARK_DETECT,
            header,
            blob,
            |progress_header, _preview_blob| {
                let step = progress_header
                    .get("step")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let total = progress_header
                    .get("total")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let label = progress_header
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                on_progress(step, total, label);
            },
            WATERMARK_DETECT_CALL_TIMEOUT,
        )
        .map_err(map_watermark_call_error)
}

/// `CallError` → user-facing message for watermark calls, under the name the watermark
/// tool imports: the one mapping of `tools::backend_call` (backend errors verbatim, an abort
/// notice for an interrupt, the unified offline message for a transport failure).
pub(super) use super::backend_call::map_backend_call_error as map_watermark_call_error;

#[cfg(test)]
mod tests {
    use super::*;

    /// Only PaddleOCR runs without Torch; every other mask source is gated on it.
    #[test]
    fn mask_source_torch_requirements() {
        assert!(!MaskSource::PaddleOcr.requires_torch());
        assert!(MaskSource::Surya.requires_torch());
        assert!(MaskSource::ComicTextDetector.requires_torch());
        assert!(MaskSource::Watermark.requires_torch());
    }

    /// The catalog offers every source exactly once, so no host can present a partial list.
    #[test]
    fn the_source_catalog_is_complete_and_free_of_duplicates() {
        assert_eq!(MASK_SOURCES.len(), 4);
        for source in MASK_SOURCES {
            assert_eq!(
                MASK_SOURCES.iter().filter(|other| **other == source).count(),
                1,
                "{source:?} appears more than once in the catalog"
            );
        }
        assert!(MASK_SOURCES.contains(&MaskSource::PaddleOcr));
        assert!(MASK_SOURCES.contains(&MaskSource::Surya));
        assert!(MASK_SOURCES.contains(&MaskSource::ComicTextDetector));
        assert!(MASK_SOURCES.contains(&MaskSource::Watermark));
    }

    /// Availability needs the backend in every case and Torch only where the source does.
    #[test]
    fn availability_needs_the_backend_and_torch_where_required() {
        assert!(!MaskSource::PaddleOcr.is_available(false, true));
        assert!(MaskSource::PaddleOcr.is_available(true, false));
        assert!(!MaskSource::Surya.is_available(true, false));
        assert!(MaskSource::Surya.is_available(true, true));
        assert!(!MaskSource::Watermark.is_available(false, true));
    }

    /// The generate-button tooltip names the blocking condition first (backend,
    /// then Torch) and otherwise describes the selected source.
    #[test]
    fn generate_hover_text_names_the_blocker() {
        assert_eq!(
            generate_button_hover_text(MaskSource::Watermark, false, true),
            t!("cleaning.mask_editor.backend_unavailable_status")
        );
        assert_eq!(
            generate_button_hover_text(MaskSource::Watermark, true, false),
            t!("cleaning.common.pytorch_not_installed_status")
        );
        assert_eq!(
            generate_button_hover_text(MaskSource::Watermark, true, true),
            t!("cleaning.tools.watermark.send_region_hint")
        );
        assert_eq!(
            generate_button_hover_text(MaskSource::PaddleOcr, true, false),
            t!("cleaning.mask_editor.send_region_hint")
        );
    }

    /// The default parameters name a source that exists and a model in the catalog.
    #[test]
    fn default_params_are_in_the_catalogs() {
        let params = MaskGenerationParams::default();
        assert!(MASK_SOURCES.contains(&params.source));
        assert_eq!(params.watermark_model, DEFAULT_WATERMARK_MODEL);
        assert_eq!(watermark_model_spec(params.watermark_model).id, DEFAULT_WATERMARK_MODEL);
        assert!(MASK_DILATE_RANGE.contains(&params.dilate_size));
    }

    /// A generated mask keeps its NON-SQUARE geometry: the buffer is exactly `w * h` bytes,
    /// row-major, and the `ColorImage` conversion puts every set pixel back at its own index.
    /// A width/height swap would pass a length check and corrupt every row, so the test pins
    /// one pixel whose row and column differ.
    #[test]
    fn a_generated_mask_keeps_its_shape_and_stride() {
        let (w, h) = (5usize, 3usize);
        let mut alpha = vec![0u8; w * h];
        // Row 2, column 1 — distinct indices, so a transposed buffer lands elsewhere.
        alpha[2 * w + 1] = 200;
        let mask = GeneratedMask {
            size: [w, h],
            alpha: alpha.iter().map(|v| if *v == 0 { 0 } else { 255 }).collect(),
        };
        assert_eq!(mask.size(), [w, h]);
        assert_eq!(mask.alpha().len(), w * h);
        assert_eq!(mask.alpha()[2 * w + 1], 255);
        let image = mask.to_color_image();
        assert_eq!(image.size, [w, h]);
        assert_eq!(image.pixels.len(), w * h);
        assert_eq!(image.pixels[2 * w + 1].a(), 255);
        assert_eq!(image.pixels[2 * w + 2].a(), 0);
    }

    /// A poll of an empty slot is `Idle`, and a dropped worker becomes the crashed-thread
    /// sentence rather than an error wrapped as a backend failure.
    #[test]
    fn polling_reports_idle_and_a_dead_worker() {
        let mut rx: Option<MaskGenerationJob> = None;
        assert!(matches!(poll_mask_generation(&mut rx), MaskGenerationPoll::Idle));

        let (tx, receiver) = mpsc::channel::<MaskGenerationMessage>();
        drop(tx);
        let mut rx = Some(MaskGenerationJob::new(receiver, Arc::new(AtomicBool::new(false))));
        match poll_mask_generation(&mut rx) {
            MaskGenerationPoll::Failed(text) => {
                assert_eq!(text, t!("cleaning.mask_editor.mask_gen_thread_crashed_error"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(rx.is_none(), "a terminal poll must clear the receiver");
    }

    /// A backend failure reaches the host as the localized generation-error sentence, and the
    /// receiver is cleared so the job cannot be polled twice.
    #[test]
    fn a_backend_failure_becomes_the_generation_error_sentence() {
        let (tx, receiver) = mpsc::channel::<MaskGenerationMessage>();
        tx.send(MaskGenerationMessage::Finished(Err("boom".to_string()))).expect("the receiver is alive");
        let mut rx = Some(MaskGenerationJob::new(receiver, Arc::new(AtomicBool::new(false))));
        match poll_mask_generation(&mut rx) {
            MaskGenerationPoll::Failed(text) => {
                assert_eq!(text, tf!("cleaning.mask_editor.mask_gen_error", err = "boom"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert!(rx.is_none());
        assert!(matches!(poll_mask_generation(&mut rx), MaskGenerationPoll::Idle));
    }

    /// Download events keep a job running (they are drained, not terminal; the latest is kept
    /// for the progress), and dropping the job — every host's cancel — raises the flag the
    /// worker's model download polls.
    #[test]
    fn download_events_keep_a_job_running_and_dropping_it_cancels() {
        let (tx, receiver) = mpsc::channel::<MaskGenerationMessage>();
        let cancel = Arc::new(AtomicBool::new(false));
        let event = ModelDownloadEvent {
            file: "Torch/ComicTextDetector/comictextdetector.pt".to_string(),
            file_index: 0,
            file_count: 1,
            phase: ms_sysprobe::ai_models::ModelDownloadPhase::Downloading,
            staged: 10,
            total: Some(100),
        };
        tx.send(MaskGenerationMessage::ModelDownload(event.clone())).expect("the receiver is alive");
        tx.send(MaskGenerationMessage::ModelDownload(event.clone())).expect("the receiver is alive");
        let mut job = Some(MaskGenerationJob::new(receiver, Arc::clone(&cancel)));
        assert!(matches!(poll_mask_generation(&mut job), MaskGenerationPoll::Running));
        assert_eq!(job.as_ref().and_then(MaskGenerationJob::download), Some(&event), "the drained event is kept for the progress");
        assert!(!cancel.load(Ordering::Relaxed));
        drop(job.take());
        assert!(cancel.load(Ordering::Relaxed), "dropping the job must cancel its download");
    }

    /// The refusal names the exact caption the download block shows for the same answers.
    #[test]
    fn a_run_without_its_model_is_refused_with_the_buttons_label() {
        let root = Path::new("/models/side_models");
        let spec = watermark_model_spec("slbr");
        let refused = watermark_dir_with(root, spec, &|_model_spec| ExternalModelStatus::Missing).expect_err("nothing is installed");
        let specs = watermark_package_specs(spec.model);
        let statuses: Vec<(&ExternalModelSpec, ExternalModelStatus)> = specs.iter().map(|model_spec| (*model_spec, ExternalModelStatus::Missing)).collect();
        assert_eq!(refused, tf!("cleaning.tools.watermark.model_not_downloaded_error", button = download_label_for_statuses(&statuses)));
    }

    /// Weights without the network code are no model: the run needs both.
    #[test]
    fn the_run_gate_covers_the_whole_bundle() {
        let root = Path::new("/models/side_models");
        let spec = watermark_model_spec("wdnet");
        let weights = watermark_weights_spec(spec.model).id;
        let answer = watermark_dir_with(root, spec, &|model_spec| if model_spec.id == weights { ExternalModelStatus::Installed } else { ExternalModelStatus::Missing });
        assert!(answer.is_err());
        let dir = watermark_dir_with(root, spec, &|_model_spec| ExternalModelStatus::Installed).expect("installed");
        assert_eq!(dir, "/models/side_models/WatermarkRemoval/wdnet");
    }

    /// Watermark catalog ids are WIRE values sent as `params.model` and are the persisted
    /// selection identity: they must stay these exact literals, the default selection must be
    /// one of them, and an id from a newer build must fall back to the default rather than
    /// yielding an empty label.
    #[test]
    fn watermark_catalog_ids_are_wire_literals() {
        let ids: Vec<&str> = WATERMARK_MODEL_SPECS.iter().map(|spec| spec.id).collect();
        assert_eq!(ids, vec!["slbr", "wdnet", "splitnet"]);
        assert_eq!(DEFAULT_WATERMARK_MODEL, "slbr");
        assert_eq!(watermark_model_spec("wdnet").id, "wdnet");
        assert_eq!(watermark_model_spec("nope").id, DEFAULT_WATERMARK_MODEL);
        for spec in WATERMARK_MODEL_SPECS {
            assert_eq!(spec.model.key(), spec.id);
        }
    }

    /// The dropdown label marks a ready model with ✓, offers the download hint
    /// while the bundle is missing, and stays plain before the probe answers.
    #[test]
    fn watermark_model_label_marks_downloaded() {
        let spec = watermark_model_spec("slbr");
        let name = spec.display_name();
        assert_eq!(watermark_model_label(spec, &OcrModelDownloadState::Installed), format!("{name} ✓"));
        assert_eq!(
            watermark_model_label(spec, &OcrModelDownloadState::Missing),
            tf!("cleaning.tools.watermark.model_download_label", model = name)
        );
        assert_eq!(watermark_model_label(spec, &OcrModelDownloadState::Unknown), name.to_string());
    }

    /// The detect header carries the wire model id plus the fixed detection
    /// parameters, with the editor's shared dilation control clamped to the
    /// slider range the backend expects.
    #[test]
    fn watermark_detect_header_shape() {
        let params = MaskGenerationParams {
            source: MaskSource::Watermark,
            dilate_size: 99,
            watermark_model: "splitnet",
        };
        let header = watermark_detect_header(params, "/models/side_models/WatermarkRemoval/splitnet");
        assert_eq!(header[backend_ipc::protocol::HEADER_WATERMARK_MODEL_DIR].as_str(), Some("/models/side_models/WatermarkRemoval/splitnet"));
        assert!(header["params"].is_object(), "params must be an object");
        assert_eq!(header["params"]["model"].as_str(), Some("splitnet"));
        assert_eq!(header["params"]["downscale_to"].as_u64(), Some(512));
        assert_eq!(header["params"]["dilate_px"].as_i64(), Some(30));
        let threshold = header["params"]["threshold"].as_f64().unwrap_or(-1.0);
        assert!((threshold - 0.5).abs() < 1e-6, "threshold was {threshold}");
    }
}
