/*
FILE HEADER (cleaning/tools/flux_fill.rs)
- Назначение: инструмент "AI редактирование области (FLUX.1 Fill)" вкладки cleaning
  на базе `RegionMaskInpaintToolBase`. Перерисовывает / удаляет содержимое под маской
  через Python AI backend (`inpaint.flux_fill`, стриминговый; `.unload`).
- Режимы (`FluxMode`):
  - `ObjectRemoval` (по умолчанию): удаление объекта под маской, фон достраивается.
  - `Inpaint`: генерация по текстовому промпту.
- Модель: a GGUF quant (`ms_config::Flux1FillQuant`) plus the diffusers components, the bundle
  `flux1_fill_package_specs`. Rust downloads them on the user's explicit request through the shared
  block (`ms_model_store::download_block`); a run with missing files is refused with that button's
  caption (`resolve_flux_paths`, stat-only, on the run's worker) and the request carries the
  absolute `gguf_path` + `components_dir`. The backend downloads nothing.
- Прогресс: кадры `progress` несут `step/total/label`.
- Wire: the `image ++ mask` request blob, the unload call, the strict result-PNG decode and the
  `CallError` mapping are the shared `tools::backend_call` ones; the streaming call stays here.
- UI: the quant picker (with a ✓/«скачать» hint) and its download block stay visible over the
  «Параметры (FLUX.1 Fill)» section, which is collapsed by default; seam matching (`seamless`,
  default on) is a toggle.
- Хранение настроек: отдельный файл `flux_fill_inpaint_settings.json`
  (см. `config::flux_fill_inpaint_settings_path`), loaded and saved on background threads; a test
  process neither reads nor writes it
  (`user_data_suppressed_by_tests`).
*/
use super::base::{CleaningTool, RegionMaskInpaintToolBase, RegionOverlayFrame, StrokePoint};
use super::region_edit_v2::engine_settings_file::user_data_suppressed_by_tests;
use crate::input::CleaningLabels;
use ms_input::{ContextId, InputFrame};
use ms_backend_ipc as backend_ipc;
use ms_canvas::CanvasView;
use ms_config::{self as config, Flux1FillQuant};
use ms_model_store::controller::{OcrModelDownloadController, OcrModelDownloadState, download_label_for_statuses};
use ms_model_store::download_block::{ModelDownloadAction, draw_ocr_model_download};
use ms_project::ProjectData;
use ms_local_ai::backend_health::ai_backend_offline_error;
use ms_sysprobe::ai_models::external::{ExternalModelSpec, ExternalModelStatus, external_model_status};
use ms_sysprobe::ai_models::external_catalog::{FLUX1_FILL_COMPONENTS, flux1_fill_gguf_spec, flux1_fill_package_specs};
use ms_widgets::{AiRequirement, WheelComboBox, WheelSlider};
use eframe::egui;
use super::region_png::{encode_color_image_png_rgba, encode_mask_png_luma};
use super::backend_call::{concat_image_mask, decode_region_answer_png, map_backend_call_error, unload_backend_call};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use ms_thread as thread;
use web_time::Duration;

// Loading the weights plus diffusion on a slow device may take a long time; allow a wide window.
const FLUX_BACKEND_CALL_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
const FLUX_UNLOAD_CALL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FluxMode {
    ObjectRemoval,
    Inpaint,
}

impl FluxMode {
    fn wire(self) -> &'static str {
        match self {
            FluxMode::ObjectRemoval => "object_removal",
            FluxMode::Inpaint => "inpaint",
        }
    }

    fn from_wire(value: &str) -> Self {
        match value.trim() {
            "inpaint" => FluxMode::Inpaint,
            _ => FluxMode::ObjectRemoval,
        }
    }
}

/// Persisted generation parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct FluxSettings {
    mode: String,
    quant: String,
    prompt: String,
    steps: u32,
    guidance: f32,
    seed: i64,
    max_seq: u32,
    max_side: u32,
    dilate: u32,
    feather: u32,
    seamless: bool,
    vae_tiling: bool,
    cpu_offload: bool,
    miopen_fast: bool,
}

