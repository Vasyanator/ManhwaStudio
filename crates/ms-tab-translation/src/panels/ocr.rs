/*
FILE OVERVIEW: crates/ms-tab-translation/src/panels/ocr.rs
UI for Translation panel "Распознавание текста".

Main types:
- `OcrPanelOptions`: user OCR options (engine/langs/model/behavior toggles).
- `OcrPanelActions`: UI actions emitted to tab controller.
- `OcrSelectionHints`: the binding texts and held state of the two canvas OCR selections.
- `OcrPanelStatus`: the shown engine's load state, last error / result and live AI API request.

Main functions:
- `draw_ocr_panel`: renders OCR controls and last OCR preview.
- `selected_mode_requirement`: crate-visible single owner of the runtime the
  selected engine+model needs (the tab's Torch status delegates to it).

UI specifics:
- Runtime engine-selection buttons are `AiButton`s gated on a per-engine
  `AiRequirement` (optimistic while the capability is unknown) with a runtime
  marker badge; AiApi stays a plain ungated selectable. The selected engine's
  options interface and the load button are disabled together when the selected
  engine+model requirement is known-unavailable. Capabilities are read from the
  process-global `AiCaps::current`, not passed in.
- EasyOCR selected languages are shown as removable rows with full names.
- EasyOCR/PaddleOCR model dropdown options are alphabetically sorted by title.
- The PaddleOCR selection is spelled canonically through `ms_sysprobe`'s one alias table
  (`canonical_paddle_language_key`); an unknown key is kept, shown raw in the picker with a red
  line under it, and the run refuses it. It is never replaced by another language.
- The AI API engine options are the shared `ms_ai_api::draw_connection` widget
  (state in `OcrPanelOptions::ai_api`, requests in `OcrPanelActions::ai_api`),
  inside a collapsible "service, key and instruction" section (the shared
  `panels::section_header_button`, open state `ai_api_connection_open`, collapsed
  by default and not persisted, like the MT panel's connection section), wrapped
  in the OCR panel's own height-capped `ScrollArea` and 300 px width. Before it is drawn an
  untouched default system instruction is re-worded for the OCR input language
  (`OcrPanelOptions::sync_default_ai_api_instruction`, `OcrPanelModelView::source_lang`; the
  rule is `ocr::is_default_ai_api_ocr_instruction`); a user-edited one is kept.
- The shared `ms_ai_api::draw_generation_status` widget (live phase, received
  characters, "Stop" -> `OcrPanelActions::stop_generation`) sits right before the
  "Статус:" block, outside the engine options, whenever an AI API request is in flight.
- While the shown engine's load / recognize downloads an app-managed model (state
  `DownloadingModel`), the status line is followed by that download
  (`model_download_status::draw_model_download_status`, `OcrPanelModelView::engine_download`)
  and a Cancel -> `OcrPanelActions::cancel_model_download`.
- Legacy local PaddleOCR engine keys are normalized back to `PaddleOCR`
  by the Translation tab loader.
- External-model engines (Baberu OCR, PaddleOCR-VL, EasyOCR, Surya, MangaOCR's PyTorch choice)
  show the shared download block (`panels::ocr_model_download`) for their bundle
  (`ocr::external_model_specs`: EasyOCR the model of the selected languages' script, Surya both
  checkpoints) under their options;
  their load button is enabled only once the bundle is `Installed`. An EasyOCR language list
  easyocr cannot read is explained by a red line (`ocr::easyocr_lang_error_message`) and
  blocks the load button instead. Baberu OCR sits on the second engine
  row with a "ja/zh/en only" hint and a warning when the MT source language is
  Korean (`OcrPanelModelView::korean_source`). PaddleOCR-VL has a weight-variant
  `WheelComboBox` (`OcrPanelOptions::paddle_vl_model`) above the script restriction.
- PaddleOCR and Surya, which are also text detectors, each have their own "create mask and
  text blocks" parameter (`paddle_detect_mask` / `surya_detect_mask`, `draw_detect_mask_checkbox`):
  a selection OCR then also runs that engine's detector on the selected area (the tab's trigger).
- NeuroLate (cloud, paid per text block) is a plain ungated selectable like AI API. Its body is
  the tab's ONE NeuroLate settings block (`crate::neurolate::draw_neurolate_settings` with the
  "create mask and text blocks" checkbox, id salt `translation.ocr.neurolate`, shared store with
  the detector panel, edits folded into `options_changed`) and the key + limit panel
  (`ms_ai_api::neurolate::draw_neurolate_key_panel`, actions in
  `OcrPanelActions::neurolate_key`). While a request of the selected NeuroLate engine is in
  flight the generation widget is replaced by a spinner, "Waiting for NeuroLate…" and a Stop
  (`OcrPanelActions::stop_generation`): the result is dropped, the request may still be charged.
- The selection hints name the bindings of the canvas gestures (`OcrSelectionHints`, from the
  input registry), finger alternatives included: which OCR a finger long-press drag makes is a
  binding (`translation.ocr.quick_rect` by default), not a panel setting. A title's stored
  `OCR.finger_selection` is ignored.
*/

use crate::model_download_status::draw_model_download_status;
use crate::ocr::{
    CharReplacementRule, OcrEngine, OcrLoadState, OcrRecognizeResult, default_ai_api_ocr_instruction,
    easyocr_lang_error_message, easyocr_selection, external_model_specs, is_default_ai_api_ocr_instruction, manga_model_is_torch,
};
use crate::ocr_model_download::{OcrModelPanelSnapshot, bundle_key};
use crate::panels::ocr_model_download::{ModelDownloadAction, draw_ocr_model_download, load_blocked_reason};
use crate::panels::section_header_button;
pub(crate) use ms_model_store::display::paddle_vl_variant_label;
use ms_sysprobe::ai_models::ModelDownloadEvent;
use ms_sysprobe::ai_models::external_catalog::PaddleVlVariant;
use ms_ai_api::{AiApiConnectionActions, AiApiConnectionState, GenerationSnapshot, draw_connection, draw_generation_status};
use crate::panels::ocr_langs::{
    EASYOCR_FULL_LANGUAGES, EASYOCR_MAIN_LANGUAGES, PADDLEOCR_FULL_LANGUAGES,
    PADDLEOCR_MAIN_LANGUAGES, lang_label,
};
use ms_widgets::{AiButton, AiCaps, AiRequirement, WheelComboBox};
use crate::neurolate::{NeurolateSettings, NeurolateSettingsView, draw_neurolate_settings};
use ms_ai_api::neurolate::{NeurolateKeyActions, NeurolateKeyPanel, draw_neurolate_key_panel};
use ms_project::ComicType;

/// Id salt of the NeuroLate section in this panel (the key panel scopes itself with `_key`).
const NEUROLATE_ID_SALT: &str = "translation.ocr.neurolate";

/// Runtime (not `const`) because `t!` is not const; resolves the active catalog value.
#[must_use]
fn pytorch_unavailable_hint() -> &'static str {
    t!("translation.common.pytorch_not_installed_status")
}
const OCR_AI_API_PANEL_OUTSIDE_HEIGHT_RESERVE: f32 = 300.0;

