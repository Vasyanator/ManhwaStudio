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
- name the three sources and say what each of them needs (Torch, a running backend)
- hold the parameters a host persists nowhere and re-reads every frame (`MaskGenerationState`)
- run the detection on a worker thread and hand back a 0/255 alpha buffer
- draw the two reusable controls: the source picker and the source's own parameters

Key structures:
- `MaskSource`: the three backend text-detector sources, with `label()` and `requires_torch()`
- `MaskGenerationParams`: source and mask dilation — one `Copy` bundle
- `MaskGenerationState`: the params a host keeps between runs
- `GeneratedMask`: a validated 0/255 alpha buffer with its size
- `MaskGenerationJob`: a running detection (message channel + cancel flag + its latest
  model-download event); dropping it is the cancel — it sets the flag, which stops a model
  download the detection runs
- `MaskGenerationMessage`: what the worker sends (model-download events, the final answer)
- `MaskGenerationPoll`: what a host learns from one poll of a running job
- `MaskGenerationSpawner`: the type of `spawn_mask_generation`, so a host can hold the spawner
  in a field and its unit tests can install a stub instead of starting the real detector

Key functions:
- `spawn_mask_generation` / `poll_mask_generation`: the whole worker lifecycle
- `generate_mask`: the blocking detection, called only from the worker
- `draw_source_picker` / `draw_source_params` / `draw_progress` / `generate_button_hover_text`:
  the shared UI (`draw_progress` also shows a running job's model download through
  `ms_tab_translation::model_download_status`)

Notes:
NOTHING here may be called on the GUI thread except the `draw_*` helpers, `poll_*` and
`spawn_*`: every other function performs a blocking IPC round trip.

Contracts:
- Availability: every source except PaddleOCR requires Torch (`MaskSource::requires_torch`), and
  the whole section requires a reachable backend. `MaskSource::is_available` is the ONLY place
  that rule lives; a host that also blocks for a reason of its own (a busy worker, a locked
  frame) adds that reason beside it, never instead of it.
- Every source goes through the translation module's typed detector helpers; the answer is
  binary alpha in REGION coordinates, validated against the region size by `generate_mask`.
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
use ms_sysprobe::ai_models::{EnsureCtx, ModelDownloadEvent};
use ms_tab_translation::model_download_status::{ModelDownloadStatus, draw_model_download_status};
use ms_tab_translation::text_detector::{
    DetectFailure, TextDetectorAiCtdOptions, TextDetectorPaddleOcrOptions, detect_ai_ctd_mask_for_image,
    detect_paddle_mask_for_image, detect_surya_mask_for_image,
};
use ms_widgets::{WheelComboBox, WheelSlider};
use eframe::egui;
use egui::Color32;
use ms_thread as thread;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

/// Inclusive range the mask-dilation control offers, in region pixels.
const MASK_DILATE_RANGE: std::ops::RangeInclusive<i32> = 0..=30;

/// One backend source a mask can be generated from.
///
/// The three text detectors reach the backend through the translation module's typed helpers.
/// What the resulting mask MEANS is the consuming tool's business — this enum only says where
/// the pixels come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MaskSource {
    ComicTextDetector,
    PaddleOcr,
    Surya,
}

/// Every source, in the order the picker offers them: the cheapest first.
pub(super) const MASK_SOURCES: [MaskSource; 3] = [
    MaskSource::PaddleOcr,
    MaskSource::Surya,
    MaskSource::ComicTextDetector,
];