impl Default for FluxSettings {
    fn default() -> Self {
        Self {
            mode: FluxMode::ObjectRemoval.wire().to_string(),
            quant: Flux1FillQuant::default().wire().to_string(),
            prompt: String::new(),
            steps: 28,
            guidance: 30.0,
            seed: -1,
            max_seq: 512,
            max_side: 1536,
            dilate: 4,
            feather: 3,
            seamless: true,
            vae_tiling: true,
            cpu_offload: false,
            miopen_fast: true,
        }
    }
}

/// Immutable snapshot handed to the worker run closure.
#[derive(Debug, Clone)]
struct FluxRunConfig {
    settings: FluxSettings,
}

/// What a run sends the backend, as wire strings. Resolved on the run's worker, never in draw.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FluxModelPaths {
    /// The selected quant's GGUF file.
    gguf_path: String,
    /// The diffusers components' directory.
    components_dir: String,
}

/// The installed files of `quant_token` under `side_models_root`. Stat-only, worker threads only.
///
/// # Errors
/// See [`flux_paths_with`].
fn resolve_flux_paths(side_models_root: &Path, quant_token: &str) -> Result<FluxModelPaths, String> {
    flux_paths_with(side_models_root, quant_token, &|spec| external_model_status(side_models_root, spec))
}

/// [`resolve_flux_paths`] over injected probe answers.
///
/// # Errors
/// The localized refusal: an unknown persisted quant, a file that is not installed (naming the
/// exact caption the download block shows for these answers), or a path that is not UTF-8.
fn flux_paths_with(side_models_root: &Path, quant_token: &str, status: &dyn Fn(&ExternalModelSpec) -> ExternalModelStatus) -> Result<FluxModelPaths, String> {
    let quant = Flux1FillQuant::from_key(quant_token).ok_or_else(|| tf!("cleaning.tools.flux.unknown_quant_error", quant = quant_token))?;
    let specs = flux1_fill_package_specs(quant);
    let statuses: Vec<(&ExternalModelSpec, ExternalModelStatus)> = specs.iter().map(|spec| (*spec, status(spec))).collect();
    if let Some((spec, answer)) = statuses.iter().find(|(_, answer)| *answer != ExternalModelStatus::Installed) {
        ms_log::runtime_log::log_info(format!("[cleaning] FLUX.1 Fill run refused, '{}' is not installed ({answer:?})", spec.id));
        return Err(tf!("cleaning.tools.flux.model_not_downloaded_error", button = download_label_for_statuses(&statuses)));
    }
    let gguf = flux1_fill_gguf_spec(quant);
    let file = gguf.files.first().ok_or_else(|| tf!("cleaning.tools.flux.unknown_quant_error", quant = quant_token))?;
    Ok(FluxModelPaths { gguf_path: wire_path(&gguf.local_dir(side_models_root).join(file.path))?, components_dir: wire_path(&FLUX1_FILL_COMPONENTS.local_dir(side_models_root))? })
}

/// A path as a wire string; never lossy.
fn wire_path(path: &Path) -> Result<String, String> {
    path.to_str().map(str::to_owned).ok_or_else(|| tf!("translation.ocr.model_path_not_utf8_error", path = path.display()))
}

/// The bundle of `quant_token`; `None` for a token this build does not know.
fn selected_specs(quant_token: &str) -> Option<[&'static ExternalModelSpec; 2]> {
    Flux1FillQuant::from_key(quant_token).map(flux1_fill_package_specs)
}

/// Builds the `inpaint.flux_fill` request header. `image_len` / `mask_len` split the blob.
fn flux_run_header(settings: &FluxSettings, mode: FluxMode, paths: &FluxModelPaths, image_len: usize, mask_len: usize) -> Value {
    json!({
        "image_len": image_len,
        "mask_len": mask_len,
        backend_ipc::protocol::HEADER_FLUX_GGUF_PATH: paths.gguf_path,
        backend_ipc::protocol::HEADER_FLUX_COMPONENTS_DIR: paths.components_dir,
        "params": {
            "mode": mode.wire(),
            "prompt": settings.prompt,
            "steps": settings.steps,
            "guidance": settings.guidance,
            "seed": settings.seed,
            "max_seq": settings.max_seq,
            "max_side": settings.max_side,
            "dilate": settings.dilate,
            "feather": settings.feather,
            "seamless": settings.seamless,
            "vae_tiling": settings.vae_tiling,
            "cpu_offload": settings.cpu_offload,
            "miopen_fast": settings.miopen_fast,
        },
    })
}