#[derive(Debug, Clone)]
pub struct OcrPanelOptions {
    pub engine: OcrEngine,
    pub manga_model: String,
    pub paddle_lang: String,
    pub paddle_show_full_langs: bool,
    /// PaddleOCR parameter: a selection OCR also runs the PaddleOCR text detector on the same
    /// area and replaces the detector mask and blocks inside it. Persisted per title as
    /// `OCR.params.paddle.detect_mask`; default off.
    pub paddle_detect_mask: bool,
    pub paddle_vl_script: String,
    /// Selected PaddleOCR-VL weights; persisted per title as `OCR.params.paddle_vl.model`.
    pub paddle_vl_model: PaddleVlVariant,
    pub easy_langs: String,
    pub easy_lang_to_add: String,
    pub easy_show_full_langs: bool,
    pub surya_task_name: String,
    pub surya_recognize_math: bool,
    pub surya_sort_lines: bool,
    pub surya_drop_repeated_text: bool,
    pub surya_max_sliding_window: u32,
    pub surya_max_tokens: u32,
    /// Surya parameter: a selection OCR also runs the Surya text detector on the same area and
    /// replaces the detector mask and blocks inside it. Persisted per title as
    /// `OCR.params.surya.detect_mask`; default off.
    pub surya_detect_mask: bool,
    /// AI API engine connection (service, model, system instruction are persisted by the tab).
    pub ai_api: AiApiConnectionState,
    /// The AI API "service, key and instruction" section is expanded (UI-only, not persisted).
    pub ai_api_connection_open: bool,
    pub join_newlines: bool,
    pub reflect_strings: bool,
    /// Lower an entirely uppercase Latin/Cyrillic OCR result to sentence case.
    pub fix_caps_lock: bool,
    pub copy_to_clipboard: bool,
    pub create_bubble: bool,
    pub replace_chars_enabled: bool,
    pub replace_chars_expanded: bool,
    pub char_replacements: Vec<CharReplacementRuleUi>,
}

/// The binding texts and held state of the canvas OCR selections the panel describes
/// (`crate::input::OCR_QUICK_RECT` / `OCR_ADVANCED_RECT` labels, their modes from the frame).
#[derive(Debug, Clone, Copy)]
pub struct OcrSelectionHints<'a> {
    pub quick_binding: &'a str,
    pub quick_active: bool,
    pub advanced_binding: &'a str,
    pub advanced_active: bool,
}

/// Editable form of one character-substitution rule shown in the OCR panel.
///
/// `targets_raw` holds the user-facing quoted, comma-separated list of strings
/// to replace (e.g. `'·', '…'`); it is parsed into concrete targets only when a
/// runtime request is built. `enabled` toggles this single rule independently of
/// the master "Заменять символы" checkbox.
#[derive(Debug, Clone)]
pub struct CharReplacementRuleUi {
    pub enabled: bool,
    pub targets_raw: String,
    pub replacement: String,
}

impl CharReplacementRuleUi {
    /// Builds a rule with the given raw target list and replacement, enabled.
    fn new(targets_raw: &str, replacement: &str) -> Self {
        Self {
            enabled: true,
            targets_raw: targets_raw.to_string(),
            replacement: replacement.to_string(),
        }
    }
}

/// Default character substitutions: middle dots (`·`, `・`) become a period and
/// the ellipsis character (`…`) becomes three periods.
fn default_char_replacements() -> Vec<CharReplacementRuleUi> {
    vec![
        CharReplacementRuleUi::new("'·', '・'", "."),
        CharReplacementRuleUi::new("'…'", "..."),
    ]
}

impl Default for OcrPanelOptions {
    fn default() -> Self {
        Self {
            engine: OcrEngine::MangaOcr,
            manga_model: "base_onnx".to_string(),
            paddle_lang: "korean_v5".to_string(),
            paddle_show_full_langs: false,
            paddle_detect_mask: false,
            paddle_vl_script: "auto".to_string(),
            paddle_vl_model: PaddleVlVariant::default(),
            easy_langs: "ko".to_string(),
            easy_lang_to_add: "ko".to_string(),
            easy_show_full_langs: false,
            surya_task_name: "ocr_without_boxes".to_string(),
            surya_recognize_math: false,
            surya_sort_lines: false,
            surya_drop_repeated_text: false,
            surya_max_sliding_window: 0,
            surya_max_tokens: 0,
            surya_detect_mask: false,
            // Language-less until the first draw syncs it to the OCR input language
            // (`sync_default_ai_api_instruction`); requests resolve it themselves.
            ai_api: AiApiConnectionState::new(default_ai_api_ocr_instruction("auto")),
            ai_api_connection_open: false,
            join_newlines: true,
            reflect_strings: false,
            fix_caps_lock: true,
            copy_to_clipboard: true,
            create_bubble: true,
            replace_chars_enabled: true,
            replace_chars_expanded: false,
            char_replacements: default_char_replacements(),
        }
    }
}

impl OcrPanelOptions {
    /// Re-words the AI API system instruction for the OCR input language `source_lang` when it
    /// is an untouched default (`ocr::is_default_ai_api_ocr_instruction`, the legacy Korean
    /// text included); a user-edited instruction is left as typed. Display only: requests
    /// resolve the same rule on their own (`OcrRuntimeOptions::ai_api_source_lang`), so a stale
    /// shown text never reaches a request.
    pub fn sync_default_ai_api_instruction(&mut self, source_lang: &str) {
        if is_default_ai_api_ocr_instruction(&self.ai_api.system_instruction) {
            self.ai_api.system_instruction = default_ai_api_ocr_instruction(source_lang);
        }
    }

    /// Builds the runtime substitution rules from the current panel state.
    ///
    /// Returns an empty vector when the master toggle is off. Each enabled UI
    /// rule with a non-empty parsed target list contributes one runtime rule.
    #[must_use]
    pub fn runtime_char_replacements(&self) -> Vec<CharReplacementRule> {
        if !self.replace_chars_enabled {
            return Vec::new();
        }
        self.char_replacements
            .iter()
            .filter(|rule| rule.enabled)
            .filter_map(|rule| {
                let targets = parse_replacement_targets(&rule.targets_raw);
                if targets.is_empty() {
                    return None;
                }
                Some(CharReplacementRule {
                    targets,
                    replacement: rule.replacement.clone(),
                })
            })
            .collect()
    }
}

/// Parses a quoted, comma-separated target list into concrete substrings.
///
/// Each comma-separated item may be wrapped in matching single or double quotes
/// (`'·'` / `"·"`); the quotes are stripped. Unquoted items are taken verbatim
/// after trimming. Empty items are skipped, so an empty or quotes-only entry
/// yields no target.
fn parse_replacement_targets(raw: &str) -> Vec<String> {
    raw.split(',')
        .filter_map(|item| {
            let trimmed = item.trim();
            let unquoted = strip_matching_quotes(trimmed);
            if unquoted.is_empty() {
                None
            } else {
                Some(unquoted.to_string())
            }
        })
        .collect()
}

/// Strips a single pair of matching surrounding quotes (`'` or `"`) if present.
fn strip_matching_quotes(text: &str) -> &str {
    let bytes = text.as_bytes();
    if bytes.len() >= 2
        && (bytes[0] == b'\'' || bytes[0] == b'"')
        && bytes[bytes.len() - 1] == bytes[0]
    {
        &text[1..text.len() - 1]
    } else {
        text
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct OcrPanelActions {
    pub request_load: bool,
    pub options_changed: bool,
    /// Key save / delete / metadata refresh requested in the AI API connection widget (its
    /// `options_changed` is also folded into `options_changed` above).
    pub ai_api: AiApiConnectionActions,
    /// "Stop" was clicked in the generation status widget, on this snapshot (its `run_id` and
    /// `request_tag` = OCR request id say which generation to stop).
    pub stop_generation: Option<GenerationSnapshot>,
    /// Download / cancel requested in the external-model download block.
    pub model_download: ModelDownloadAction,
    /// Cancel of the app-managed model download the engine's load / recognize runs (drawn
    /// under the status line while the state is `DownloadingModel`).
    pub cancel_model_download: bool,
    /// The NeuroLate key panel's buttons (for `NeurolateKeyPanel::pump`); empty unless
    /// NeuroLate is selected.
    pub neurolate_key: NeurolateKeyActions,
}

/// Per-frame read-only status the OCR panel shows: the shown engine's load state, the OCR
/// controller's last error and last result (the preview), and its live AI API request state.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OcrPanelStatus<'a> {
    pub(crate) state: OcrLoadState,
    pub(crate) last_error: Option<&'a str>,
    pub(crate) last_result: Option<&'a OcrRecognizeResult>,
    pub(crate) generation: &'a GenerationSnapshot,
}

/// What the panel lends to its NeuroLate section: the tab's ONE NeuroLate settings store and
/// key panel (shared with the detector panel), and the project type "Auto" resolves with (the
/// MT source language comes from `OcrPanelModelView::source_lang`).
pub(crate) struct OcrPanelNeurolate<'a> {
    pub(crate) settings: &'a mut NeurolateSettings,
    pub(crate) key: &'a mut NeurolateKeyPanel,
    pub(crate) project_type: Option<ComicType>,
}