impl MaskSource {
    /// UI label of the source. Detector names are brand names and stay literal
    /// (`dev-docs/i18n_exclusions.md`).
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::ComicTextDetector => "ComicTextDetector",
            Self::PaddleOcr => "PaddleOCR",
            Self::Surya => "Surya",
        }
    }

    /// True when the source runs a Torch model in the Python backend and must
    /// therefore be disabled while the backend reports no Torch.
    pub(super) fn requires_torch(self) -> bool {
        match self {
            Self::PaddleOcr => false,
            Self::ComicTextDetector | Self::Surya => true,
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
}

impl Default for MaskGenerationParams {
    fn default() -> Self {
        Self {
            source: MaskSource::ComicTextDetector,
            dilate_size: 7,
        }
    }
}

/// Mask-generation state of one host: the shared parameters.
///
/// The running job is deliberately NOT part of it: a host owns the receiver, because what a
/// finished job may still be written into is the host's own state and its lifetime is the
/// host's to decide.
#[derive(Debug, Default)]
pub(super) struct MaskGenerationState {
    pub(super) params: MaskGenerationParams,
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
pub(super) type MaskGenerationSpawner = fn(egui::ColorImage, MaskGenerationParams) -> MaskGenerationJob;

/// Starts a detection on a worker thread and returns the job (channel + cancel flag).
///
/// `image` is moved into the worker: the detection encodes it to PNG, which must not happen on
/// the GUI thread. Model-download events of the detector sources go into the job's channel;
/// dropping the job stops such a download.
#[must_use]
pub(super) fn spawn_mask_generation(
    image: egui::ColorImage,
    params: MaskGenerationParams,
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
        let result = generate_mask(&image, params, &mut ctx);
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
/// thread. `ctx` carries the job's cancel flag and download sink into the detector sources
/// (their app-managed models).
///
/// # Errors
/// Returns a user-facing message when the backend fails, when the returned mask does not match
/// the region size, or when its buffer length is wrong. A cancelled model download becomes the
/// "generation cancelled" sentence; it only ever reaches a job its host already dropped.
pub(super) fn generate_mask(
    image: &egui::ColorImage,
    params: MaskGenerationParams,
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

    /// Draws the parameters of the selected source: the shared mask dilation.
    pub(super) fn draw_source_params(&mut self, ui: &mut egui::Ui) {
        ui.add(
            WheelSlider::new(&mut self.params.dilate_size, MASK_DILATE_RANGE)
                .text(t!("cleaning.common.mask_expand_label")),
        );
    }

    /// Draws the model download of the running `job`, if it performs one. The host's «cancel
    /// generation» drops the job, which stops that download.
    pub(super) fn draw_progress(&mut self, ui: &mut egui::Ui, job: Option<&MaskGenerationJob>) {
        if let Some(event) = job.and_then(MaskGenerationJob::download) {
            draw_model_download_status(ui, event);
        }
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
        MaskSource::ComicTextDetector | MaskSource::PaddleOcr | MaskSource::Surya => {
            t!("cleaning.mask_editor.send_region_hint").to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only PaddleOCR runs without Torch; every other mask source is gated on it.
    #[test]
    fn mask_source_torch_requirements() {
        assert!(!MaskSource::PaddleOcr.requires_torch());
        assert!(MaskSource::Surya.requires_torch());
        assert!(MaskSource::ComicTextDetector.requires_torch());
    }

    /// The catalog offers every source exactly once, so no host can present a partial list.
    #[test]
    fn the_source_catalog_is_complete_and_free_of_duplicates() {
        assert_eq!(MASK_SOURCES.len(), 3);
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
    }

    /// Availability needs the backend in every case and Torch only where the source does.
    #[test]
    fn availability_needs_the_backend_and_torch_where_required() {
        assert!(!MaskSource::PaddleOcr.is_available(false, true));
        assert!(MaskSource::PaddleOcr.is_available(true, false));
        assert!(!MaskSource::Surya.is_available(true, false));
        assert!(MaskSource::Surya.is_available(true, true));
        assert!(!MaskSource::Surya.is_available(false, true));
    }

    /// The generate-button tooltip names the blocking condition first (backend,
    /// then Torch) and otherwise describes the selected source.
    #[test]
    fn generate_hover_text_names_the_blocker() {
        assert_eq!(
            generate_button_hover_text(MaskSource::Surya, false, true),
            t!("cleaning.mask_editor.backend_unavailable_status")
        );
        assert_eq!(
            generate_button_hover_text(MaskSource::Surya, true, false),
            t!("cleaning.common.pytorch_not_installed_status")
        );
        assert_eq!(
            generate_button_hover_text(MaskSource::Surya, true, true),
            t!("cleaning.mask_editor.send_region_hint")
        );
        assert_eq!(
            generate_button_hover_text(MaskSource::PaddleOcr, true, false),
            t!("cleaning.mask_editor.send_region_hint")
        );
    }

    /// The default parameters name a source that exists and a dilation the control offers.
    #[test]
    fn default_params_are_in_the_catalogs() {
        let params = MaskGenerationParams::default();
        assert!(MASK_SOURCES.contains(&params.source));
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
}