/// Live progress shared between the worker run thread and the editor UI.
#[derive(Default)]
struct FluxSharedProgress {
    active: bool,
    step: u64,
    total: u64,
    label: String,
}

pub struct FluxFillInpaintTool {
    inpaint_base: RegionMaskInpaintToolBase,
    settings: FluxSettings,
    unload_status: Option<String>,
    settings_rx: Option<Receiver<FluxSettings>>,
    settings_loaded: bool,
    dirty: bool,
    save_rx: Option<Receiver<()>>,
    progress: Arc<Mutex<FluxSharedProgress>>,
    /// Status and download of the quants; the job itself belongs to the job service.
    ///
    /// `Some` in the product; `None` in a TEST process (`user_data_suppressed_by_tests`), where a
    /// real controller reads the Hugging Face token and its probes could adopt — hash and
    /// mark — the developer's real model files. Without it the quants show their plain names
    /// and no download block is drawn.
    downloads: Option<OcrModelDownloadController>,
}

impl Default for FluxFillInpaintTool {
    fn default() -> Self {
        let mut tool = Self {
            // Flux pads to multiples of 16 server-side, so no forced selection multiple.
            inpaint_base: RegionMaskInpaintToolBase::new("flux_fill_inpaint", None),
            settings: FluxSettings::default(),
            unload_status: None,
            settings_rx: None,
            settings_loaded: false,
            dirty: false,
            save_rx: None,
            progress: Arc::new(Mutex::new(FluxSharedProgress::default())),
            downloads: (!user_data_suppressed_by_tests()).then(OcrModelDownloadController::new),
        };
        tool.request_settings_load();
        tool
    }
}

impl FluxFillInpaintTool {
    fn request_settings_load(&mut self) {
        let (tx, rx) = mpsc::channel();
        self.settings_rx = Some(rx);
        thread::spawn(move || {
            let _ = tx.send(load_flux_settings());
        });
    }

    fn poll_settings_load(&mut self) {
        let Some(rx) = self.settings_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(settings) => {
                self.settings = settings;
                self.settings_loaded = true;
                self.settings_rx = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.settings_loaded = true;
                self.settings_rx = None;
            }
        }
    }

    fn poll_and_maybe_save(&mut self) {
        if let Some(rx) = self.save_rx.as_ref() {
            match rx.try_recv() {
                Ok(()) | Err(TryRecvError::Disconnected) => self.save_rx = None,
                Err(TryRecvError::Empty) => return,
            }
        }
        if !self.dirty || !self.settings_loaded {
            return;
        }
        self.dirty = false;
        let settings = self.settings.clone();
        let (tx, rx) = mpsc::channel();
        self.save_rx = Some(rx);
        thread::spawn(move || {
            if let Err(err) = save_flux_settings(&settings) {
                ms_log::runtime_log::log_warn(format!(
                    "[cleaning] failed to save Flux Fill settings: {err}"
                ));
            }
            let _ = tx.send(());
        });
    }

    /// Per-frame status and job upkeep: the selected bundle gets the full probe (adoption of
    /// files found on disk included), the other quants a status for their dropdown mark.
    fn poll_downloads(&mut self, ctx: &egui::Context) {
        let Some(downloads) = self.downloads.as_mut() else {
            return;
        };
        if let Some(specs) = selected_specs(&self.settings.quant) {
            downloads.probe_unknown(&specs);
        }
        for &quant in Flux1FillQuant::all() {
            let spec = flux1_fill_gguf_spec(quant);
            if downloads.state_for(spec.id) == OcrModelDownloadState::Unknown {
                downloads.request_status(spec);
            }
        }
        if downloads.poll() || downloads.is_active() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn run_flux(
        image: &egui::ColorImage,
        mask: &egui::ColorImage,
        cfg: &FluxRunConfig,
        progress: &Arc<Mutex<FluxSharedProgress>>,
    ) -> Result<egui::ColorImage, String> {
        if image.size != mask.size {
            return Err(t!("cleaning.inpaint.size_mismatch_error").to_string());
        }
        let (width, height) = (image.size[0], image.size[1]);
        if width == 0 || height == 0 {
            return Ok(image.clone());
        }
        if !mask.pixels.iter().any(|px| px.a() > 0) {
            return Ok(image.clone());
        }
        let mode = FluxMode::from_wire(&cfg.settings.mode);
        if mode == FluxMode::Inpaint && cfg.settings.prompt.trim().is_empty() {
            return Err(t!("cleaning.tools.flux.prompt_required_error").to_string());
        }

        // Before any encoding: a run without its files stops here, naming the button to press.
        let paths = resolve_flux_paths(&config::side_models_dir(), &cfg.settings.quant)?;
        let image_png = encode_color_image_png_rgba(image)?;
        let mask_png = encode_mask_png_luma(mask)?;
        let header = flux_run_header(&cfg.settings, mode, &paths, image_png.len(), mask_png.len());
        let blob = concat_image_mask(&image_png, &mask_png);

        {
            let mut guard = lock_progress(progress);
            guard.active = true;
            guard.step = 0;
            guard.total = u64::from(cfg.settings.steps);
            guard.label = t!("cleaning.tools.flux.preparing_status").to_string();
        }
        let stream_result = flux_stream_call(header, &blob, |step, total, label| {
            let mut guard = lock_progress(progress);
            guard.step = step;
            guard.total = total;
            guard.label = label;
        });
        {
            let mut guard = lock_progress(progress);
            guard.active = false;
        }
        let (_response_header, out_bytes) = stream_result?;
        decode_region_answer_png(&out_bytes, width, height)
    }
}