/// Per-frame inputs of the OCR panel's external-model parts, lent by the tab.
#[derive(Debug, Clone, Copy)]
pub struct OcrPanelModelView<'a> {
    /// The MT panel's source language is Korean: Baberu OCR cannot read it.
    pub korean_source: bool,
    /// The MT panel's source-language code (the OCR input language): an untouched AI API
    /// default instruction is shown for it (`OcrPanelOptions::sync_default_ai_api_instruction`).
    pub source_lang: &'a str,
    /// Download snapshot of the external model bundle of the engine selected at the START of
    /// the frame (`ocr::external_model_specs`); `None` for engines without one. It is drawn
    /// only while it still matches the selection after this frame's widgets (`bundle_key`).
    pub download: Option<&'a OcrModelPanelSnapshot>,
    /// Latest event of the app-managed model download the shown engine's load / recognize
    /// runs (`model_download_status::ModelDownloadStatus`); `None` before the first one.
    pub engine_download: Option<&'a ModelDownloadEvent>,
}

/// AiRequirement gating the engine-SELECTION button (permissive: MangaOCR is
/// usable if EITHER torch or onnx is available, so the user can then pick a
/// runnable model). `None` for AiApi (network-only, no local runtime).
fn engine_button_requirement(engine: OcrEngine) -> Option<AiRequirement> {
    match engine {
        OcrEngine::MangaOcr => Some(AiRequirement::TorchOrOnnx),
        OcrEngine::EasyOcr => Some(AiRequirement::Torch),
        OcrEngine::PaddleOcr => Some(AiRequirement::Onnx),
        OcrEngine::PaddleVl => Some(AiRequirement::Torch),
        OcrEngine::Surya => Some(AiRequirement::Torch),
        // Native ONNX Runtime or the backend's onnxruntime: no PyTorch involved.
        OcrEngine::Baberu => Some(AiRequirement::Onnx),
        OcrEngine::AiApi | OcrEngine::NeuroLate => None,
    }
}

/// AiRequirement of the currently-selected engine+model combo (model-aware),
/// used to gate the engine's options interface and the load button. `None` for
/// AiApi (network-only).
///
/// Single owner of "which runtime does the selected OCR mode need": the
/// Translation tab's Torch-unavailable status (`selected_ocr_mode_requires_torch`)
/// is `Some(AiRequirement::Torch)` of this function, never a parallel match.
pub(crate) fn selected_mode_requirement(options: &OcrPanelOptions) -> Option<AiRequirement> {
    match options.engine {
        // MangaOCR runs on the runtime of its selected model: the `base_torch`
        // export needs PyTorch, the ONNX exports need onnxruntime.
        OcrEngine::MangaOcr => {
            if manga_model_is_torch(&options.manga_model) {
                Some(AiRequirement::Torch)
            } else {
                Some(AiRequirement::Onnx)
            }
        }
        OcrEngine::EasyOcr => Some(AiRequirement::Torch),
        OcrEngine::PaddleOcr => Some(AiRequirement::Onnx),
        OcrEngine::PaddleVl => Some(AiRequirement::Torch),
        OcrEngine::Surya => Some(AiRequirement::Torch),
        OcrEngine::Baberu => Some(AiRequirement::Onnx),
        OcrEngine::AiApi | OcrEngine::NeuroLate => None,
    }
}

/// Short runtime marker badge for an engine ("Torch"/"ONNX"/"Torch/ONNX"), or
/// `None` when the engine has no local-runtime dependency (AiApi).
fn engine_marker(engine: OcrEngine) -> Option<&'static str> {
    match engine {
        OcrEngine::MangaOcr => Some("Torch/ONNX"),
        OcrEngine::EasyOcr => Some("Torch"),
        OcrEngine::PaddleOcr => Some("ONNX"),
        OcrEngine::PaddleVl => Some("Torch"),
        OcrEngine::Surya => Some("Torch"),
        OcrEngine::Baberu => Some("ONNX"),
        OcrEngine::AiApi | OcrEngine::NeuroLate => None,
    }
}

/// Renders one runtime-OCR engine selection button via [`AiButton`], strictly gated
/// on the engine's `requirement` (a known-unavailable OR not-yet-known capability
/// disables it). Native ORT reports as "armed" before its first load, so strict
/// gating does not lock native engines out. Applies the engine's runtime marker
/// badge and its descriptive `hover`. Returns `true` when the click selected this
/// engine.
fn engine_select_button(
    ui: &mut egui::Ui,
    selected: &mut OcrEngine,
    engine: OcrEngine,
    requirement: AiRequirement,
    label: &str,
    hover: &str,
) -> bool {
    let is_selected = *selected == engine;
    // Frameless (like `selectable_value`): transparent at rest, highlighted only on
    // hover/selection — no resting background box, matching the AI API entry.
    let mut btn = AiButton::new(label, requirement)
        .selected(is_selected)
        .frame(false);
    if let Some(marker) = engine_marker(engine) {
        btn = btn.marker(marker);
    }
    let response = btn.draw(ui).response.on_hover_text(hover);
    if response.clicked() {
        *selected = engine;
        return true;
    }
    false
}

