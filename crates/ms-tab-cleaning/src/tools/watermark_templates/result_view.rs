/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/result_view.rs

Purpose:
The session section of the «Библиотека знаков» panel (above the template list) and every
user text of a template session: the «Новый шаблон» entry, the pick list with «Построить»,
the progress of a running build or extension, the result (counts, groups, previews,
warnings, name, «Сохранить») and a failure.

Key functions:
- `draw_session()`: the section body (draw only; buttons raise a `SessionCommand`).
- `build_block_text()`, `pick_error_text()`, `intake_error_text()`, `failure_text()`,
  `warning_text()`, `skip_text()`, `phase_text()`, `save_block()`: the texts and the save
  rule (pure; exhaustive over the engine's enums).

Notes:
Runs inside `CanvasView::draw` (the library panel body): it mutates only the session's own
edit fields (the result name) and raises at most one command per frame, which the tool runs
in its next `draw_overlay_ui`. Swatch colours are the groups' DATA (background colours), not
chrome, so they are not theme tokens.
*/

use eframe::egui;
use ms_watermark::constants::{MAX_FRAME_SIDE, PICKS_MAX, PICKS_MIN};
use ms_watermark::{BuildError, BuildWarning, LibraryWarning, PickBackground, PickError, SearchSetupError, TemplateError};

use super::build_job::{BuildReport, JobFailure, Phase, SkipReason, SkippedPage};
use super::pick_intake::IntakeError;
use super::session::{BuildBlock, Picking, ResultState, SaveTarget, Session, SessionCommand};

/// Largest pick thumbnail in the list, in points.
const THUMB_MAX_POINTS: f32 = 64.0;
/// Largest result preview, in points.
const RESULT_PREVIEW_MAX_POINTS: f32 = 128.0;
/// Side of a group's background swatch, in points.
const SWATCH_POINTS: f32 = 14.0;

/// What the section needs from the tool besides the session.
pub(super) struct SessionView<'a> {
    /// `None` when templates may be built and extended now, else the reason (an image set, or a
    /// detection running).
    pub(super) build_unavailable: Option<&'a str>,
    /// A store job runs or waits: saving is disabled.
    pub(super) store_busy: bool,
    /// The selection gesture hint in the current state (`RegionEditToolBase::selection_hint`).
    pub(super) selection_hint: &'a str,
    /// The command a button raised (at most one per frame).
    pub(super) command: &'a mut Option<SessionCommand>,
}

/// Draws the session section.
pub(super) fn draw_session(ui: &mut egui::Ui, session: &mut Session, view: SessionView<'_>) {
    match session {
        Session::Idle => draw_idle(ui, view),
        Session::Picking(picking) => draw_picking(ui, picking, view),
        Session::Running(running) => {
            let title = match &running.target {
                SaveTarget::New => t!("cleaning.tools.watermark_templates.running_build_title").to_owned(),
                SaveTarget::Existing(target) => tf!("cleaning.tools.watermark_templates.running_extend_title", name = target.name),
            };
            ui.strong(title);
            ui.add(egui::ProgressBar::new(running.phase.fraction()).text(phase_text(running.phase)));
            if ui.button(t!("cleaning.tools.watermark_templates.cancel_run_button")).clicked() {
                *view.command = Some(SessionCommand::CancelRun);
            }
        }
        Session::Result(result) => draw_result(ui, result, view),
        Session::Failed { error, resume } => {
            ui.colored_label(ms_theme::status::ERROR, error.as_str());
            ui.horizontal(|ui| {
                if resume.is_some() && ui.button(t!("cleaning.tools.watermark_templates.back_to_picks_button")).clicked() {
                    *view.command = Some(SessionCommand::BackToPicks);
                }
                if ui.button(t!("cleaning.tools.watermark_templates.close_button")).clicked() {
                    *view.command = Some(SessionCommand::Discard);
                }
            });
        }
    }
}