impl CleaningTool for FluxFillInpaintTool {
    fn title(&self) -> &'static str {
        t!("cleaning.tools.flux.title")
    }

    fn ai_requirement(&self) -> Option<AiRequirement> {
        Some(AiRequirement::Torch)
    }

    fn deactivate(&mut self, _canvas: &mut CanvasView) {
        self.inpaint_base.cancel_selection();
    }

    fn draw_ui(&mut self, ui: &mut egui::Ui) {
        self.inpaint_base.draw_ui_hint(ui);
        ui.small(t!("cleaning.tools.flux.description_hint"));
        ui.small(t!("cleaning.tools.flux.explicit_download_hint"));
    }


    fn input_contexts(&self) -> Vec<ContextId> {
        self.inpaint_base.input_contexts()
    }

    fn apply_input(&mut self, input: &InputFrame) -> bool {
        self.inpaint_base.apply_input(input)
    }

    fn set_input_labels(&mut self, labels: &Arc<CleaningLabels>) {
        self.inpaint_base.set_input_labels(labels);
    }

    fn set_ai_backend_available(&mut self, available: bool) {
        self.inpaint_base.set_ai_backend_available(available);
    }

    fn set_ai_backend_torch_available(&mut self, available: bool) {
        self.inpaint_base.set_ai_backend_torch_available(available);
    }

    fn stroke_begin(&mut self, canvas: &mut CanvasView, point: StrokePoint) {
        self.inpaint_base.begin_selection(canvas, point);
    }

    fn stroke_update(&mut self, canvas: &mut CanvasView, _from: StrokePoint, to: StrokePoint) {
        self.inpaint_base.update_selection(canvas, to);
    }

    fn stroke_end(&mut self, canvas: &mut CanvasView) {
        self.inpaint_base.end_selection(canvas);
    }

    /// A cancelled selection claim (a second finger, focus loss) drops only the drag in flight.
    fn stroke_cancel(&mut self, _canvas: &mut CanvasView) {
        self.inpaint_base.abort_selection_drag();
    }

    fn draw_overlay_ui(
        &mut self,
        ctx: &egui::Context,
        canvas: &mut CanvasView,
        project: &ProjectData,
        input: &InputFrame,
    ) {
        self.poll_settings_load();
        self.poll_downloads(ctx);

        let run_config = FluxRunConfig {
            settings: self.settings.clone(),
        };
        let run_progress = Arc::clone(&self.progress);
        let ui_progress = Arc::clone(&self.progress);

        let FluxFillInpaintTool {
            inpaint_base,
            settings,
            unload_status,
            downloads,
            ..
        } = self;
        let mut changed = false;

        inpaint_base.draw_overlay_ui_custom(
            RegionOverlayFrame { ctx, canvas, project, input, window_title: t!("cleaning.tools.flux.title") },
            move |image, mask| Self::run_flux(image, mask, &run_config, &run_progress),
            |ui| {
                draw_flux_progress_ui(ui, &ui_progress);
                // Over the collapsed parameters: a run without its files names this button.
                changed |= draw_flux_model_ui(ui, settings, downloads.as_mut());
                egui::CollapsingHeader::new(t!("cleaning.tools.flux.params_heading")).id_salt("cleaning.tools.flux.params_heading")
                    .id_salt("cleaning_flux_params_collapse")
                    .default_open(false)
                    .show(ui, |ui| {
                        changed |= draw_flux_params_ui(ui, settings);
                        if ui.small_button(t!("cleaning.tools.flux.unload_button")).clicked() {
                            *unload_status = match unload_flux() {
                                Ok(()) => Some(t!("cleaning.tools.flux.unload_requested_status").to_string()),
                                Err(err) => Some(tf!("cleaning.inpaint.unload_error", err = err)),
                            };
                        }
                        if let Some(s) = unload_status.as_ref() {
                            ui.small(s);
                        }
                    });
            },
        );

        if changed {
            self.dirty = true;
        }
        self.poll_and_maybe_save();
    }

    fn draw_cursor(
        &mut self,
        ui: &mut egui::Ui,
        canvas: &CanvasView,
        pointer_scene_pos: Option<egui::Pos2>,
    ) {
        self.inpaint_base.draw_cursor(ui, canvas, pointer_scene_pos);
    }
}