/// Renders the OCR settings panel and returns the emitted [`OcrPanelActions`].
///
/// Runtime AI capabilities (backend/torch/onnx) are read from the process-global
/// snapshot via [`AiCaps::current`], so no backend/torch state is passed in. Engine
/// selection buttons gate on a per-engine [`AiRequirement`] (optimistic while the
/// capability is unknown); the selected engine's options interface and the load
/// button are disabled together when the selected engine+model requirement is
/// known-unavailable. AiApi stays ungated (network-only). `status` is the shown engine's
/// load state, the controller's last error / result and its live AI API request state; while
/// that request is active the generation status widget is drawn and its "Stop" sets
/// `OcrPanelActions::stop_generation`. `model` lends
/// the external-model state of the selected engine (download block, load gating) and
/// whether the MT source language is Korean (Baberu warning). `selection` names the bindings of
/// the canvas OCR selections and whether their modes are held. `neurolate` lends the NeuroLate
/// section (drawn only with NeuroLate selected; its settings edits set `options_changed`).
pub(crate) fn draw_ocr_panel(
    ui: &mut egui::Ui,
    options: &mut OcrPanelOptions,
    status: OcrPanelStatus<'_>,
    selection: OcrSelectionHints<'_>,
    model: OcrPanelModelView<'_>,
    neurolate: OcrPanelNeurolate<'_>,
) -> OcrPanelActions {
    let OcrPanelStatus { state, last_error, last_result, generation } = status;
    let mut actions = OcrPanelActions::default();
    let caps = AiCaps::current();
    // Strict gating: the selected engine's interface and load button are enabled
    // only when its runtime requirement is satisfied. Native ORT reports as "armed"
    // before its first load, so native engines are not locked out; a backend-routed
    // engine with the backend down (or torch unavailable) correctly disables.
    let selected_engine_enabled =
        selected_mode_requirement(options).is_none_or(|req| req.satisfied(&caps));
    ui.heading(t!("translation.ocr_panel.settings_heading"));
    ui.label(t!("translation.ocr_panel.engine_label"));
    // Runtime engines gate their selection button on a per-engine AiRequirement
    // (optimistic while unknown); AiApi is network-only and stays a plain
    // selectable_value so it works with every local AI runtime off (backend offline,
    // `--no-ai`, a platform without the backend or native ONNX).
    ui.horizontal_wrapped(|ui| {
        if let Some(req) = engine_button_requirement(OcrEngine::MangaOcr) {
            actions.options_changed |= engine_select_button(
                ui,
                &mut options.engine,
                OcrEngine::MangaOcr,
                req,
                "MangaOCR",
                t!("translation.ocr_panel.mangaocr_hint"),
            );
        }
        if let Some(req) = engine_button_requirement(OcrEngine::EasyOcr) {
            actions.options_changed |= engine_select_button(
                ui,
                &mut options.engine,
                OcrEngine::EasyOcr,
                req,
                "EasyOCR",
                t!("translation.ocr_panel.easyocr_hint"),
            );
        }
        if let Some(req) = engine_button_requirement(OcrEngine::PaddleOcr) {
            actions.options_changed |= engine_select_button(
                ui,
                &mut options.engine,
                OcrEngine::PaddleOcr,
                req,
                "PaddleOCR",
                t!("translation.ocr_panel.paddleocr_hint"),
            );
        }
        if let Some(req) = engine_button_requirement(OcrEngine::Surya) {
            actions.options_changed |= engine_select_button(
                ui,
                &mut options.engine,
                OcrEngine::Surya,
                req,
                "Surya",
                t!("translation.ocr_panel.paddleocr_full_hint"),
            );
        }
        actions.options_changed |= ui
            .selectable_value(&mut options.engine, OcrEngine::AiApi, "AI API")
            .on_hover_text(t!("translation.ocr_panel.ai_api_hint"))
            .changed();
    });
    // Second engine row keeps wider engines off the first line so the side panel
    // does not grow horizontally when a new engine is added.
    ui.horizontal_wrapped(|ui| {
        if let Some(req) = engine_button_requirement(OcrEngine::PaddleVl) {
            actions.options_changed |= engine_select_button(
                ui,
                &mut options.engine,
                OcrEngine::PaddleVl,
                req,
                "PaddleOCR-VL",
                t!("translation.ocr_panel.vision_language_hint"),
            );
        }
        if let Some(req) = engine_button_requirement(OcrEngine::Baberu) {
            actions.options_changed |= engine_select_button(
                ui,
                &mut options.engine,
                OcrEngine::Baberu,
                req,
                "Baberu OCR",
                t!("translation.ocr_panel.baberu_hint"),
            );
        }
        // Cloud like AI API: ungated, it runs with every local AI runtime off.
        actions.options_changed |= ui
            .selectable_value(&mut options.engine, OcrEngine::NeuroLate, ms_ai_api::neurolate::LABEL)
            .on_hover_text(t!("translation.ocr_panel.neurolate_engine_hint"))
            .changed();
    });
    ui.add_enabled_ui(selected_engine_enabled, |ui| {
        match options.engine {
            OcrEngine::MangaOcr => {
                normalize_selected_manga_model(options);
                ui.label(t!("translation.ocr_panel.mangaocr_model_label"));
                WheelComboBox::from_id_salt("translation_ocr_manga_model")
                    .selected_text(selected_manga_model_label(options))
                    .show_ui(ui, |ui| {
                        actions.options_changed |= ui
                            .selectable_value(
                                &mut options.manga_model,
                                "base_onnx".to_string(),
                                t!("translation.ocr_panel.model_base_onnx"),
                            )
                            .changed();
                        actions.options_changed |= ui
                            .selectable_value(
                                &mut options.manga_model,
                                "2025_onnx".to_string(),
                                "2025 (onnx)",
                            )
                            .changed();
                        actions.options_changed |= disabled_manga_model_choice(
                            ui,
                            &mut options.manga_model,
                            "base_torch",
                            t!("translation.ocr_panel.model_base_pytorch"),
                            // Strict: the torch model is usable only when PyTorch is
                            // known-available (torch runs solely on the backend).
                            AiRequirement::Torch.satisfied(&caps),
                        );
                    });
            }
            OcrEngine::PaddleOcr => {
                let show_all_changed = ui
                    .checkbox(&mut options.paddle_show_full_langs, t!("translation.ocr_panel.show_all_models_label"))
                    .changed();
                actions.options_changed |= show_all_changed;
                normalize_selected_paddle_lang(options);
                let available_langs = sorted_language_options(paddle_language_options(
                    options.paddle_show_full_langs,
                ));
                let selected_lang = selected_paddle_language_label(options);
                WheelComboBox::from_label(t!("translation.ocr_panel.paddleocr_model_label")).id_salt("translation.ocr_panel.paddleocr_model_label")
                    .selected_text(selected_lang)
                    .show_ui(ui, |ui| {
                        for (code, title) in &available_langs {
                            actions.options_changed |= ui
                                .selectable_value(
                                    &mut options.paddle_lang,
                                    (*code).to_string(),
                                    format!("{} ({code})", lang_label(title)),
                                )
                                .changed();
                        }
                    });
                // A key no build ever offered is kept as it is and named here; the run refuses
                // it with the same text (`ensure_paddle_ocr_full`).
                if ms_sysprobe::ai_models::canonical_paddle_language_key(&options.paddle_lang).is_none() {
                    ui.colored_label(ms_theme::status::ERROR, tf!("ai_models.unknown_paddle_language_error", key = options.paddle_lang));
                }
                actions.options_changed |= draw_detect_mask_checkbox(ui, &mut options.paddle_detect_mask);
            }
            OcrEngine::EasyOcr => {
                let show_all_changed = ui
                    .checkbox(&mut options.easy_show_full_langs, t!("translation.ocr_panel.show_all_langs_label"))
                    .changed();
                actions.options_changed |= show_all_changed;
                if show_all_changed {
                    normalize_easy_lang_to_add(options);
                }
                normalize_easy_lang_to_add(options);
                let available_langs =
                    sorted_language_options(easy_language_options(options.easy_show_full_langs));
                let selected_lang = selected_easy_language_label(options, &available_langs);
                ui.horizontal_wrapped(|ui| {
                    ui.label(t!("translation.ocr_panel.language_label"));
                    WheelComboBox::from_id_salt("translation_ocr_easy_lang_to_add")
                        .selected_text(selected_lang)
                        .show_ui(ui, |ui| {
                            for (code, title) in &available_langs {
                                actions.options_changed |= ui
                                    .selectable_value(
                                        &mut options.easy_lang_to_add,
                                        (*code).to_string(),
                                        format!("{} ({code})", lang_label(title)),
                                    )
                                    .changed();
                            }
                        });
                    if ui.button(t!("translation.common.add_button")).clicked() {
                        actions.options_changed |= append_selected_easy_lang(options);
                    }
                });
                actions.options_changed |= draw_easy_selected_langs(ui, options);
            }
            OcrEngine::PaddleVl => {
                actions.options_changed |= draw_paddle_vl_variant_combo(ui, &mut options.paddle_vl_model);
                // PaddleOCR-VL auto-detects script; an optional hard-restriction mode
                // constrains decoding to one writing system to curb hallucination on
                // messy/handwritten text (no separate language model is selected).
                normalize_paddle_vl_script(options);
                WheelComboBox::from_label(t!("translation.ocr_panel.script_restriction_label")).id_salt("translation.ocr_panel.script_restriction_label")
                    .selected_text(paddle_vl_script_label(&options.paddle_vl_script))
                    .show_ui(ui, |ui| {
                        for (key, label) in PADDLE_VL_SCRIPTS {
                            actions.options_changed |= ui
                                .selectable_value(
                                    &mut options.paddle_vl_script,
                                    (*key).to_string(),
                                    lang_label(label),
                                )
                                .changed();
                        }
                    });
                if options.paddle_vl_script != "auto" {
                    ui.small(
                    t!("translation.ocr_panel.script_restriction_hint"),
                );
                }
            }
            // Surya auto-detects language and needs no selection UI here.
            OcrEngine::Surya => {
                actions.options_changed |= draw_detect_mask_checkbox(ui, &mut options.surya_detect_mask);
            }
            OcrEngine::Baberu => {
                ui.small(t!("translation.ocr_panel.baberu_languages_hint"));
                if model.korean_source {
                    ui.colored_label(ms_theme::status::WARNING, t!("translation.ocr_panel.baberu_korean_warning"));
                }
            }
            OcrEngine::AiApi => {
                draw_ai_api_options(ui, options, model.source_lang, &mut actions);
            }
            OcrEngine::NeuroLate => {
                let view = NeurolateSettingsView { mt_source_lang: model.source_lang, project_type: neurolate.project_type, show_detect_mask: true, show_detect_with_text: false };
                actions.options_changed |= draw_neurolate_settings(ui, NEUROLATE_ID_SALT, neurolate.settings, view);
                actions.neurolate_key = draw_neurolate_key_panel(ui, NEUROLATE_ID_SALT, ui.available_width(), neurolate.key);
            }
        }
    });
    // Outside the engine-options gate: downloading needs only the network, so a model can
    // be fetched even while its runtime requirement is not (yet) met.
    // The snapshot was taken before this frame's engine / variant widgets: right after a
    // switch it describes the previous model, so it is drawn only for the spec it belongs
    // to (the next frame brings the new spec's snapshot).
    let selected_specs = external_model_specs(options.engine, &options.manga_model, options.paddle_vl_model, &options.easy_langs);
    let selected_key = bundle_key(&selected_specs);
    if !selected_specs.is_empty()
        && let Some(snapshot) = model.download
        && snapshot.bundle_key == selected_key
    {
        actions.model_download = draw_ocr_model_download(ui, snapshot);
    }
    // An EasyOCR language list easyocr refuses selects no model: say why, and block loading.
    let easy_lang_error = (options.engine == OcrEngine::EasyOcr)
        .then(|| easyocr_selection(&options.easy_langs).err())
        .flatten()
        .map(|err| easyocr_lang_error_message(&err));
    if let Some(error) = &easy_lang_error {
        ui.colored_label(ms_theme::status::ERROR, error);
    }
    let model_blocked_reason = easy_lang_error
        .or_else(|| (!selected_specs.is_empty()).then(|| load_blocked_reason(&selected_key, model.download)).flatten());
    // Outside the engine options (and their collapsible section), so an AI API request in
    // flight stays visible and stoppable whatever is selected or collapsed.
    if generation.active {
        ui.separator();
        // NeuroLate streams nothing: a plain wait with its own Stop instead of the counters.
        let stop_clicked = if options.engine == OcrEngine::NeuroLate { draw_neurolate_wait(ui) } else { draw_generation_status(ui, generation) };
        if stop_clicked {
            actions.stop_generation = Some(*generation);
        }
    }
    ui.separator();

    let (status_color, status_text) = match state {
        OcrLoadState::NotLoaded => (ui.visuals().weak_text_color(), t!("translation.ocr_panel.status_not_loaded")),
        OcrLoadState::DownloadingModel => (
            ms_theme::status::INFO,
            t!("translation.common.downloading_model_status"),
        ),
        OcrLoadState::Loading => (ms_theme::status::INFO, t!("translation.ocr_panel.status_loading")),
        OcrLoadState::Ready => (ms_theme::status::SUCCESS, t!("translation.ocr_panel.status_ready")),
        OcrLoadState::Error => (ms_theme::status::ERROR, t!("translation.ocr_panel.status_error")),
    };
    ui.horizontal(|ui| {
        ui.label(t!("translation.ocr_panel.status_label"));
        ui.colored_label(status_color, status_text);
    });
    // The engine's own model download (not the external-model block above): which file, the
    // bar or the retry wait, and a Cancel that ends the command neutrally.
    if state == OcrLoadState::DownloadingModel {
        if let Some(event) = model.engine_download {
            draw_model_download_status(ui, event);
        }
        if ui.button(t!("translation.common.cancel_button")).clicked() {
            actions.cancel_model_download = true;
        }
    }

    if let Some(err) = last_error
        && !err.is_empty()
    {
        ui.label(tf!("translation.ocr_panel.error_detail", err = err));
    }

    ui.separator();
    actions.options_changed |= ui
        .checkbox(&mut options.join_newlines, t!("translation.ocr_panel.keep_line_breaks_label"))
        .changed();
    actions.options_changed |= ui
        .checkbox(
            &mut options.reflect_strings,
            t!("translation.ocr_panel.rtl_columns_label"),
        )
        .changed();
    actions.options_changed |= ui
        .checkbox(
            &mut options.fix_caps_lock,
            t!("translation.ocr_panel.fix_caps_lock_label"),
        )
        .on_hover_text(t!("translation.ocr_panel.fix_caps_lock_hint"))
        .changed();
    actions.options_changed |= ui
        .checkbox(
            &mut options.copy_to_clipboard,
            t!("translation.ocr_panel.copy_text_label"),
        )
        .changed();
    actions.options_changed |= ui
        .checkbox(&mut options.create_bubble, t!("translation.ocr_panel.create_bubble_label"))
        .changed();
    draw_char_replacements(ui, options, &mut actions);
    let quick_label = tf!("translation.ocr_panel.quick_recognition_binding_hint", binding = selection.quick_binding);
    let advanced_label = tf!("translation.ocr_panel.advanced_recognition_binding_hint", binding = selection.advanced_binding);
    if selection.quick_active {
        ui.small(tf!("translation.ocr_panel.quick_active_hint", quick_label = quick_label));
    } else {
        ui.small(tf!("translation.ocr_panel.quick_inactive_hint", quick_label = quick_label));
    }
    if selection.advanced_active {
        ui.small(tf!("translation.ocr_panel.advanced_active_hint", advanced_label = advanced_label));
    } else {
        ui.small(tf!("translation.ocr_panel.advanced_inactive_hint", advanced_label = advanced_label));
    }

    let button_label = if state == OcrLoadState::Ready {
        t!("translation.ocr_panel.reload_engine_button")
    } else {
        t!("translation.ocr_panel.load_engine_button")
    };
    ui.horizontal_wrapped(|ui| {
        let button = ui.add_enabled(
            !state.is_busy() && selected_engine_enabled && model_blocked_reason.is_none(),
            egui::Button::new(button_label),
        );
        // Surface the requirement's disabled reason on hover and as a colored hint,
        // both derived from the same `selected_mode_requirement` used to gate it. A model
        // that is not installed yet (missing, checking, downloading) is explained by the
        // download block above, so the button only repeats it on hover.
        let disabled_reason = if selected_engine_enabled {
            None
        } else {
            selected_mode_requirement(options).map(|req| req.disabled_reason(&caps))
        };
        let button = match model_blocked_reason.filter(|_| selected_engine_enabled) {
            Some(reason) => button.on_disabled_hover_text(reason),
            None => button,
        };
        let button = match disabled_reason {
            Some(reason) => button.on_disabled_hover_text(reason),
            None => button,
        };
        if button.clicked() {
            actions.request_load = true;
        }
        if let Some(reason) = disabled_reason {
            ui.colored_label(ms_theme::status::ERROR, reason);
        }
    });

    if let Some(result) = last_result
        && !result.text.trim().is_empty()
    {
        ui.separator();
        ui.label(tf!("translation.ocr_panel.last_ocr_lines_status", lines = result.lines.len()));
        let mut preview = result.text.clone();
        ui.add(
            egui::TextEdit::multiline(&mut preview)
                .desired_rows(8)
                .interactive(false),
        );
    }

    actions
}