/// No session: the «Новый шаблон» entry.
fn draw_idle(ui: &mut egui::Ui, view: SessionView<'_>) {
    let button = ui.add_enabled(view.build_unavailable.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.new_template_button")));
    let button = match view.build_unavailable {
        Some(reason) => button.on_disabled_hover_text(reason),
        None => button,
    };
    if button.clicked() {
        *view.command = Some(SessionCommand::NewTemplate);
    }
    ui.small(tf!("cleaning.tools.watermark_templates.new_template_hint", min = PICKS_MIN, max = PICKS_MAX));
}

/// Picking: the hint, the picks, «Построить» and «Отменить».
fn draw_picking(ui: &mut egui::Ui, picking: &Picking, view: SessionView<'_>) {
    ui.strong(t!("cleaning.tools.watermark_templates.picking_title"));
    ui.label(tf!("cleaning.tools.watermark_templates.picking_hint", min = PICKS_MIN, max = PICKS_MAX));
    if picking.accepts_more() {
        ui.small(view.selection_hint);
    }
    if picking.pending_intakes > 0 {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(t!("cleaning.tools.watermark_templates.pick_reading_status"));
        });
    }
    if let Some(notice) = &picking.notice {
        ui.colored_label(ms_theme::status::ERROR, notice.as_str());
    }
    for (index, pick) in picking.picks.iter().enumerate() {
        ui.push_id(("cleaning.tools.watermark_templates.pick_row", index), |ui| {
            ui.horizontal(|ui| {
                if let Some(thumb) = &pick.thumb {
                    ui.add(egui::Image::from_texture(thumb).max_size(egui::Vec2::splat(THUMB_MAX_POINTS)));
                }
                ui.vertical(|ui| {
                    ui.label(tf!("cleaning.tools.watermark_templates.pick_label", index = index + 1, page = pick.page_idx + 1, w = pick.rect.w, h = pick.rect.h));
                    ui.small(side_text(pick.class));
                    if ui.small_button(t!("cleaning.tools.watermark_templates.pick_remove_button")).clicked() {
                        *view.command = Some(SessionCommand::RemovePick(index));
                    }
                });
            });
        });
    }
    let block = picking.build_block();
    ui.horizontal(|ui| {
        // The session-wide reason (a detection runs) first, then the picks' own rule.
        let build = ui.add_enabled(block.is_none() && view.build_unavailable.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.build_button")));
        let build = match (view.build_unavailable, block) {
            (Some(reason), _) => build.on_disabled_hover_text(reason),
            (None, Some(block)) => build.on_disabled_hover_text(build_block_text(block)),
            (None, None) => build,
        };
        if build.clicked() {
            *view.command = Some(SessionCommand::Build);
        }
        if ui.button(t!("cleaning.tools.watermark_templates.cancel_session_button")).clicked() {
            *view.command = Some(SessionCommand::Discard);
        }
    });
    if let Some(block) = block {
        ui.weak(build_block_text(block));
    }
}

/// Whether «Сохранить» is blocked, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SaveBlock {
    /// A save or another store job runs.
    Busy,
    /// A new template needs a name.
    EmptyName,
    /// An extension found no new copy.
    NothingNew,
}

/// The «Сохранить» rule: not while a store job runs; a new template needs a non-blank name;
/// an extension needs at least one accepted copy. `None` = enabled.
pub(super) fn save_block(target: &SaveTarget, name: &str, report: &BuildReport, busy: bool) -> Option<SaveBlock> {
    if busy {
        return Some(SaveBlock::Busy);
    }
    match target {
        SaveTarget::New if name.trim().is_empty() => Some(SaveBlock::EmptyName),
        SaveTarget::Existing(_) if report.accepted() == 0 => Some(SaveBlock::NothingNew),
        SaveTarget::New | SaveTarget::Existing(_) => None,
    }
}