/// The quant picker with each quant's state, and the download block of the selected bundle
/// (none without a controller: a test process). Returns `true` if the selection changed.
fn draw_flux_model_ui(ui: &mut egui::Ui, settings: &mut FluxSettings, downloads: Option<&mut OcrModelDownloadController>) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(t!("cleaning.tools.flux.quant_label"));
        let label = Flux1FillQuant::from_key(&settings.quant).map_or_else(|| settings.quant.clone(), |quant| quant_label(quant, downloads.as_deref()));
        WheelComboBox::from_id_salt("cleaning_flux_quant_picker")
            .selected_text(label)
            .show_ui(ui, |ui| {
                for &quant in Flux1FillQuant::all() {
                    let item = quant_label(quant, downloads.as_deref());
                    changed |= ui.selectable_value(&mut settings.quant, quant.wire().to_string(), item).changed();
                }
            });
    });
    match selected_specs(&settings.quant) {
        Some(specs) => {
            if let Some(downloads) = downloads {
                match draw_ocr_model_download(ui, &downloads.panel_snapshot(&specs)) {
                    ModelDownloadAction::Download => downloads.start_download(&specs),
                    ModelDownloadAction::Verify => downloads.start_verify(&specs),
                    ModelDownloadAction::Cancel => downloads.cancel(),
                    ModelDownloadAction::None => {}
                }
            }
        }
        None => {
            ui.colored_label(ms_theme::status::ERROR, tf!("cleaning.tools.flux.unknown_quant_error", quant = settings.quant));
        }
    }
    changed
}