/// The wait of a NeuroLate request in flight: a spinner (which also keeps frames coming), the
/// waiting text and a Stop whose tooltip says the result is dropped while the request may still
/// be charged. Returns whether Stop was clicked.
fn draw_neurolate_wait(ui: &mut egui::Ui) -> bool {
    ui.horizontal_wrapped(|ui| {
        ui.spinner();
        ui.colored_label(ms_theme::status::INFO, t!("translation.ocr_panel.neurolate_waiting_status"));
        ui.button(t!("translation.ocr_panel.neurolate_stop_button")).on_hover_text(t!("translation.ocr_panel.neurolate_stop_tooltip")).clicked()
    })
    .inner
}

/// The "also create the detector mask and text blocks" parameter of an engine that is also a
/// text detector (PaddleOCR, Surya); each engine passes its own flag. Returns whether it changed.
fn draw_detect_mask_checkbox(ui: &mut egui::Ui, enabled: &mut bool) -> bool {
    ui.checkbox(enabled, t!("translation.ocr_panel.detect_mask_label"))
        .on_hover_text(t!("translation.ocr_panel.detect_mask_tooltip"))
        .changed()
}

/// Renders the "Заменять символы" toggle plus its expandable rule editor.
///
/// The master checkbox enables substitution; clicking the label expands an
/// indented list where each row edits one rule (per-row enable, quoted target
/// list, replacement text, delete) and a button appends a new empty rule.
fn draw_char_replacements(
    ui: &mut egui::Ui,
    options: &mut OcrPanelOptions,
    actions: &mut OcrPanelActions,
) {
    ui.horizontal(|ui| {
        actions.options_changed |= ui
            .checkbox(&mut options.replace_chars_enabled, "")
            .on_hover_text(t!("translation.ocr_panel.char_replace_hint"))
            .changed();
        let arrow = if options.replace_chars_expanded {
            "⏷"
        } else {
            "⏵"
        };
        let header = ui
            .add(egui::Label::new(tf!("translation.ocr_panel.char_replace_header", arrow = arrow)).sense(egui::Sense::click()));
        if header.clicked() {
            options.replace_chars_expanded = !options.replace_chars_expanded;
        }
    });

    if !options.replace_chars_expanded {
        return;
    }

    ui.indent("ocr_char_replacements", |ui| {
        let mut to_remove: Option<usize> = None;
        for (idx, rule) in options.char_replacements.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                actions.options_changed |= ui
                    .checkbox(&mut rule.enabled, "")
                    .on_hover_text(t!("translation.ocr_panel.enable_replace_row_label"))
                    .changed();
                actions.options_changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut rule.targets_raw)
                            .desired_width(96.0)
                            .hint_text("'·', '…'"),
                    )
                    .on_hover_text(t!("translation.ocr_panel.replace_from_hint"))
                    .changed();
                ui.label("→");
                actions.options_changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut rule.replacement)
                            .desired_width(64.0)
                            .hint_text("."),
                    )
                    .on_hover_text(t!("translation.ocr_panel.replace_to_hint"))
                    .changed();
                if ui
                    .small_button("🗑")
                    .on_hover_text(t!("translation.ocr_panel.delete_row_button"))
                    .clicked()
                {
                    to_remove = Some(idx);
                }
            });
        }
        if let Some(idx) = to_remove {
            options.char_replacements.remove(idx);
            actions.options_changed = true;
        }
        if ui.button(t!("translation.ocr_panel.add_replace_button")).clicked() {
            options.char_replacements.push(CharReplacementRuleUi {
                enabled: true,
                targets_raw: String::new(),
                replacement: String::new(),
            });
            actions.options_changed = true;
        }
    });
}

