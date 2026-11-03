/*
File: region_edit_v2/host_panels.rs

Purpose:
The two panel bodies of `RegionEditHost` (`host.rs`): the compact part in «Выбранный
инструмент» (engine picker, mask/marks switch, brush and marks colour, mask layer, mask
generation, mask actions, marks mode, per-layer pixel counts) and the host's own half of the main «Редактор области» panel (the run / apply / cancel
row, the «no mask needed» hint, the frame's status line, the size violation and the last
message, and the variant switcher while the host holds several generation results). Split from `host.rs` only to keep that file readable; the two are one type.

Key functions:
- `draw_engine_picker()`, `draw_brush_controls()`, `draw_layer_picker()`,
  `draw_mask_generation()`, `draw_mask_actions()`, `draw_marks_mode()`, `draw_mask_summary()`:
  the compact panel
- `marks_mode_label()`: the caption of one marks mode
- `draw_host_actions()`: the host's part of the main panel
- `parameters_ctx()`, `apply_parameters_request()`: the marks facts the engine's parameter body
  is handed, and the marks mode / colour change it asked for, applied after its draw
- `draw_variant_switcher()`: the panel's copy of the frame's variant row
- `constraint_lines()`: the active engine's size rules as panel sentences (pure, tested)
- `engine_picker_shown()`: the one-engine rule of the picker (pure, tested)

Notes:
A panel body runs inside `CanvasView::draw` and may mutate only the tool, so every action that
needs the canvas or the project QUEUES (`RegionFrame::request_*`, `generate_mask_requested`) and
`draw_overlay_ui` performs it; mask-only edits of the tool's own stack (undo, erase, «Заполнить
обведённое») run at once.
Localized controls take their `id_salt` from the tool's `HostSpec`, so two hosted tools never
share stored widget state.
*/

use super::engine::{AiEngine, EngineSection, MarksMode, ParametersCtx, ParametersRequest, violation_text};
use super::frame::{PaintTarget, variant_combo};
use super::geometry::{FrameConstraints, check_size};
use super::host::{RegionEditHost, reconcile_marks_mode};
use crate::input::CleaningLabels;
use super::variants::VariantPick;
use crate::tools::mask_generation;
use ms_widgets::{AiButton, AiCaps, AiRequirement, WheelSlider};
use eframe::egui;

/// Smallest and largest brush radius, in region pixels, the compact panel offers.
///
/// `MaskBrush` clamps to its own range anyway, so these bound the SLIDER, not the brush; they
/// are kept equal to that range so the slider cannot present a value the brush would refuse.
const BRUSH_RADIUS_MIN_PX: usize = 1;
const BRUSH_RADIUS_MAX_PX: usize = 200;

/// The picker sections, in the order they are drawn. A section with no engine is skipped.
const ENGINE_SECTIONS: [EngineSection; 2] = [EngineSection::WithoutPrompt, EngineSection::WithPrompt];

/// How much taller than an ordinary button «Обработать» is drawn.
///
/// It is the panel's primary action and sits in a row with two secondary ones, so it is given
/// half again their height. Only the SPACING is scaled — the widget, its colours and its shape
/// stay the theme's, so the button reads as emphasised rather than as a different control.
const PROCESS_BUTTON_EMPHASIS: f32 = 1.5;

/// Width of the variant combo in the main panel, in points: narrower than the frame's own, the
/// panel is, and the row wraps when the panel is narrower still.
const VARIANT_PANEL_COMBO_W: f32 = 180.0;