/// The result: what was found, the template, the name and the save.
fn draw_result(ui: &mut egui::Ui, result: &mut ResultState, view: SessionView<'_>) {
    let title = match &result.target {
        SaveTarget::New => t!("cleaning.tools.watermark_templates.result_new_title").to_owned(),
        SaveTarget::Existing(target) => tf!("cleaning.tools.watermark_templates.result_extend_title", name = target.name),
    };
    ui.strong(title);
    ui.horizontal(|ui| {
        for (texture, caption) in [(&result.previews.mark, t!("cleaning.tools.watermark_templates.preview_mark_label")), (&result.previews.alpha, t!("cleaning.tools.watermark_templates.preview_alpha_label"))] {
            if let Some(texture) = texture {
                ui.vertical(|ui| {
                    ui.add(egui::Image::from_texture(texture).max_size(egui::Vec2::splat(RESULT_PREVIEW_MAX_POINTS)));
                    ui.small(caption);
                });
            }
        }
    });
    let report = &result.report;
    ui.label(tf!(
        "cleaning.tools.watermark_templates.result_counts_label",
        accepted = report.accepted(),
        new_groups = report.new_groups,
        duplicate = report.duplicate,
        full = report.full,
        not_flat = report.not_flat
    ));
    if report.pool_dropped > 0 {
        ui.small(tf!("cleaning.tools.watermark_templates.pool_dropped_label", count = report.pool_dropped, limit = report.pool_cap));
    }
    for skipped in &report.skipped {
        ui.colored_label(ms_theme::status::WARNING, skip_text(skipped));
    }
    for group in &report.groups {
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(SWATCH_POINTS), egui::Sense::hover());
            // The group's background colour is data (0..=255 means of page pixels), not chrome.
            // Exact `as`: the value is rounded and clamped to 0..=255 first (a NaN becomes 0).
            let channel = |value: f64| value.round().clamp(0.0, 255.0) as u8;
            ui.painter().rect_filled(rect, 0.0, egui::Color32::from_rgb(channel(group.bg[0]), channel(group.bg[1]), channel(group.bg[2])));
            ui.painter().rect_stroke(rect, 0.0, egui::Stroke::new(1.0, ms_theme::canvas::NEUTRAL_BORDER), egui::StrokeKind::Inside);
            ui.label(tf!("cleaning.tools.watermark_templates.group_row_label", side = side_text(group.side), copies = tp!("cleaning.tools.watermark_templates.copies_count", group.n)));
        });
    }
    for warning in &report.warnings {
        ui.colored_label(ms_theme::status::WARNING, warning_text(*warning));
    }
    if matches!(result.target, SaveTarget::New) {
        ui.add(egui::TextEdit::singleline(&mut result.name).hint_text(t!("cleaning.tools.watermark_templates.rename_hint")).id_salt("cleaning.tools.watermark_templates.result_name"));
    }
    if result.saving {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(t!("cleaning.tools.watermark_templates.saving_status"));
        });
    }
    if let Some(error) = &result.save_error {
        ui.colored_label(ms_theme::status::ERROR, error.as_str());
    }
    let block = save_block(&result.target, &result.name, &result.report, view.store_busy || result.saving);
    ui.horizontal(|ui| {
        let save = ui.add_enabled(block.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.save_button")));
        let save = match block {
            Some(SaveBlock::Busy) => save.on_disabled_hover_text(t!("cleaning.tools.watermark_templates.busy_tooltip")),
            Some(SaveBlock::EmptyName) => save.on_disabled_hover_text(t!("cleaning.tools.watermark_templates.save_name_empty_tooltip")),
            Some(SaveBlock::NothingNew) => save.on_disabled_hover_text(t!("cleaning.tools.watermark_templates.save_nothing_new_tooltip")),
            None => save,
        };
        if save.clicked() {
            *view.command = Some(SessionCommand::Save);
        }
        let discard = ui.add_enabled(!result.saving, egui::Button::new(t!("cleaning.tools.watermark_templates.discard_button")));
        if discard.on_disabled_hover_text(t!("cleaning.tools.watermark_templates.busy_tooltip")).clicked() {
            *view.command = Some(SessionCommand::Discard);
        }
    });
}

/// «светлый фон» / «тёмный фон».
pub(super) fn side_text(side: PickBackground) -> &'static str {
    match side {
        PickBackground::Light => t!("cleaning.tools.watermark_templates.side_light_label"),
        PickBackground::Dark => t!("cleaning.tools.watermark_templates.side_dark_label"),
    }
}

