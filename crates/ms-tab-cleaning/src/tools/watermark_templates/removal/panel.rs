/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/removal/panel.rs

Purpose:
The removal section of the «Водяные знаки» tool in «Выбранный инструмент» (`CleaningTool::draw_ui`)
and every removal text: how many found marks wait, «Удалить знаки», the run's progress, the layers
per class with their colour swatches, the copies that failed, «Применить в клин», «Отменить
удаление», the in-memory note, the apply progress and its result.

Key structures:
- `RemovalCommand`: what a button asks the controller to do (next `draw_overlay_ui`).
- `PanelView`: what the section shows this frame.

Key functions:
- `draw()`: the section.
- `failure_text()`, `refusal_text()`: the localized reason of a failed copy / a refused page.

Notes:
Draw only: the section runs inside `CanvasView::draw`, so a button only stores a command.
*/

use eframe::egui;
use ms_models::clean_overlays_model::OVERLAY_HISTORY_LIMIT;

use super::apply::ApplyRefusal;
use super::job::RemovalPhase;
use super::layers_view::RemovalMarks;
use super::{ApplyNotice, RemovalState};
use crate::watermark_removals::{FailedCopy, RemovalClass, RemovalFailure};

/// Side of a class colour swatch, in points.
const SWATCH_SIDE: f32 = 10.0;

/// What a removal button asks the controller to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tools::watermark_templates) enum RemovalCommand {
    /// «Удалить знаки».
    Start,
    /// «Остановить» on the running block.
    Cancel,
    /// «Применить в клин».
    Apply,
    /// «Отменить удаление»: drop every layer.
    Discard,
    /// «Закрыть» on a failed run.
    DismissFailure,
    /// «Закрыть» on the last apply's result.
    DismissNotice,
    /// «Пересчитать»: redo the selected copy with the editor's draft (`params.rs`).
    Redo,
    /// «Снять выделение».
    Deselect,
    /// «Обработать как необрезанный»: the selected copy's mark counts as whole (`params.rs`).
    TreatAsUncut,
    /// «Обработать как обрезанный»: undoes the user's «…как необрезанный» of the selected copy.
    TreatAsCut,
}

/// What the section shows this frame.
pub(super) struct PanelView<'a> {
    /// Some detection run is stored (otherwise the section only explains where to start).
    pub(super) any_detection: bool,
    /// Found copies without a layer.
    pub(super) found: usize,
    /// Why «Удалить знаки» is disabled (`None` = enabled).
    pub(super) start_block: Option<&'a str>,
    pub(super) state: &'a RemovalState,
    /// `(done, total)` pages of an apply in progress.
    pub(super) applying: Option<(usize, usize)>,
    pub(super) notice: Option<&'a ApplyNotice>,
    pub(super) marks: &'a RemovalMarks,
    /// Why «Применить в клин» / «Отменить удаление» wait for the layer editing (a brush stroke in
    /// progress, a parameter redo running); `None` = they do not.
    pub(super) editing_block: Option<&'a str>,
    /// Why «Применить в клин» also waits for the rest of the tool (a detection reads the live
    /// clean); `None` = it does not.
    pub(super) apply_block: Option<&'a str>,
}

/// The progress text of a run.
fn phase_text(phase: RemovalPhase) -> String {
    match phase {
        RemovalPhase::Starting => t!("cleaning.tools.watermark_templates.phase_starting_status").to_owned(),
        RemovalPhase::Pages { done, total } => tf!("cleaning.tools.watermark_templates.removal_pages_status", done = done, total = total),
    }
}

/// The localized reason a copy was not removed.
pub(super) fn failure_text(failed: &FailedCopy) -> String {
    let page = failed.page_idx + 1;
    match &failed.reason {
        RemovalFailure::PageUnreadable(error) => tf!("cleaning.tools.watermark_templates.removal_fail_page_unreadable_label", page = page, error = error),
        RemovalFailure::PageChanged { .. } => tf!("cleaning.tools.watermark_templates.removal_fail_page_changed_label", page = page, button = t!("cleaning.tools.watermark_templates.detect_button")),
        RemovalFailure::NextPageUnreadable { page_idx, error } => tf!("cleaning.tools.watermark_templates.removal_fail_next_page_unreadable_label", page = page, next = page_idx + 1, error = error),
        RemovalFailure::NextPageWidth { page_idx, .. } => tf!("cleaning.tools.watermark_templates.removal_fail_next_page_width_label", page = page, next = page_idx + 1),
        RemovalFailure::MemoryBudget => tf!("cleaning.tools.watermark_templates.removal_fail_budget_label", page = page, button = t!("cleaning.tools.watermark_templates.removal_apply_button")),
        RemovalFailure::Engine(error) => tf!("cleaning.tools.watermark_templates.removal_fail_engine_label", page = page, error = error),
    }
}

