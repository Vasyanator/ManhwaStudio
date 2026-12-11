/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/removal/params.rs

Purpose:
The selected removed copy and its parameter editor in «Выбранный инструмент»: the copy's class,
«Обработать как необрезанный» (a cut copy) / «Обработать как обрезанный» (a copy the user
cleared), «Однородный фон (быстрая заливка)», strength, offset X / Y, fill growth, «Пересчитать»
(redo the removal of THIS copy with the edited parameters, on a worker) and «По умолчанию». The removal
brush's panel section is drawn here too (`draw_brush`).

Key structures:
- `Selection`: the selected copy (key, class, cut state, the parameters its layer holds now, the
  draft).
- `EditorView`: what the editor shows this frame besides the selection.

Key functions:
- `draw_editor()`, `draw_brush()`: the two sections; buttons only store a `RemovalCommand`.
- `redo_error_text()`: the localized reason a redo failed.

Notes:
- Draw only (inside `CanvasView::draw`): a button stores a command for the next
  `draw_overlay_ui`; nothing runs here.
- Every localized widget sits under a stable `push_id` (its i18n key), so a language switch
  keeps the widgets' state.
- Ranges come from the engine (`ms_watermark::constants`), never copied.
*/

use eframe::egui;
use ms_watermark::RemovalParams;
use ms_watermark::constants::{FILL_DILATE_MAX, OFFSET_MAX, STRENGTH_MAX, STRENGTH_MIN};
use ms_widgets::WheelSlider;

use super::brush::{BrushSettings, BrushTarget};
use super::panel::{RemovalCommand, swatch};
use crate::input::CleaningLabels;
use crate::watermark_removals::{CopyKey, CutState, RemovalClass};

/// The radius range of the brush slider: `MaskBrush`'s own bounds, as on the other cleaning
/// brushes' sliders (the shared size actions clamp to the same bounds).
const BRUSH_RADIUS_PX: std::ops::RangeInclusive<usize> = 1..=200;

/// Strength step of the editor's slider.
const STRENGTH_STEP: f64 = 0.01;

/// The selected copy (see the file header).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Selection {
    pub(super) key: CopyKey,
    pub(super) class: RemovalClass,
    /// Whether the mark counts as cut (picks the cut button the editor offers).
    pub(super) cut: CutState,
    /// The parameters the layer holds now (the draft is reset to them when they change: a redo
    /// landed, an undo).
    pub(super) params: RemovalParams,
    /// The edited parameters «Пересчитать» sends.
    pub(super) draft: RemovalParams,
}

impl Selection {
    /// A selection of `key` whose layer holds `cut` and `params`.
    pub(super) fn new(key: CopyKey, class: RemovalClass, cut: CutState, params: RemovalParams) -> Self {
        Self { key, class, cut, params, draft: params }
    }

    /// Follows the layer: class and cut state as they are; a change of its parameters resets the
    /// draft to them.
    pub(super) fn follow(&mut self, class: RemovalClass, cut: CutState, params: RemovalParams) {
        self.class = class;
        self.cut = cut;
        if self.params != params {
            self.params = params;
            self.draft = params;
        }
    }
}

/// What the editor shows besides the selection.
pub(super) struct EditorView<'a> {
    /// A redo of the selected copy is running.
    pub(super) redo_running: bool,
    /// The last redo of the selected copy failed (user text).
    pub(super) redo_failure: Option<&'a str>,
    /// Why «Пересчитать» waits (an apply is in progress); `None` = it does not.
    pub(super) redo_block: Option<&'a str>,
    /// The brush is on: a click paints, so the click-to-select hint is not shown.
    pub(super) brush_on: bool,
    pub(super) labels: &'a CleaningLabels,
}

/// The class line of the selected copy.
fn class_text(class: RemovalClass) -> &'static str {
    match class {
        RemovalClass::Uniform => t!("cleaning.tools.watermark_templates.removal_selected_uniform_label"),
        RemovalClass::Textured => t!("cleaning.tools.watermark_templates.removal_selected_textured_label"),
        RemovalClass::TexturedCut => t!("cleaning.tools.watermark_templates.removal_selected_cut_label"),
    }
}