impl RegionEditHost {
    /// The marks facts the selected engine's parameter body is handed this frame: whether a
    /// mark is drawn, the mode IN FORCE (`reconcile_marks_mode`, what a run started now would
    /// use), the marks colour, and the `cleaning.frame.marks_rect` binding from `labels`.
    #[must_use]
    pub(super) fn parameters_ctx<'a>(&self, labels: &'a CleaningLabels) -> ParametersCtx<'a> {
        ParametersCtx {
            marks_drawn: !self.frame.masks().marks_is_empty(),
            marks_mode: reconcile_marks_mode(self.marks_mode, self.marks_support()),
            marks_color: self.frame.marks_color(),
            marks_rect_binding: &labels.frame_marks_rect,
        }
    }

    /// Applies what the engine's parameter body asked for this frame. A marks mode the engine
    /// does not support is refused and logged (the engine asked for something its own
    /// `marks_support()` denies). A colour first ends a pending eyedropper sampling, which
    /// would otherwise put its pre-sampling colour back over the requested one.
    pub(super) fn apply_parameters_request(&mut self, request: ParametersRequest) {
        if let Some(mode) = request.marks_mode {
            if self.marks_support().supports(mode) {
                self.marks_mode = mode;
            } else {
                ms_log::runtime_log::log_warn(format!(
                    "{} the engine asked for the marks mode {mode:?}, which its own marks_support() does not offer; the mode stays {:?}",
                    self.spec.log_tag, self.marks_mode
                ));
            }
        }
        if let Some(color) = request.marks_color {
            self.cancel_marks_eyedropper();
            self.frame.set_marks_color(color);
        }
    }

    /// Draws the engine picker: toggle buttons in one row per non-empty section (§13.1).
    ///
    /// Each button is enabled on its OWN answer of the one switch rule
    /// ([`RegionEditHost::engine_switch_refusal`], also enforced by `select_engine`), whose text
    /// is that button's disabled tooltip, because "the button is grey" is not a reason a user
    /// can act on: work in flight closes every other button, the selected engine's own refusal
    /// ([`AiEngine::switch_block_reason`], a model job on its bundle) likewise, and a frame that
    /// holds work closes only the engines that declare another number of mask layers. The
    /// selected engine's button never closes on the rule: clicking it is no switch.
    ///
    /// Each engine's button is ALSO gated on the local runtimes it can run on
    /// ([`AiEngine::ai_requirement`], strict `AiCaps`): an `AiButton` that explains the missing
    /// runtime on hover (LaMa / SDXL need Torch, FLUX Torch or Stable-Diffusion.cpp). A selected
    /// engine whose runtime goes away stays selected; its run is refused by the run gate.
    ///
    /// Not drawn at all for a one-engine catalog ([`engine_picker_shown`]): a row with a single
    /// button that cannot switch to anything is noise. Returns whether anything was drawn, so
    /// the caller separates it from what follows only when it is there.
    pub(super) fn draw_engine_picker(&mut self, ui: &mut egui::Ui) -> bool {
        if self.engines.is_empty() {
            ui.colored_label(ui.visuals().error_fg_color, t!("cleaning.tools.area_editor.error_no_engine"));
            return true;
        }
        if !engine_picker_shown(self.engines.len()) {
            return false;
        }
        // One snapshot for every row: whether a disabled button owes the switch rule's reason or
        // the `AiButton`'s own runtime reason.
        let caps = AiCaps::current();
        let mut requested: Option<usize> = None;
        for section in ENGINE_SECTIONS {
            // Captions and refusals are resolved here, before the row closure, so the closure
            // borrows only this local list and not `self`.
            let entries: Vec<(usize, String, Option<AiRequirement>, Option<String>)> = self
                .engines
                .iter()
                .enumerate()
                .filter(|(_, engine)| engine.section() == section)
                .map(|(idx, engine)| (idx, engine.title(), engine.ai_requirement(), self.engine_switch_refusal(idx)))
                .collect();
            if entries.is_empty() {
                continue;
            }
            ui.label(match section {
                EngineSection::WithoutPrompt => t!("cleaning.tools.area_editor.section_without_prompt"),
                EngineSection::WithPrompt => t!("cleaning.tools.area_editor.section_with_prompt"),
            });
            ui.horizontal_wrapped(|ui| {
                // Inside a wrapping layout egui defaults widget text to `Wrap`, which would
                // break a long engine name over two LINES instead of moving its button to the
                // next ROW — the same fix `tab.rs::draw_tool_button_rows` makes.
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                for (idx, title, requirement, refusal) in entries {
                    let selected = idx == self.selected;
                    let enabled = refusal.is_none();
                    let disabled_hint = refusal.unwrap_or_default();
                    let response = match requirement {
                        Some(requirement) => {
                            let drawn = AiButton::new(title, requirement).selected(selected).and_enabled(enabled).draw(ui);
                            // The `AiButton` names an unmet runtime itself; the switch rule's reason
                            // is added only when the runtime is there and the rule alone closes it.
                            if requirement.satisfied(&caps) && !enabled { drawn.response.on_disabled_hover_text(disabled_hint) } else { drawn.response }
                        }
                        None => ui.add_enabled(enabled, egui::Button::new(title).selected(selected)).on_disabled_hover_text(disabled_hint),
                    };
                    if response.clicked() {
                        requested = Some(idx);
                    }
                }
            });
        }
        if let Some(idx) = requested {
            self.select_engine(idx);
        }
        true
    }

    /// Draws the brush block of the compact panel: the mask/marks switch on top, the radius of
    /// the CURRENT brush, the marks colour (marks mode only) and the paint/erase mode.
    ///
    /// The two brushes keep separate radii, so the slider always shows and edits the one in
    /// use. The colour selector runs inside its own id scope, salted with the tool id, so two
    /// hosted tools never share its popup state.
    pub(super) fn draw_brush_controls(&mut self, ui: &mut egui::Ui) {
        let mut target = self.frame.paint_target();
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut target, PaintTarget::Mask, t!("cleaning.tools.area_editor.paint_mask_button"));
            ui.selectable_value(&mut target, PaintTarget::Marks, t!("cleaning.tools.area_editor.paint_marks_button"));
        });
        if target == PaintTarget::Mask {
            // The colour row is about to disappear; a sampling it was waiting on ends with it.
            self.cancel_marks_eyedropper();
        }
        self.frame.set_paint_target(target);

        let mut radius = self.frame.active_brush_mut().radius_px();
        if ui
            .add(
                WheelSlider::new(&mut radius, BRUSH_RADIUS_MIN_PX..=BRUSH_RADIUS_MAX_PX)
                    .text(t!("cleaning.common.size_label")),
            )
            .changed()
        {
            // The setter answers whether it changed anything after clamping; the slider is
            // rebuilt from the brush next frame either way, so the answer has no reader here.
            self.frame.active_brush_mut().set_radius_px(radius);
        }

        if target == PaintTarget::Marks {
            let mut color = self.frame.marks_color();
            let selector = &mut self.marks_color_selector;
            let presets = &mut self.marks_presets;
            ui.horizontal(|ui| {
                ui.label(t!("cleaning.tools.area_editor.marks_color_label"));
                ui.push_id((self.spec.tool_id, "marks_color"), |ui| {
                    // `presets_changed` has no reader: the marks presets live for the session
                    // only, and the edited cell is already in `marks_presets`.
                    let response = selector.draw_with_presets(ui, &mut color, Some(presets));
                    response.changed
                })
            });
            self.frame.set_marks_color(color);
            self.marks_selector_drawn = true;
        }

        let mut erase = self.frame.erase();
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut erase, false, t!("cleaning.tools.area_editor.brush_paint_button"));
            ui.selectable_value(&mut erase, true, t!("cleaning.tools.area_editor.brush_erase_button"))
                .on_hover_text(tf!("cleaning.tools.area_editor.brush_erase_gesture_hint", erase = self.labels.frame_erase));
        });
        self.frame.set_erase(erase);
    }

    /// Draws the mask-layer picker of the compact panel.
    ///
    /// The layer names come from the FRAME, which holds what the active engine declared, so a
    /// switch renames the buttons without this panel knowing anything about engines. A single
    /// layer needs no picker — the switch would be a button that cannot do anything.
    pub(super) fn draw_layer_picker(&mut self, ui: &mut egui::Ui) {
        if self.frame.masks().layer_count() < 2 {
            return;
        }
        ui.label(t!("cleaning.tools.area_editor.mask_layer_label"));
        let mut active = self.frame.masks().active();
        let labels: Vec<(usize, String)> = (0..self.frame.masks().layer_count())
            .map(|idx| (idx, self.frame.layer_label(idx)))
            .collect();
        ui.horizontal_wrapped(|ui| {
            for (idx, label) in labels {
                ui.selectable_value(&mut active, idx, label);
            }
        });
        self.frame.masks_mut().set_active(active);
    }

    /// Draws the two mask actions of the compact panel: undo the latest stroke — a mask stroke,
    /// a marks stroke or a marks rectangle, from the one shared history — and erase everything,
    /// marks included.
    pub(super) fn draw_mask_actions(&mut self, ui: &mut egui::Ui) {
        let editable = self.mask_editable();
        let has_mask = !self.frame.masks().is_blank();
        let mut nothing_to_undo = false;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    editable && has_mask,
                    egui::Button::new(t!("cleaning.tools.area_editor.undo_stroke_button")),
                )
                .clicked()
                && !self.frame.masks_mut().undo()
            {
                nothing_to_undo = true;
            }
            if ui
                .add_enabled(
                    editable && has_mask,
                    egui::Button::new(t!("cleaning.region_frame.button.clear_mask")),
                )
                .clicked()
            {
                self.frame.masks_mut().clear_all();
            }
        });
        if nothing_to_undo {
            self.report_info(t!("cleaning.tools.area_editor.nothing_to_undo").to_string());
        }
    }

    /// Draws the marks-mode selector of the compact panel: how the marks layer reaches the
    /// selected engine.
    ///
    /// Every mode is listed; one the engine does not accept is disabled with a tooltip that
    /// says so, rather than hidden, so the user learns the other forms exist. A click only
    /// changes the host's choice — `push_engine_rules` keeps it legal every frame.
    pub(super) fn draw_marks_mode(&mut self, ui: &mut egui::Ui) {
        let support = self.marks_support();
        let current = self.marks_mode;
        let mut requested: Option<MarksMode> = None;
        ui.label(t!("cleaning.tools.area_editor.marks_mode_label"));
        ui.horizontal_wrapped(|ui| {
            // The same reason as the engine picker: move a long caption to the next row
            // instead of breaking it over two lines.
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            for mode in MarksMode::ALL {
                let response = ui
                    .add_enabled(support.supports(mode), egui::Button::new(marks_mode_label(mode)).selected(mode == current))
                    .on_disabled_hover_text(t!("cleaning.tools.area_editor.marks_mode_unsupported_hint"));
                if response.clicked() {
                    requested = Some(mode);
                }
            }
        });
        if let Some(mode) = requested
            && support.supports(mode)
        {
            self.marks_mode = mode;
        }
    }

    /// Draws the mask-generation block of the compact panel: the source picker, the selected
    /// source's parameters in a collapsed section, the live progress of a streaming source, and
    /// one row with «Сгенерировать маску» and «Заполнить обведённое».
    ///
    /// It sits among the mask actions because that is what it is — filling the selected layer
    /// from a backend detector instead of by hand — and it is the HOST's, not an engine's: every
    /// engine gets it, including the ones whose mask means "you may change here" rather than
    /// "remove this". The block therefore says nothing about what the mask means; the engines
    /// state that in their own panel bodies.
    ///
    /// «Сгенерировать маску» only QUEUES the job ([`Self::generate_mask_requested`]): a dock
    /// panel body may mutate the tool alone, and the load needs the canvas and the project.
    /// «Заполнить обведённое» needs neither, so it fills the selected layer at once
    /// ([`Self::fill_enclosed_in_frame`]), like the undo and erase buttons of the mask actions.
    pub(super) fn draw_mask_generation(&mut self, ui: &mut egui::Ui) {
        self.mask_generation.refresh_watermark_catalog(ui.ctx());

        let torch_available = self.torch_available;
        let section_id = ui.make_persistent_id(self.spec.mask_generation_section_salt);
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), section_id, false)
            .show_header(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(t!("cleaning.mask_editor.mask_gen_params_heading"));
                    ui.add_space(8.0);
                    self.mask_generation.draw_source_picker(ui, self.spec.mask_source_picker_salt, torch_available);
                });
            })
            .body(|ui| self.mask_generation.draw_source_params(ui));
        // Outside the collapsible, so a running detection stays visible while the parameters
        // are folded away.
        self.mask_generation.draw_progress(ui, self.mask_generation_rx.as_ref());

        // The button's enablement and its tooltip come from the SAME rule the click is checked
        // against, so a greyed-out button and a refused click can never give different reasons.
        let block_reason = self.mask_generation_block_reason();
        let hint = match block_reason {
            Some((ref text, _)) => text.clone(),
            None => mask_generation::generate_button_hover_text(
                self.mask_generation.params.source,
                self.backend_available,
                self.torch_available,
            ),
        };
        let fill_block_reason = self.fill_enclosed_block_reason();
        let fill_hint = match fill_block_reason {
            Some((ref text, _)) => text.clone(),
            None => t!("cleaning.tools.area_editor.fill_enclosed_tooltip").to_string(),
        };
        let mut fill_clicked = false;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(block_reason.is_none(), egui::Button::new(t!("cleaning.mask_editor.generate_mask_button")))
                .on_hover_text(hint.clone())
                // `on_hover_text` is enabled-only (`Tooltip::for_enabled`), so the reason the
                // button is greyed out needs the disabled variant too.
                .on_disabled_hover_text(hint)
                .clicked()
            {
                self.generate_mask_requested = true;
            }
            // Same pairing as above: enablement and both tooltips come from the one rule the
            // action re-checks.
            fill_clicked = ui
                .add_enabled(fill_block_reason.is_none(), egui::Button::new(t!("cleaning.tools.area_editor.fill_enclosed_button")))
                .on_hover_text(fill_hint.clone())
                .on_disabled_hover_text(fill_hint)
                .clicked();
        });
        if fill_clicked {
            self.fill_enclosed_in_frame();
        }
    }

    /// One line per mask layer with its painted-pixel count, while anything is painted.
    ///
    /// It answers the one question neither the frame's chrome nor its status line can: the
    /// frame stays LOCKED — green, unmovable, unresizable — while a SINGLE mask pixel is set
    /// anywhere inside it, and a stray dot is invisible at a low zoom. The counts name the
    /// layer that still holds something, so the user can undo that stroke instead of erasing
    /// the whole mask to get the frame back.
    ///
    /// Marks lock the frame exactly like a mask, so they get a line of their own.
    pub(super) fn draw_mask_summary(&self, ui: &mut egui::Ui) {
        let masks = self.frame.masks();
        if !masks.is_empty() {
            for idx in 0..masks.layer_count() {
                ui.small(tf!(
                    "cleaning.tools.area_editor.layer_row",
                    name = self.frame.layer_label(idx),
                    count = masks.layer_set_px(idx)
                ));
            }
        }
        if !masks.marks_is_empty() {
            ui.small(tf!("cleaning.tools.area_editor.marks_row", count = masks.marks_set_px()));
        }
    }

    /// Draws the host's own part of the main panel: the run button, the two actions that
    /// resolve a pending result, the variant switcher, the green «no mask needed» hint, the
    /// frame's status line and the last message.
    ///
    /// «Обработать» lives HERE and nowhere else: the frame's own chrome row carries Применить /
    /// Сравнить / Скрыть рамку / Отменить / Стереть маску. Applying, cancelling and switching
    /// variants are repeated here because a frame holding a result is LOCKED and a locked frame
    /// may scroll out of view entirely — its chrome rows are then unreachable and this panel is
    /// the only way to resolve the result, or to choose which variant «Применить» merges.
    pub(super) fn draw_host_actions(&mut self, ui: &mut egui::Ui) {
        let enabled = self.frame.buttons();
        let block_reason = self.run_block_reason();
        ui.horizontal_wrapped(|ui| {
            // `interact_size.y` is what actually sets a button's height — a `Button` takes the
            // larger of it and its padded text — so the emphasis is applied there, and the
            // padding is scaled with it or the label would rattle inside a taller frame.
            // The base is measured rather than assumed, so the button keeps its proportion if
            // the theme's font or spacing changes.
            let base_height = ui.spacing().interact_size.y.max(
                ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y,
            );
            let process = ui
                .scope(|ui| {
                    let spacing = ui.spacing_mut();
                    spacing.button_padding *= PROCESS_BUTTON_EMPHASIS;
                    spacing.interact_size.y = base_height * PROCESS_BUTTON_EMPHASIS;
                    ui.add_enabled(
                        enabled.process && block_reason.is_none(),
                        egui::Button::new(t!("cleaning.tools.area_editor.process_button")),
                    )
                })
                .inner;
            // A refusal (the engine's own reason, else the host's PyTorch rule) is more specific
            // than the generic hint, so it wins when there is one: "no model selected" beats
            // "paint a mask first".
            let process = match block_reason.as_ref() {
                Some(reason) => process.on_disabled_hover_text(reason),
                None => process.on_hover_text(t!("cleaning.tools.area_editor.process_hint")),
            };
            if process.clicked() {
                self.frame.request_process();
            }
            if ui
                .add_enabled(enabled.apply, egui::Button::new(t!("cleaning.region_frame.button.apply")))
                .clicked()
            {
                self.frame.request_apply();
            }
            if ui
                .add_enabled(enabled.cancel, egui::Button::new(t!("cleaning.region_frame.button.cancel")))
                .clicked()
            {
                self.frame.request_cancel();
            }
        });
        self.draw_variant_switcher(ui);
        self.draw_empty_mask_hint(ui);
        ui.label(self.frame.status_text());
        if let Some(violation) = self.frame.size_violation() {
            ui.colored_label(ui.visuals().error_fg_color, violation_text(violation));
            self.draw_size_requirements(ui);
        }
        if let Some(message) = self.message.as_ref() {
            if message.error {
                ui.colored_label(ui.visuals().error_fg_color, &message.text);
            } else {
                ui.small(&message.text);
            }
        }
    }

    /// The panel's copy of the frame's variant switcher: the same combo and the same picks,
    /// queued through the frame. Nothing while the frame shows no row.
    fn draw_variant_switcher(&mut self, ui: &mut egui::Ui) {
        let Some(row) = self.frame.variant_row().cloned() else {
            return;
        };
        let mut pick = None;
        ui.horizontal_wrapped(|ui| {
            if ui.button("◀").on_hover_text(t!("cleaning.region_frame.variant_prev_tooltip")).clicked() {
                pick = Some(VariantPick::Prev);
            }
            if let Some(picked) = variant_combo(ui, (self.spec.tool_id, "variants"), VARIANT_PANEL_COMBO_W, &row) {
                pick = Some(picked);
            }
            if ui.button("▶").on_hover_text(t!("cleaning.region_frame.variant_next_tooltip")).clicked() {
                pick = Some(VariantPick::Next);
            }
        });
        if let Some(pick) = pick {
            self.frame.request_variant(pick);
        }
    }

    /// Says, in green under «Обработать», that a run may start with nothing painted.
    ///
    /// Drawn exactly while BOTH halves hold: no mask layer holds a single pixel, and the
    /// selected engine accepts an empty mask. It answers the question the button itself
    /// cannot — an enabled «Обработать» over an empty mask looks the same as one over a
    /// painted mask, so without this line the only way to learn that painting is optional
    /// is to click and see. The rule is generic on purpose: an engine that cannot run
    /// without a mask simply never shows it, and the frame's own gate
    /// (`FrameButtons::process`) refuses the run for that engine anyway — this line only
    /// reports the permission, it never grants one.
    ///
    /// Deliberately NOT a hint about the OTHER half: "paint the area the model may change"
    /// belongs to the engine's own panel body, which is where the mask's meaning is
    /// explained and where it differs from engine to engine.
    fn draw_empty_mask_hint(&self, ui: &mut egui::Ui) {
        if !self.frame.masks().is_empty() {
            return;
        }
        if !self.engine().is_some_and(AiEngine::allows_empty_mask) {
            return;
        }
        ui.small(
            egui::RichText::new(t!("cleaning.tools.area_editor.no_mask_hint"))
                // An affirmative hint ("works without a mask"): the shared success tone.
                .color(ms_theme::status::SUCCESS),
        );
    }

    /// Spells out the size the ACTIVE engine wants, under the sentence that says the current
    /// one is wrong.
    ///
    /// Drawn only while the frame is invalid: the numbers are what the user needs to resize
    /// towards, and naming them at every other moment would be noise beside a frame that is
    /// already the right shape. This is also the only place a switch to an engine with
    /// stricter requirements becomes actionable rather than merely red (D16).
    fn draw_size_requirements(&self, ui: &mut egui::Ui) {
        let constraints = self.frame.constraints();
        for line in constraint_lines(constraints) {
            ui.small(line);
        }
        // The size a drag would settle on, named only when it is a real way out: a legal size
        // that differs from the current one. A contradictory rule set has no such size, and
        // naming the red snap result there would point the user at another refusal.
        if let (Some((w, h)), Some(rect)) = (self.frame.snapped_size(), self.frame.rect_px())
            && (rect.w, rect.h) != (w, h)
            && check_size(w, h, constraints).is_none()
        {
            ui.small(tf!("cleaning.tools.area_editor.constraint_nearest", width = w, height = h));
        }
    }
}