/// Draws the Flux parameter editor. Returns `true` if any value changed.
fn draw_flux_params_ui(ui: &mut egui::Ui, settings: &mut FluxSettings) -> bool {
    let mut changed = false;
    let mut mode = FluxMode::from_wire(&settings.mode);

    ui.horizontal(|ui| {
        ui.label(t!("cleaning.common.mode_label"));
        let mode_label = match mode {
            FluxMode::ObjectRemoval => t!("cleaning.tools.flux.mode_remove_object"),
            FluxMode::Inpaint => t!("cleaning.tools.flux.mode_prompt_repaint"),
        };
        WheelComboBox::from_id_salt("cleaning_flux_mode_picker")
            .selected_text(mode_label)
            .show_ui(ui, |ui| {
                changed |= ui
                    .selectable_value(&mut mode, FluxMode::ObjectRemoval, t!("cleaning.tools.flux.mode_remove_object"))
                    .changed();
                changed |= ui
                    .selectable_value(&mut mode, FluxMode::Inpaint, t!("cleaning.tools.flux.mode_prompt_repaint"))
                    .changed();
            });
    });
    if mode.wire() != settings.mode {
        settings.mode = mode.wire().to_string();
        changed = true;
    }

    let prompt_hint = match mode {
        FluxMode::ObjectRemoval => t!("cleaning.tools.flux.prompt_optional_label"),
        FluxMode::Inpaint => t!("cleaning.tools.flux.prompt_repaint_label"),
    };
    ui.label(prompt_hint);
    changed |= ui
        .add(egui::TextEdit::multiline(&mut settings.prompt).desired_rows(2))
        .changed();

    changed |= ui
        .add(WheelSlider::new(&mut settings.steps, 1..=100).text(t!("cleaning.common.steps_label")))
        .changed();
    changed |= ui
        .add(WheelSlider::new(&mut settings.guidance, 0.0..=60.0).text("Guidance"))
        .changed();
    changed |= ui
        .add(WheelSlider::new(&mut settings.dilate, 0..=100).text(t!("cleaning.common.mask_expand_label")))
        .changed();
    changed |= ui
        .add(WheelSlider::new(&mut settings.feather, 0..=100).text(t!("cleaning.tools.flux.edge_feather_label")))
        .changed();
    changed |= ui
        .checkbox(&mut settings.seamless, t!("cleaning.tools.flux.edge_stitch_label"))
        .changed();

    egui::CollapsingHeader::new(t!("cleaning.tools.flux.advanced_heading")).id_salt("cleaning.tools.flux.advanced_heading")
        .id_salt("cleaning_flux_advanced_collapse")
        .default_open(false)
        .show(ui, |ui| {
            changed |= ui
                .add(WheelSlider::new(&mut settings.max_seq, 64..=512).text("Max tokens"))
                .changed();
            changed |= ui
                .add(WheelSlider::new(&mut settings.max_side, 256..=4096).text(t!("cleaning.tools.flux.max_side_label")))
                .changed();
            ui.horizontal(|ui| {
                ui.label(t!("cleaning.common.seed_label"));
                changed |= ui
                    .add(egui::DragValue::new(&mut settings.seed).speed(1.0))
                    .changed();
                if ui.small_button("🎲").clicked() {
                    settings.seed = -1;
                    changed = true;
                }
            });
            changed |= ui
                .checkbox(&mut settings.vae_tiling, "VAE tiling/slicing")
                .changed();
            changed |= ui
                .checkbox(&mut settings.cpu_offload, t!("cleaning.tools.flux.cpu_offload_label"))
                .changed();
            changed |= ui
                .checkbox(&mut settings.miopen_fast, "MIOpen Fast (ROCm)")
                .changed();
        });

    changed
}

/// A quant dropdown label: "✓" for a quant whose bundle is complete, a download hint while it is
/// known not to be, the plain token until the probes answer (always, without a controller).
fn quant_label(quant: Flux1FillQuant, downloads: Option<&OcrModelDownloadController>) -> String {
    match downloads {
        Some(downloads) => quant_label_for(quant.wire(), &downloads.panel_snapshot(&flux1_fill_package_specs(quant)).state),
        None => quant_label_for(quant.wire(), &OcrModelDownloadState::Unknown),
    }
}

/// [`quant_label`] over the bundle's aggregated state.
fn quant_label_for(quant: &str, state: &OcrModelDownloadState) -> String {
    match state {
        OcrModelDownloadState::Installed => format!("{quant} ✓"),
        OcrModelDownloadState::Missing | OcrModelDownloadState::Partial { .. } => tf!("cleaning.tools.flux.quant_download_label", quant = quant),
        OcrModelDownloadState::Unknown
        | OcrModelDownloadState::Checking
        | OcrModelDownloadState::Downloading(_)
        | OcrModelDownloadState::Verifying(_)
        | OcrModelDownloadState::Unavailable(_) => quant.to_string(),
    }
}

fn lock_progress(progress: &Mutex<FluxSharedProgress>) -> MutexGuard<'_, FluxSharedProgress> {
    match progress.lock() {
        Ok(guard) => guard,
        Err(poison) => poison.into_inner(),
    }
}