/// The localized reason page `page_idx` was not applied.
pub(super) fn refusal_text(page_idx: usize, refusal: &ApplyRefusal) -> String {
    let page = page_idx + 1;
    match refusal {
        ApplyRefusal::SizeMismatch { .. } | ApplyRefusal::MixedSizes => tf!("cleaning.tools.watermark_templates.removal_refused_size_label", page = page),
        ApplyRefusal::NotLaidOut => tf!("cleaning.tools.watermark_templates.removal_refused_not_laid_out_label", page = page),
        ApplyRefusal::CleanNotLoaded => tf!("cleaning.tools.watermark_templates.removal_refused_clean_not_loaded_label", page = page),
        ApplyRefusal::Write { .. } => tf!("cleaning.tools.watermark_templates.removal_refused_partial_write_label", page = page),
    }
}

/// The class line label.
fn class_text(class: RemovalClass, count: usize) -> String {
    match class {
        RemovalClass::Uniform => tf!("cleaning.tools.watermark_templates.removal_class_uniform_label", count = count),
        RemovalClass::Textured => tf!("cleaning.tools.watermark_templates.removal_class_textured_label", count = count),
        RemovalClass::TexturedCut => tf!("cleaning.tools.watermark_templates.removal_class_cut_label", count = count),
    }
}

/// A small filled square of `colour` (the class's scrollbar colour).
pub(super) fn swatch(ui: &mut egui::Ui, colour: egui::Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(SWATCH_SIDE, SWATCH_SIDE), egui::Sense::hover());
    ui.painter().rect_filled(rect, 1.0, colour);
}

/// Draws the removal section (without the layer editing: brush and parameter editor follow it,
/// drawn by `params.rs`).
pub(super) fn draw(ui: &mut egui::Ui, view: &PanelView<'_>, command: &mut Option<RemovalCommand>) {
    ui.strong(t!("cleaning.tools.watermark_templates.removal_section_title"));
    let has_layers = view.marks.counts().iter().sum::<usize>() > 0;
    match view.state {
        RemovalState::Running(run) => {
            ui.add(egui::ProgressBar::new(run.phase.fraction()).text(phase_text(run.phase)));
            if ui.button(t!("cleaning.tools.watermark_templates.cancel_run_button")).clicked() {
                *command = Some(RemovalCommand::Cancel);
            }
        }
        RemovalState::Failed { error } => {
            ui.colored_label(ms_theme::status::ERROR, error.as_str());
            if ui.button(t!("cleaning.tools.watermark_templates.close_button")).clicked() {
                *command = Some(RemovalCommand::DismissFailure);
            }
        }
        RemovalState::Idle => draw_start(ui, view, has_layers, command),
    }
    if let Some((done, total)) = view.applying {
        ui.label(t!("cleaning.tools.watermark_templates.removal_applying_title"));
        let fraction = super::super::build_job::ratio(done, total);
        ui.add(egui::ProgressBar::new(fraction).text(tf!("cleaning.tools.watermark_templates.removal_pages_status", done = done, total = total)));
    }
    if has_layers {
        draw_layers(ui, view, command);
    }
    draw_failed(ui, view.marks.failed());
    if let Some(notice) = view.notice {
        draw_notice(ui, notice, command);
    }
}