/// The AI API engine options: a collapsible "service, key and instruction" section holding the
/// shared connection widget inside the OCR panel's own height-capped scroll area, at most 300 px
/// wide. While collapsed the widget is not drawn (its first-draw metadata refresh waits for the
/// first expand, as in the MT panel). An untouched default instruction is re-worded for
/// `source_lang` before it is shown.
fn draw_ai_api_options(
    ui: &mut egui::Ui,
    options: &mut OcrPanelOptions,
    source_lang: &str,
    actions: &mut OcrPanelActions,
) {
    if section_header_button(ui, options.ai_api_connection_open, t!("translation.ocr_panel.service_key_instruction_heading")) {
        options.ai_api_connection_open = !options.ai_api_connection_open;
    }
    if !options.ai_api_connection_open {
        return;
    }
    options.sync_default_ai_api_instruction(source_lang);
    let max_width = ui.available_width().min(300.0);
    let max_height = ai_api_options_max_height(ui);
    egui::ScrollArea::vertical()
        .max_height(max_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_max_width(max_width);
                let connection = draw_connection(ui, "translation_ocr_ai_api", max_width, &mut options.ai_api);
                actions.options_changed |= connection.options_changed;
                actions.ai_api = connection;
            });
        });
}

fn ai_api_options_max_height(ui: &egui::Ui) -> f32 {
    (ui.ctx().content_rect().height() * 0.7 - OCR_AI_API_PANEL_OUTSIDE_HEIGHT_RESERVE).max(140.0)
}

/// Renders the `base_torch` MangaOCR model button, disabled when PyTorch is not
/// usable. `torch_usable` should be permissive on an unknown torch capability so
/// the button disables only when PyTorch is known-unavailable.
fn disabled_manga_model_choice(
    ui: &mut egui::Ui,
    selected_model: &mut String,
    model_key: &str,
    label: &str,
    torch_usable: bool,
) -> bool {
    let selected = selected_model == model_key;
    let response = ui.add_enabled(torch_usable, egui::Button::new(label).selected(selected));
    let response = if torch_usable {
        response
    } else {
        response.on_disabled_hover_text(
            egui::RichText::new(pytorch_unavailable_hint())
                .color(ms_theme::status::ERROR),
        )
    };
    if response.clicked() {
        *selected_model = model_key.to_string();
        return true;
    }
    false
}

/// The PaddleOCR-VL weight-variant dropdown (modeled on the MangaOCR model dropdown) plus
/// the manga_ja hint. Returns `true` when the selection changed.
fn draw_paddle_vl_variant_combo(ui: &mut egui::Ui, selected: &mut PaddleVlVariant) -> bool {
    let mut changed = false;
    WheelComboBox::from_label(t!("translation.ocr_panel.paddle_vl_model_label"))
        .id_salt("translation.ocr_panel.paddle_vl_model_label")
        .selected_text(paddle_vl_variant_label(*selected))
        .show_ui(ui, |ui| {
            for variant in PaddleVlVariant::ALL {
                changed |= ui.selectable_value(selected, variant, paddle_vl_variant_label(variant)).changed();
            }
        });
    if *selected == PaddleVlVariant::MangaJa {
        ui.small(t!("translation.ocr_panel.paddle_vl_model_manga_ja_hint"));
    }
    changed
}

// PaddleOCR-VL writing-system restriction modes: `(wire key, display i18n key)`.
// `auto` keeps the model's native multilingual detection; the others
// hard-restrict decoding to that script. The wire key is the persisted identity
// (must match `script_constraint.normalize_script`); the display key resolves to
// a localized label via `lang_label`.
const PADDLE_VL_SCRIPTS: &[(&str, &str)] = &[
    ("auto", "translation.ocr_panel.script_auto"),
    ("korean", "translation.ocr_panel.script_korean_only"),
    ("chinese", "translation.ocr_panel.script_chinese_only"),
    ("japanese", "translation.ocr_panel.script_japanese_only"),
];

fn normalize_paddle_vl_script(options: &mut OcrPanelOptions) {
    let normalized = options.paddle_vl_script.trim().to_ascii_lowercase();
    if !PADDLE_VL_SCRIPTS.iter().any(|(key, _)| *key == normalized) {
        options.paddle_vl_script = "auto".to_string();
    } else {
        options.paddle_vl_script = normalized;
    }
}

fn paddle_vl_script_label(script: &str) -> &'static str {
    PADDLE_VL_SCRIPTS
        .iter()
        .find(|(key, _)| *key == script)
        .map(|(_, label)| lang_label(label))
        .unwrap_or_else(|| lang_label("translation.ocr_panel.script_auto"))
}