/// The localized caption of one marks mode, resolved at draw time.
#[must_use]
pub(super) fn marks_mode_label(mode: MarksMode) -> &'static str {
    match mode {
        MarksMode::OverlayOnRegion => t!("cleaning.tools.area_editor.marks_mode_overlay_button"),
        MarksMode::SeparateReference => t!("cleaning.tools.area_editor.marks_mode_reference_button"),
        MarksMode::TransparentLayer => t!("cleaning.tools.area_editor.marks_mode_layer_button"),
    }
}

/// Whether the engine picker is drawn for a catalog of `engine_count` engines: only when there
/// is something to switch between. Generic on purpose — a hosted tool with one engine (the
/// cloud API editor) shows no picker, one with several (the AI area editor) keeps it.
#[must_use]
pub(super) fn engine_picker_shown(engine_count: usize) -> bool {
    engine_count >= 2
}

/// The active engine's size rules as panel sentences, one per rule that is set, in the
/// order grid and minimum side, maximum side, minimum area, maximum area, aspect, size
/// table, upscale allowance.
///
/// A symmetric aspect keeps the one-number sentence; only a genuinely two-sided limit spells
/// out the range. The values are printed as DECLARED (the geometry sanitizes them where it
/// reads them), so the sentence names what the engine asked for. Resolved on every call, so
/// it follows a language switch.
#[must_use]
pub(super) fn constraint_lines(c: &FrameConstraints) -> Vec<String> {
    let mut lines = vec![tf!(
        "cleaning.tools.area_editor.constraint_multiple",
        multiple = c.multiple,
        min_side = c.min_side
    )];
    if let Some(max_side) = c.max_side {
        lines.push(tf!("cleaning.tools.area_editor.constraint_max_side", max_side = max_side));
    }
    if let Some(min_area) = c.min_area {
        lines.push(tf!("cleaning.tools.area_editor.constraint_min_area", area = min_area));
    }
    if let Some(max_area) = c.max_area {
        lines.push(tf!("cleaning.tools.area_editor.constraint_max_area", area = max_area));
    }
    if let Some(aspect) = c.aspect {
        // Compared by bits: "declared symmetric" is the question, not "numerically close".
        if aspect.max_w_over_h.to_bits() == aspect.max_h_over_w.to_bits() {
            lines.push(tf!("cleaning.tools.area_editor.constraint_max_aspect", aspect = aspect.max_w_over_h));
        } else {
            lines.push(tf!(
                "cleaning.tools.area_editor.constraint_aspect_range",
                tall = aspect.max_h_over_w,
                wide = aspect.max_w_over_h
            ));
        }
    }
    if !c.sizes.is_empty() {
        let sizes = c.sizes.iter().map(|(w, h)| format!("{w}×{h}")).collect::<Vec<_>>().join(", ");
        lines.push(tf!("cleaning.tools.area_editor.constraint_sizes", sizes = sizes));
    }
    if c.max_upscale > 1 {
        lines.push(tf!("cleaning.tools.area_editor.constraint_upscale", factor = c.max_upscale));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::region_edit_v2::geometry::AspectLimit;

    /// One engine has nothing to switch to; the AI area editor's four keep their picker.
    #[test]
    fn the_engine_picker_is_shown_only_for_a_choice() {
        assert!(!engine_picker_shown(1));
        assert!(engine_picker_shown(2));
        assert!(engine_picker_shown(4));
    }

    /// The original rules read exactly as before the extension, one sentence each, and every
    /// extended rule adds its own sentence in the documented order.
    #[test]
    fn constraint_lines_name_every_rule_that_is_set() {
        // `tf!` answers against the PROCESS-GLOBAL catalog; install the reference catalog
        // under the shared lock, as the other UI-string tests of this crate do.
        let _locale_guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().expect("locale lock");
        let en = ms_i18n::LocaleTag::parse("en").expect("en tag is valid");
        ms_i18n::set_locale(&en).expect("en catalog installs");

        let klein = FrameConstraints { multiple: 16, min_side: 128, max_area: Some(1_048_576), aspect: Some(AspectLimit::symmetric(8.0)), ..FrameConstraints::UNCONSTRAINED };
        assert_eq!(
            constraint_lines(&klein),
            vec![
                "Multiple of 16 px, shortest side from 128 px".to_string(),
                "Area up to 1048576 px²".to_string(),
                "Aspect ratio up to 8:1".to_string(),
            ]
        );
        assert_eq!(constraint_lines(&FrameConstraints::UNCONSTRAINED).len(), 1, "the grid line is always there");

        static SIZES: [(u32, u32); 2] = [(1024, 1024), (832, 1248)];
        let full = FrameConstraints {
            multiple: 8,
            min_side: 64,
            max_side: Some(2048),
            min_area: Some(65_536),
            max_area: Some(4_194_304),
            aspect: Some(AspectLimit { max_w_over_h: 2.0, max_h_over_w: 3.0 }),
            sizes: &SIZES,
            max_upscale: 4,
        };
        assert_eq!(
            constraint_lines(&full),
            vec![
                "Multiple of 8 px, shortest side from 64 px".to_string(),
                "Each side up to 2048 px".to_string(),
                "Area from 65536 px²".to_string(),
                "Area up to 4194304 px²".to_string(),
                "Aspect ratio from 1:3 to 2:1".to_string(),
                "Allowed sizes only: 1024×1024, 832×1248".to_string(),
                "The region may be upscaled up to ×4 before processing".to_string(),
            ]
        );
    }
}