/// Why «Построить» is disabled.
pub(super) fn build_block_text(block: BuildBlock) -> String {
    match block {
        BuildBlock::IntakePending { .. } => t!("cleaning.tools.watermark_templates.build_pending_tooltip").to_owned(),
        BuildBlock::TooFew { have } => tf!("cleaning.tools.watermark_templates.build_too_few_tooltip", min = PICKS_MIN, have = have),
        BuildBlock::TooMany { have } => tf!("cleaning.tools.watermark_templates.build_too_many_tooltip", max = PICKS_MAX, have = have),
        BuildBlock::MissingSide { missing: PickBackground::Light } => t!("cleaning.tools.watermark_templates.build_missing_light_tooltip").to_owned(),
        BuildBlock::MissingSide { missing: PickBackground::Dark } => t!("cleaning.tools.watermark_templates.build_missing_dark_tooltip").to_owned(),
    }
}

/// A pick rule violation.
pub(super) fn pick_error_text(error: PickError) -> String {
    match error {
        PickError::OutsidePage => t!("cleaning.tools.watermark_templates.pick_outside_error").to_owned(),
        PickError::TooSmall { w, h, min } => tf!("cleaning.tools.watermark_templates.pick_too_small_error", w = w, h = h, min = min),
        PickError::TooLarge { w, h, max } => tf!("cleaning.tools.watermark_templates.pick_too_large_error", w = w, h = h, max = max),
    }
}

/// Why a drag gave no pick.
pub(super) fn intake_error_text(error: &IntakeError) -> String {
    match error {
        IntakeError::Decode(err) => tf!("cleaning.tools.watermark_templates.pick_read_error", error = err),
        IntakeError::Unmappable => t!("cleaning.tools.watermark_templates.pick_unmappable_error").to_owned(),
        IntakeError::Pick(err) => pick_error_text(*err),
    }
}

/// Why a build or extension failed.
pub(super) fn failure_text(failure: &JobFailure) -> String {
    let internal = || tf!("cleaning.tools.watermark_templates.fail_internal_error", error = failure);
    match failure {
        JobFailure::PickPageDecode { page_idx, error } => tf!("cleaning.tools.watermark_templates.fail_pick_page_error", page = page_idx + 1, error = error),
        JobFailure::PickPageChanged { page_idx } => tf!("cleaning.tools.watermark_templates.fail_pick_page_changed_error", page = page_idx + 1),
        JobFailure::PageNumber { .. } | JobFailure::Library(_) => internal(),
        JobFailure::Build(error) => match error {
            BuildError::MissingBackgroundSide { .. } => t!("cleaning.tools.watermark_templates.fail_missing_side_error").to_owned(),
            BuildError::Pick { pick, source } => tf!("cleaning.tools.watermark_templates.fail_pick_error", pick = pick + 1, error = pick_error_text(*source)),
            BuildError::NoMarkInReference { reference } => tf!("cleaning.tools.watermark_templates.fail_no_mark_error", pick = reference + 1),
            BuildError::ReferenceCutsMark { reference } => tf!("cleaning.tools.watermark_templates.fail_cuts_mark_error", pick = reference + 1),
            BuildError::PicksDisagree { pick, .. } => tf!("cleaning.tools.watermark_templates.fail_disagree_error", pick = pick + 1),
            BuildError::MarkTrimmedAtEdge { pick } => tf!("cleaning.tools.watermark_templates.fail_edge_error", pick = pick + 1),
            BuildError::FrameTooLarge { .. } => tf!("cleaning.tools.watermark_templates.fail_frame_too_large_error", max = MAX_FRAME_SIDE),
            BuildError::Template(template) => template_failure_text(template, internal),
            BuildError::Search(SearchSetupError::NoOutsideFrame) => t!("cleaning.tools.watermark_templates.fail_no_outside_error").to_owned(),
            // The panel guards the count and the tool cuts the contexts with the engine's own
            // rule, so these are caller bugs.
            BuildError::PickCount { .. } | BuildError::ContextMismatch { .. } | BuildError::Library(_) => internal(),
        },
        JobFailure::Template(template) => template_failure_text(template, internal),
        JobFailure::Search(SearchSetupError::NoOutsideFrame) => t!("cleaning.tools.watermark_templates.fail_no_outside_error").to_owned(),
        JobFailure::Store(error) => tf!("cleaning.tools.watermark_templates.fail_load_error", error = error),
    }
}