fn paddle_language_options(show_full: bool) -> &'static [(&'static str, &'static str)] {
    if show_full {
        PADDLEOCR_FULL_LANGUAGES
    } else {
        PADDLEOCR_MAIN_LANGUAGES
    }
}

fn normalize_selected_manga_model(options: &mut OcrPanelOptions) {
    let normalized = options.manga_model.trim().to_ascii_lowercase();
    options.manga_model = match normalized.as_str() {
        "2025" | "2025_onnx" | "mangaocr_2025" | "manga_ocr_2025" => "2025_onnx".to_string(),
        "base_torch" | "torch" | "pytorch" | "base_pytorch" => "base_torch".to_string(),
        "base" | "base_onnx" | "basic" | "default" | "mangaocr_base" | "manga_ocr_base" => {
            "base_onnx".to_string()
        }
        _ => "base_onnx".to_string(),
    };
}

fn selected_manga_model_label(options: &OcrPanelOptions) -> String {
    match options.manga_model.as_str() {
        "2025_onnx" => "2025 (onnx)".to_string(),
        "base_torch" => t!("translation.ocr_panel.model_base_pytorch").to_string(),
        _ => t!("translation.ocr_panel.model_base_onnx").to_string(),
    }
}

/// Spells the selected PaddleOCR language the canonical way when it is a known key or a legacy
/// alias (the one alias table, `ms_sysprobe::ai_models::canonical_paddle_language_key`). Any
/// other value is KEPT unchanged: it is shown as unknown and the run refuses it, it never turns
/// into another model. A known key outside the shown short list stays selected as well.
fn normalize_selected_paddle_lang(options: &mut OcrPanelOptions) {
    if let Some(canonical) = ms_sysprobe::ai_models::canonical_paddle_language_key(&options.paddle_lang)
        && options.paddle_lang != canonical
    {
        options.paddle_lang = canonical.to_string();
    }
}

/// Caption of the PaddleOCR picker: the selected language's title from the FULL list (the
/// selection may lie outside the shown short list), or the raw value when it is unknown.
fn selected_paddle_language_label(options: &OcrPanelOptions) -> String {
    PADDLEOCR_FULL_LANGUAGES
        .iter()
        .find(|(code, _)| *code == options.paddle_lang.as_str())
        .map(|(code, title)| format!("{} ({code})", lang_label(title)))
        .unwrap_or_else(|| options.paddle_lang.clone())
}

fn easy_language_options(show_full: bool) -> &'static [(&'static str, &'static str)] {
    if show_full {
        EASYOCR_FULL_LANGUAGES
    } else {
        EASYOCR_MAIN_LANGUAGES
    }
}

fn normalize_easy_lang_to_add(options: &mut OcrPanelOptions) {
    let langs = easy_language_options(options.easy_show_full_langs);
    if langs.is_empty() {
        return;
    }
    if langs
        .iter()
        .any(|(code, _)| *code == options.easy_lang_to_add.as_str())
    {
        return;
    }
    if langs.iter().any(|(code, _)| *code == "ko") {
        options.easy_lang_to_add = "ko".to_string();
        return;
    }
    options.easy_lang_to_add = langs[0].0.to_string();
}

fn selected_easy_language_label(
    options: &OcrPanelOptions,
    langs: &[(&'static str, &'static str)],
) -> String {
    langs
        .iter()
        .find(|(code, _)| *code == options.easy_lang_to_add.as_str())
        .map(|(code, title)| format!("{} ({code})", lang_label(title)))
        .unwrap_or_else(|| options.easy_lang_to_add.clone())
}

fn append_selected_easy_lang(options: &mut OcrPanelOptions) -> bool {
    let code = options.easy_lang_to_add.trim();
    if code.is_empty() {
        return false;
    }
    let normalized_code = code.to_ascii_lowercase();
    let mut langs = parse_lang_codes(&options.easy_langs);
    if langs.iter().any(|item| item == &normalized_code) {
        return false;
    }
    langs.push(normalized_code);
    options.easy_langs = langs.join(", ");
    true
}

fn draw_easy_selected_langs(ui: &mut egui::Ui, options: &mut OcrPanelOptions) -> bool {
    let langs = parse_lang_codes(&options.easy_langs);
    ui.label(t!("translation.ocr_panel.easyocr_active_langs_label"));
    if langs.is_empty() {
        ui.small(t!("translation.ocr_panel.no_langs_selected"));
        return false;
    }

    let mut to_remove: Option<String> = None;
    for code in &langs {
        let label = easy_lang_chip_label(code);
        ui.horizontal(|ui| {
            ui.label(label);
            if ui.small_button("x").on_hover_text(t!("translation.ocr_panel.remove_lang_button")).clicked() {
                to_remove = Some(code.clone());
            }
        });
    }

    match to_remove {
        Some(code) => remove_easy_lang(options, &code),
        None => false,
    }
}

fn easy_lang_chip_label(code: &str) -> String {
    match easy_lang_title_by_code(code) {
        Some(title) => format!("{} ({code})", lang_label(title)),
        None => code.to_string(),
    }
}

fn easy_lang_title_by_code(code: &str) -> Option<&'static str> {
    EASYOCR_FULL_LANGUAGES
        .iter()
        .find(|(lang_code, _)| lang_code.eq_ignore_ascii_case(code))
        .map(|(_, title)| *title)
}

fn remove_easy_lang(options: &mut OcrPanelOptions, code_to_remove: &str) -> bool {
    let code_to_remove = code_to_remove.to_ascii_lowercase();
    let before = parse_lang_codes(&options.easy_langs);
    let after = before
        .iter()
        .filter(|code| **code != code_to_remove)
        .cloned()
        .collect::<Vec<_>>();
    if after.len() == before.len() {
        return false;
    }
    options.easy_langs = after.join(", ");
    true
}

fn sorted_language_options(
    langs: &[(&'static str, &'static str)],
) -> Vec<(&'static str, &'static str)> {
    let mut out = langs.to_vec();
    // Sort by the localized display label so the dropdown is alphabetical in the
    // active UI language, not by the internal catalog key.
    out.sort_by(|(code_a, title_a), (code_b, title_b)| {
        lang_label(title_a)
            .to_lowercase()
            .cmp(&lang_label(title_b).to_lowercase())
            .then_with(|| code_a.cmp(code_b))
    });
    out
}