/// The idle part: where to start, or the count of found marks and «Удалить знаки».
fn draw_start(ui: &mut egui::Ui, view: &PanelView<'_>, has_layers: bool, command: &mut Option<RemovalCommand>) {
    if !view.any_detection && !has_layers {
        ui.weak(tf!(
            "cleaning.tools.watermark_templates.removal_no_detections_hint",
            button = t!("cleaning.tools.watermark_templates.detect_button"),
            panel = t!("cleaning.tab.watermark_library_tab"),
        ));
        return;
    }
    ui.label(tp!("cleaning.tools.watermark_templates.removal_found_label", view.found));
    let start = ui.add_enabled(view.start_block.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.removal_start_button")));
    let start = match view.start_block {
        Some(reason) => start.on_disabled_hover_text(reason),
        None => start.on_hover_text(tf!("cleaning.tools.watermark_templates.removal_start_tooltip", button = t!("cleaning.tools.watermark_templates.removal_apply_button"))),
    };
    if start.clicked() {
        *command = Some(RemovalCommand::Start);
    }
}

/// The layers: counts per class with swatches, «Применить в клин», «Отменить удаление», notes.
fn draw_layers(ui: &mut egui::Ui, view: &PanelView<'_>, command: &mut Option<RemovalCommand>) {
    let counts = view.marks.counts();
    for class in RemovalClass::ALL {
        let count = counts[class.index()];
        if count > 0 {
            ui.horizontal(|ui| {
                swatch(ui, class.colour());
                ui.label(class_text(class, count));
            });
        }
    }
    let busy = matches!(view.state, RemovalState::Running(_)) || view.applying.is_some();
    let block = if busy { Some(t!("cleaning.tools.watermark_templates.removal_busy_tooltip")) } else { view.editing_block };
    let apply_block = block.or(view.apply_block);
    ui.horizontal(|ui| {
        let apply = ui.add_enabled(apply_block.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.removal_apply_button")));
        let apply = match apply_block {
            Some(reason) => apply.on_disabled_hover_text(reason),
            None => apply.on_hover_text(t!("cleaning.tools.watermark_templates.removal_apply_tooltip")),
        };
        if apply.clicked() {
            *command = Some(RemovalCommand::Apply);
        }
        let discard = ui.add_enabled(block.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.removal_discard_button")));
        let discard = match block {
            Some(reason) => discard.on_disabled_hover_text(reason),
            None => discard.on_hover_text(t!("cleaning.tools.watermark_templates.removal_discard_tooltip")),
        };
        if discard.clicked() {
            *command = Some(RemovalCommand::Discard);
        }
    });
    if view.marks.pages() > OVERLAY_HISTORY_LIMIT {
        ui.colored_label(ms_theme::status::WARNING, tf!("cleaning.tools.watermark_templates.removal_history_budget_note_label", pages = view.marks.pages(), limit = OVERLAY_HISTORY_LIMIT));
    }
    ui.weak(tf!("cleaning.tools.watermark_templates.removal_memory_note_label", button = t!("cleaning.tools.watermark_templates.removal_apply_button")));
}

/// The copies the last run could not remove, collapsed under a count.
fn draw_failed(ui: &mut egui::Ui, failed: &[FailedCopy]) {
    if failed.is_empty() {
        return;
    }
    egui::CollapsingHeader::new(egui::RichText::new(tp!("cleaning.tools.watermark_templates.removal_failed_title", failed.len())).color(ms_theme::status::WARNING))
        .id_salt("cleaning.tools.watermark_templates.removal_failed_title")
        .show(ui, |ui| {
            for copy in failed {
                ui.label(failure_text(copy));
            }
        });
}

/// The last apply's result.
fn draw_notice(ui: &mut egui::Ui, notice: &ApplyNotice, command: &mut Option<RemovalCommand>) {
    ui.label(tp!("cleaning.tools.watermark_templates.removal_applied_label", notice.applied));
    if !notice.refused.is_empty() {
        ui.colored_label(ms_theme::status::WARNING, tp!("cleaning.tools.watermark_templates.removal_refused_title", notice.refused.len()));
        for (page, refusal) in &notice.refused {
            ui.colored_label(ms_theme::status::WARNING, refusal_text(*page, refusal));
        }
    }
    if notice.kept_whole > 0 {
        ui.colored_label(ms_theme::status::WARNING, tp!("cleaning.tools.watermark_templates.removal_kept_whole_label", notice.kept_whole));
    }
    if notice.stale > 0 {
        ui.colored_label(ms_theme::status::WARNING, tp!("cleaning.tools.watermark_templates.removal_stale_label", notice.stale));
    }
    if notice.split > 0 {
        ui.colored_label(ms_theme::status::ERROR, tp!("cleaning.tools.watermark_templates.removal_split_label", notice.split));
    }
    if ui.small_button(t!("cleaning.tools.watermark_templates.close_button")).clicked() {
        *command = Some(RemovalCommand::DismissNotice);
    }
}