/// A template that cannot be computed.
fn template_failure_text(error: &TemplateError, internal: impl FnOnce() -> String) -> String {
    match error {
        TemplateError::InsufficientBackgroundContrast { .. } => t!("cleaning.tools.watermark_templates.fail_contrast_error").to_owned(),
        TemplateError::Empty => internal(),
    }
}

/// A non-blocking concern of the result.
pub(super) fn warning_text(warning: BuildWarning) -> String {
    match warning {
        BuildWarning::PickFitOutlier { pick, .. } => tf!("cleaning.tools.watermark_templates.warning_fit_outlier_label", pick = pick + 1),
        BuildWarning::PickBackgroundNoisy { pick, .. } => tf!("cleaning.tools.watermark_templates.warning_background_noisy_label", pick = pick + 1),
        BuildWarning::Library(LibraryWarning::SingleCopyBackgroundSide { side: PickBackground::Light }) => t!("cleaning.tools.watermark_templates.warning_single_copy_light_label").to_owned(),
        BuildWarning::Library(LibraryWarning::SingleCopyBackgroundSide { side: PickBackground::Dark }) => t!("cleaning.tools.watermark_templates.warning_single_copy_dark_label").to_owned(),
    }
}

/// A skipped page.
pub(super) fn skip_text(skipped: &SkippedPage) -> String {
    let page = skipped.page_idx + 1;
    match &skipped.reason {
        SkipReason::Decode(error) => tf!("cleaning.tools.watermark_templates.skip_decode_label", page = page, error = error),
        SkipReason::PageNumber => tf!("cleaning.tools.watermark_templates.skip_page_number_label", page = page),
        SkipReason::PrefilterIneffective { survivors, .. } => tf!("cleaning.tools.watermark_templates.skip_prefilter_label", page = page, survivors = survivors),
        SkipReason::PageTooWide { width } => tf!("cleaning.tools.watermark_templates.skip_too_wide_label", page = page, width = width),
        SkipReason::OutOfMemory { bytes } => tf!("cleaning.tools.watermark_templates.skip_out_of_memory_label", page = page, mib = bytes.div_ceil(1024 * 1024)),
    }
}

/// The progress bar text of a phase.
pub(super) fn phase_text(phase: Phase) -> String {
    match phase {
        Phase::Starting => t!("cleaning.tools.watermark_templates.phase_starting_status").to_owned(),
        Phase::Picks { done, total } => tf!("cleaning.tools.watermark_templates.phase_picks_status", done = done, total = total),
        Phase::Loading => t!("cleaning.tools.watermark_templates.phase_loading_status").to_owned(),
        Phase::Scan { done, total } => tf!("cleaning.tools.watermark_templates.phase_scan_status", done = done, total = total),
        Phase::Finishing => t!("cleaning.tools.watermark_templates.phase_finishing_status").to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::session::ExtendTarget;
    use ms_watermark::TemplateId;

    #[test]
    fn save_needs_a_name_for_a_new_template_and_news_for_an_extension() {
        let empty = BuildReport::default();
        let found = BuildReport { merged: 1, ..BuildReport::default() };
        assert_eq!(save_block(&SaveTarget::New, "  ", &found, false), Some(SaveBlock::EmptyName));
        assert_eq!(save_block(&SaveTarget::New, "mark", &empty, false), None, "a new template saves its picks");
        assert_eq!(save_block(&SaveTarget::New, "mark", &found, true), Some(SaveBlock::Busy));
        let existing = SaveTarget::Existing(ExtendTarget { id: TemplateId::parse("0123456789abcdef0123456789abcdef").expect("a valid id"), revision: 1, name: "m".to_owned() });
        assert_eq!(save_block(&existing, "", &empty, false), Some(SaveBlock::NothingNew));
        assert_eq!(save_block(&existing, "", &found, false), None);
    }
}