/// Draws the generation progress bar: steps, or the backend's label before they are known.
fn draw_flux_progress_ui(ui: &mut egui::Ui, progress: &Mutex<FluxSharedProgress>) {
    let (active, step, total, label) = {
        let g = lock_progress(progress);
        (g.active, g.step, g.total, g.label.clone())
    };
    if !active {
        return;
    }
    let fraction = if total > 0 {
        (step as f32 / total as f32).clamp(0.0, 1.0)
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

/// Streaming `inpaint.flux_fill` call. Each `progress` frame carries
/// `step`/`total`/`label` in the header (no preview blob).
fn flux_stream_call<F>(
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
            backend_ipc::protocol::METHOD_INPAINT_FLUX_FILL,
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
            FLUX_BACKEND_CALL_TIMEOUT,
        )
        .map_err(map_backend_call_error)
}

/// Asks the backend to drop the FLUX.1 Fill pipeline. Blocking, worker-thread only; the
/// `unloaded` flag (`false` = nothing was resident) is not a failure.
///
/// # Errors
/// The shared `backend_call` mapping of a failed call.
fn unload_flux() -> Result<(), String> {
    let _unloaded = unload_backend_call(backend_ipc::protocol::METHOD_INPAINT_FLUX_FILL_UNLOAD, FLUX_UNLOAD_CALL_TIMEOUT)?;
    Ok(())
}

/// Reads the settings file, falling back to the defaults for a missing, unreadable or
/// unparsable one. A test process reads nothing and gets the defaults
/// (`user_data_suppressed_by_tests`: the path is the user's real data directory). Runs on
/// a worker thread.
fn load_flux_settings() -> FluxSettings {
    if user_data_suppressed_by_tests() {
        return FluxSettings::default();
    }
    let path = config::flux_fill_inpaint_settings_path();
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(_) => return FluxSettings::default(),
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Writes the settings file, creating its directory. A test process writes nothing and answers
/// `Ok` (`user_data_suppressed_by_tests`). Runs on a worker thread.
///
/// # Errors
/// A user-facing message when the directory cannot be created, the settings cannot be
/// serialized, or the file cannot be written.
fn save_flux_settings(settings: &FluxSettings) -> Result<(), String> {
    if user_data_suppressed_by_tests() {
        return Ok(());
    }
    let path = config::flux_fill_inpaint_settings_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| tf!("cleaning.settings_io.create_dir_error", err = err))?;
    }
    let raw = serde_json::to_string_pretty(settings)
        .map_err(|err| tf!("cleaning.tools.flux.serialize_settings_error", err = err))?;
    fs::write(&path, raw).map_err(|err| tf!("cleaning.tools.flux.write_settings_error", err = err))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialized on the process-global locale lock, like every other locale-sensitive test
    /// in this crate.
    fn locale_guard() -> std::sync::MutexGuard<'static, ()> {
        let guard = config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let tag = ms_i18n::LocaleTag::parse("en").expect("the `en` tag parses");
        ms_i18n::set_locale(&tag).expect("the embedded English catalog installs");
        guard
    }

    /// A test process builds no download controller (its probes could adopt — hash and mark —
    /// the developer's real model files); the quants then show their plain names.
    #[test]
    fn a_test_process_builds_no_download_controller() {
        let tool = FluxFillInpaintTool::default();
        assert!(tool.downloads.is_none(), "no controller in a test process");
        let quant = Flux1FillQuant::all()[0];
        assert_eq!(quant_label(quant, None), quant_label_for(quant.wire(), &OcrModelDownloadState::Unknown));
    }

    #[test]
    fn mode_wire_roundtrip() {
        assert_eq!(FluxMode::from_wire("inpaint"), FluxMode::Inpaint);
        assert_eq!(FluxMode::from_wire("object_removal"), FluxMode::ObjectRemoval);
        assert_eq!(FluxMode::from_wire("bogus"), FluxMode::ObjectRemoval);
        assert_eq!(FluxMode::ObjectRemoval.wire(), "object_removal");
    }

    #[test]
    fn defaults_are_object_removal_q8() {
        let s = FluxSettings::default();
        assert_eq!(s.mode, "object_removal");
        assert_eq!(s.quant, "Q8_0");
        assert!(s.seamless);
        assert_eq!(Flux1FillQuant::from_key(&s.quant), Some(Flux1FillQuant::default()));
    }

    #[test]
    fn partial_json_uses_defaults() {
        let s: FluxSettings = serde_json::from_str("{}").expect("deserialize empty");
        assert_eq!(s.mode, "object_removal");
        assert_eq!(s.steps, 28);
    }

    #[test]
    fn quant_label_marks_downloaded() {
        assert_eq!(quant_label_for("Q8_0", &OcrModelDownloadState::Installed), "Q8_0 ✓");
        assert_eq!(quant_label_for("Q4_0", &OcrModelDownloadState::Missing), tf!("cleaning.tools.flux.quant_download_label", quant = "Q4_0"));
        assert_eq!(quant_label_for("Q8_0", &OcrModelDownloadState::Unknown), "Q8_0");
    }

    /// The persisted token and the wire agree for every quant the picker offers.
    #[test]
    fn every_quant_token_round_trips_through_the_settings_file() {
        for &quant in Flux1FillQuant::all() {
            let settings = FluxSettings { quant: quant.wire().to_string(), ..FluxSettings::default() };
            let raw = serde_json::to_string(&settings).expect("serialize");
            let back: FluxSettings = serde_json::from_str(&raw).expect("deserialize");
            assert_eq!(Flux1FillQuant::from_key(&back.quant), Some(quant));
            let specs = selected_specs(&back.quant).expect("a known token");
            assert_eq!(specs[1].id, flux1_fill_gguf_spec(quant).id);
        }
    }

    /// The refusal names the exact caption the download block shows for the same answers.
    #[test]
    fn a_run_without_its_files_is_refused_with_the_buttons_label() {
        let _locale = locale_guard();
        let root = Path::new("/models/side_models");
        let quant = Flux1FillQuant::default();
        let specs = flux1_fill_package_specs(quant);
        let missing = flux_paths_with(root, quant.wire(), &|_spec| ExternalModelStatus::Missing).expect_err("nothing is installed");
        let statuses: Vec<(&ExternalModelSpec, ExternalModelStatus)> = specs.iter().map(|spec| (*spec, ExternalModelStatus::Missing)).collect();
        let button = download_label_for_statuses(&statuses);
        assert_eq!(missing, tf!("cleaning.tools.flux.model_not_downloaded_error", button = button));

        // Half a bundle offers Resume, and the refusal follows it.
        let partial = |spec: &ExternalModelSpec| if spec.id == FLUX1_FILL_COMPONENTS.id { ExternalModelStatus::Installed } else { ExternalModelStatus::Partial { bytes_present: 1 } };
        let refused = flux_paths_with(root, quant.wire(), &partial).expect_err("the GGUF is unfinished");
        let statuses: Vec<(&ExternalModelSpec, ExternalModelStatus)> = specs.iter().map(|spec| (*spec, partial(spec))).collect();
        assert_eq!(refused, tf!("cleaning.tools.flux.model_not_downloaded_error", button = download_label_for_statuses(&statuses)));
    }

    #[test]
    fn an_unknown_persisted_quant_is_refused_never_replaced() {
        let refused = flux_paths_with(Path::new("/m"), "Q7_0", &|_spec| ExternalModelStatus::Installed).expect_err("unknown");
        assert_eq!(refused, tf!("cleaning.tools.flux.unknown_quant_error", quant = "Q7_0"));
        assert!(selected_specs("Q7_0").is_none());
    }

    /// Protocol v26: the request names the files, and no quant.
    #[test]
    fn the_request_carries_the_absolute_paths() {
        let root = Path::new("/models/side_models");
        let quant = Flux1FillQuant::Q4KS;
        let paths = flux_paths_with(root, quant.wire(), &|_spec| ExternalModelStatus::Installed).expect("installed");
        assert_eq!(paths.gguf_path, "/models/side_models/FLUX.1-Fill-dev-GGUF/flux1-fill-dev-Q4_K_S.gguf");
        assert_eq!(paths.components_dir, "/models/side_models/FLUX.1-Fill-dev-GGUF/components");
        let settings = FluxSettings::default();
        let header = flux_run_header(&settings, FluxMode::ObjectRemoval, &paths, 3, 4);
        assert_eq!(header[backend_ipc::protocol::HEADER_FLUX_GGUF_PATH], json!(paths.gguf_path));
        assert_eq!(header[backend_ipc::protocol::HEADER_FLUX_COMPONENTS_DIR], json!(paths.components_dir));
        assert_eq!((header["image_len"].as_u64(), header["mask_len"].as_u64()), (Some(3), Some(4)));
        assert!(header["params"].get("quant").is_none() && header.get("quant").is_none(), "{header}");
    }
}