fn parse_lang_codes(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for code in raw
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
    {
        let normalized = code.to_ascii_lowercase();
        if out.iter().any(|item| item == &normalized) {
            continue;
        }
        out.push(normalized);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        AiRequirement, OcrEngine, OcrPanelOptions, PaddleVlVariant, engine_button_requirement, engine_marker,
        normalize_selected_paddle_lang, paddle_vl_variant_label, parse_replacement_targets, selected_mode_requirement,
    };

    /// A known key or legacy alias is spelled canonically, whichever list is shown; anything
    /// else is kept as it is, never replaced by another language.
    #[test]
    fn paddle_selection_is_canonicalized_or_kept_never_replaced() {
        let mut options = OcrPanelOptions::default();
        for (stored, expected) in [("cyrillic_v3", "eslav_v5"), (" Korean ", "korean_v5"), ("telugu_v3", "telugu_v3"), ("klingon_v9", "klingon_v9"), ("", "")] {
            for show_full in [false, true] {
                options.paddle_lang = stored.to_string();
                options.paddle_show_full_langs = show_full;
                normalize_selected_paddle_lang(&mut options);
                assert_eq!(options.paddle_lang, expected, "{stored:?} show_full={show_full}");
            }
        }
    }
    use crate::ocr::default_ai_api_ocr_instruction;

    /// An untouched default instruction (the initial one, or the legacy Korean text older
    /// settings stored) follows the OCR input language; a user edit is never rewritten.
    #[test]
    fn default_ai_api_instruction_follows_the_source_language_and_edits_are_kept() {
        let mut options = OcrPanelOptions::default();
        options.sync_default_ai_api_instruction("ja");
        assert_eq!(options.ai_api.system_instruction, default_ai_api_ocr_instruction("ja"));
        options.sync_default_ai_api_instruction("auto");
        assert_eq!(options.ai_api.system_instruction, default_ai_api_ocr_instruction("auto"));

        options.ai_api.system_instruction = default_ai_api_ocr_instruction("ko").replace("ko.", "Korean.");
        options.sync_default_ai_api_instruction("zh-cn");
        assert_eq!(options.ai_api.system_instruction, default_ai_api_ocr_instruction("zh-cn"));

        options.ai_api.system_instruction = "Only read the speech bubbles.".to_string();
        options.sync_default_ai_api_instruction("ja");
        assert_eq!(options.ai_api.system_instruction, "Only read the speech bubbles.");
    }

    #[test]
    fn selected_mode_requirement_is_model_aware() {
        let torch = OcrPanelOptions {
            engine: OcrEngine::MangaOcr,
            manga_model: "base_torch".to_string(),
            ..Default::default()
        };
        assert_eq!(
            selected_mode_requirement(&torch),
            Some(AiRequirement::Torch)
        );

        let onnx = OcrPanelOptions {
            engine: OcrEngine::MangaOcr,
            manga_model: "base_onnx".to_string(),
            ..Default::default()
        };
        assert_eq!(selected_mode_requirement(&onnx), Some(AiRequirement::Onnx));

        let paddle = OcrPanelOptions {
            engine: OcrEngine::PaddleOcr,
            ..Default::default()
        };
        assert_eq!(
            selected_mode_requirement(&paddle),
            Some(AiRequirement::Onnx)
        );

        let ai_api = OcrPanelOptions {
            engine: OcrEngine::AiApi,
            ..Default::default()
        };
        assert_eq!(selected_mode_requirement(&ai_api), None);
    }

    /// Every engine, spelled through an exhaustive match so a new variant fails to compile here
    /// until the truth table below covers it.
    fn all_engines() -> [OcrEngine; 8] {
        let all = [
            OcrEngine::MangaOcr,
            OcrEngine::EasyOcr,
            OcrEngine::PaddleOcr,
            OcrEngine::PaddleVl,
            OcrEngine::Surya,
            OcrEngine::AiApi,
            OcrEngine::Baberu,
            OcrEngine::NeuroLate,
        ];
        for engine in all {
            match engine {
                OcrEngine::MangaOcr
                | OcrEngine::EasyOcr
                | OcrEngine::PaddleOcr
                | OcrEngine::PaddleVl
                | OcrEngine::Surya
                | OcrEngine::AiApi
                | OcrEngine::Baberu
                | OcrEngine::NeuroLate => {}
            }
        }
        all
    }

    /// Expected Torch need per engine and MangaOCR model: the Translation tab's
    /// Torch-unavailable status depends on exactly this table.
    fn expected_requires_torch(engine: OcrEngine, manga_model: &str) -> bool {
        match engine {
            OcrEngine::EasyOcr | OcrEngine::PaddleVl | OcrEngine::Surya => true,
            OcrEngine::MangaOcr => matches!(manga_model, "base_torch" | " BASE_TORCH "),
            OcrEngine::PaddleOcr | OcrEngine::AiApi | OcrEngine::Baberu | OcrEngine::NeuroLate => false,
        }
    }

    #[test]
    fn torch_need_truth_table_matches_selected_mode_requirement() {
        let models = ["base_onnx", "2025_onnx", "base_torch", " BASE_TORCH ", ""];
        for engine in all_engines() {
            for model in models {
                let options = OcrPanelOptions {
                    engine,
                    manga_model: model.to_string(),
                    ..Default::default()
                };
                assert_eq!(
                    expected_requires_torch(engine, model),
                    matches!(selected_mode_requirement(&options), Some(AiRequirement::Torch)),
                    "engine {engine:?}, manga_model {model:?}"
                );
            }
        }
    }

    #[test]
    fn engine_button_requirement_is_permissive_for_manga() {
        assert_eq!(
            engine_button_requirement(OcrEngine::MangaOcr),
            Some(AiRequirement::TorchOrOnnx)
        );
        assert_eq!(engine_button_requirement(OcrEngine::AiApi), None);
    }

    /// The cloud engines need no local runtime: ungated buttons, no marker, no requirement.
    #[test]
    fn cloud_engines_have_no_runtime_requirement() {
        for engine in [OcrEngine::AiApi, OcrEngine::NeuroLate] {
            assert_eq!(engine_button_requirement(engine), None, "{engine:?}");
            assert_eq!(engine_marker(engine), None, "{engine:?}");
            assert_eq!(selected_mode_requirement(&OcrPanelOptions { engine, ..Default::default() }), None, "{engine:?}");
        }
    }

    #[test]
    fn parses_quoted_comma_separated_targets() {
        assert_eq!(parse_replacement_targets("'·', '・'"), vec!["·", "・"]);
        assert_eq!(parse_replacement_targets("\"…\""), vec!["…"]);
        assert_eq!(parse_replacement_targets("·, ・"), vec!["·", "・"]);
    }

    #[test]
    fn skips_empty_and_quotes_only_targets() {
        assert!(parse_replacement_targets("").is_empty());
        assert!(parse_replacement_targets("'', \"\"").is_empty());
        assert_eq!(parse_replacement_targets("'·', ''").to_vec(), vec!["·"]);
    }

    #[test]
    fn default_options_yield_dot_substitutions() {
        let options = OcrPanelOptions::default();
        let runtime = options.runtime_char_replacements();
        assert_eq!(runtime.len(), 2);
        assert_eq!(runtime[0].targets, vec!["·", "・"]);
        assert_eq!(runtime[0].replacement, ".");
        assert_eq!(runtime[1].targets, vec!["…"]);
        assert_eq!(runtime[1].replacement, "...");
    }

    #[test]
    fn master_toggle_off_disables_all_rules() {
        let options = OcrPanelOptions {
            replace_chars_enabled: false,
            ..Default::default()
        };
        assert!(options.runtime_char_replacements().is_empty());
    }

    #[test]
    fn disabled_rule_is_skipped() {
        let mut options = OcrPanelOptions::default();
        options.char_replacements[0].enabled = false;
        let runtime = options.runtime_char_replacements();
        assert_eq!(runtime.len(), 1);
        assert_eq!(runtime[0].targets, vec!["…"]);
    }

    /// Baberu runs on onnxruntime (native or the backend's), never PyTorch.
    #[test]
    fn baberu_needs_onnx_and_is_marked_onnx() {
        let baberu = OcrPanelOptions { engine: OcrEngine::Baberu, ..Default::default() };
        assert_eq!(selected_mode_requirement(&baberu), Some(AiRequirement::Onnx));
        assert_eq!(engine_button_requirement(OcrEngine::Baberu), Some(AiRequirement::Onnx));
        assert_eq!(engine_marker(OcrEngine::Baberu), Some("ONNX"));
    }

    /// The variant dropdown shows one distinct localized label per variant, none of which
    /// is the persisted key, and a fresh panel starts on the default variant.
    #[test]
    fn paddle_vl_variant_labels_are_distinct_and_default_is_official_1_6() {
        assert_eq!(OcrPanelOptions::default().paddle_vl_model, PaddleVlVariant::Official16);
        let labels: Vec<&str> = PaddleVlVariant::ALL.into_iter().map(paddle_vl_variant_label).collect();
        // No catalog is installed in unit tests, so a label resolves to its key; catalog
        // presence is checked by `ms-i18n`'s key-validation test.
        for (variant, label) in PaddleVlVariant::ALL.into_iter().zip(&labels) {
            assert_ne!(*label, variant.key());
        }
        let mut unique = labels.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), labels.len());
    }
}