/// The selection hint (no copy selected yet) or the editor of the selected copy.
pub(super) fn draw_editor(ui: &mut egui::Ui, selection: Option<&mut Selection>, view: &EditorView<'_>, command: &mut Option<RemovalCommand>) {
    let Some(selection) = selection else {
        if view.brush_on {
            return;
        }
        ui.weak(tf!("cleaning.tools.watermark_templates.removal_select_hint", select = view.labels.wm_select_copy, undo = view.labels.wm_removal_undo));
        return;
    };
    ui.push_id("cleaning.tools.watermark_templates.removal_selected_title", |ui| {
        ui.horizontal(|ui| {
            ui.strong(t!("cleaning.tools.watermark_templates.removal_selected_title"));
            if ui.small_button(t!("cleaning.tools.watermark_templates.removal_deselect_button")).clicked() {
                *command = Some(RemovalCommand::Deselect);
            }
        });
        ui.horizontal(|ui| {
            swatch(ui, selection.class.colour());
            ui.label(class_text(selection.class));
        });
        draw_cut_row(ui, selection, command);
        let draft = &mut selection.draft;
        ui.checkbox(&mut draft.uniform_fill, t!("cleaning.tools.watermark_templates.removal_uniform_fill_label"))
            .on_hover_text(t!("cleaning.tools.watermark_templates.removal_uniform_fill_tooltip"));
        let inversion = !draft.uniform_fill;
        ui.add_enabled(inversion, WheelSlider::new(&mut draft.strength, STRENGTH_MIN..=STRENGTH_MAX).step_by(STRENGTH_STEP).text(t!("cleaning.tools.watermark_templates.removal_strength_label")))
            .on_disabled_hover_text(t!("cleaning.tools.watermark_templates.removal_strength_tooltip"));
        let offset = i8::try_from(OFFSET_MAX).unwrap_or(i8::MAX);
        ui.add(WheelSlider::new(&mut draft.dx, -offset..=offset).text(t!("cleaning.tools.watermark_templates.removal_offset_x_label")));
        ui.add(WheelSlider::new(&mut draft.dy, -offset..=offset).text(t!("cleaning.tools.watermark_templates.removal_offset_y_label")));
        ui.add_enabled(draft.uniform_fill, WheelSlider::new(&mut draft.fill_dilate, 0..=FILL_DILATE_MAX).text(t!("cleaning.tools.watermark_templates.removal_fill_dilate_label")))
            .on_disabled_hover_text(t!("cleaning.tools.watermark_templates.removal_fill_dilate_tooltip"));
        ui.horizontal(|ui| {
            let changed = selection.draft != selection.params;
            let redo = ui.add_enabled(changed && view.redo_block.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.removal_redo_button")));
            let redo = match (view.redo_block, changed) {
                (Some(reason), _) => redo.on_disabled_hover_text(reason),
                (None, true) => redo.on_hover_text(t!("cleaning.tools.watermark_templates.removal_redo_tooltip")),
                (None, false) => redo.on_disabled_hover_text(t!("cleaning.tools.watermark_templates.removal_redo_unchanged_tooltip")),
            };
            if redo.clicked() {
                *command = Some(RemovalCommand::Redo);
            }
            let defaults = selection.class.default_params();
            if ui.add_enabled(selection.draft != defaults, egui::Button::new(t!("cleaning.tools.watermark_templates.removal_defaults_button"))).clicked() {
                selection.draft = defaults;
            }
        });
        if view.redo_running {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(t!("cleaning.tools.watermark_templates.removal_redo_running_status"));
            });
        }
        if let Some(failure) = view.redo_failure {
            ui.colored_label(ms_theme::status::ERROR, failure);
        }
    });
}

/// The cut state of the selected copy: a uniform cut copy says so (its class line does not), a
/// cut copy offers «Обработать как необрезанный», a copy the user cleared says so and offers
/// «Обработать как обрезанный». A whole copy shows nothing.
fn draw_cut_row(ui: &mut egui::Ui, selection: &Selection, command: &mut Option<RemovalCommand>) {
    match selection.cut {
        CutState::Whole => {}
        CutState::Cut => {
            ui.push_id("cleaning.tools.watermark_templates.removal_treat_uncut_button", |ui| {
                if matches!(selection.class, RemovalClass::Uniform) {
                    ui.weak(t!("cleaning.tools.watermark_templates.removal_selected_mark_cut_label"));
                }
                let button = ui.button(t!("cleaning.tools.watermark_templates.removal_treat_uncut_button")).on_hover_text(t!("cleaning.tools.watermark_templates.removal_treat_uncut_tooltip"));
                if button.clicked() {
                    *command = Some(RemovalCommand::TreatAsUncut);
                }
            });
        }
        CutState::ClearedByUser => {
            ui.push_id("cleaning.tools.watermark_templates.removal_treat_cut_button", |ui| {
                ui.weak(t!("cleaning.tools.watermark_templates.removal_selected_uncut_by_user_label"));
                let button = ui.button(t!("cleaning.tools.watermark_templates.removal_treat_cut_button")).on_hover_text(t!("cleaning.tools.watermark_templates.removal_treat_cut_tooltip"));
                if button.clicked() {
                    *command = Some(RemovalCommand::TreatAsCut);
                }
            });
        }
    }
}

/// The brush section: «Кисть» on / off, what a stroke does, the size, the hint.
pub(super) fn draw_brush(ui: &mut egui::Ui, brush: &mut BrushSettings, labels: &CleaningLabels) {
    ui.push_id("cleaning.tools.watermark_templates.removal_brush_label", |ui| {
        ui.toggle_value(&mut brush.enabled, t!("cleaning.tools.watermark_templates.removal_brush_label"))
            .on_hover_text(t!("cleaning.tools.watermark_templates.removal_brush_tooltip"));
        if !brush.enabled {
            return;
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut brush.target, BrushTarget::HideRemoval, t!("cleaning.tools.watermark_templates.removal_brush_hide_label"));
            ui.selectable_value(&mut brush.target, BrushTarget::ShowRemoval, t!("cleaning.tools.watermark_templates.removal_brush_show_label"));
        });
        let mut radius = brush.brush.radius_px();
        if ui.add(WheelSlider::new(&mut radius, BRUSH_RADIUS_PX).text(t!("cleaning.common.brush_label"))).changed() {
            brush.brush.set_radius_px(radius);
        }
        ui.weak(tf!("cleaning.tools.watermark_templates.removal_brush_hint", stroke = labels.stroke, erase = labels.erase_mode, size = labels.brush_size));
    });
}

/// The localized reason a redo failed (`error`: the engine's diagnostic text).
pub(super) fn redo_error_text(error: &str) -> String {
    tf!("cleaning.tools.watermark_templates.removal_redo_error", error = error)
}
