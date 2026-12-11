/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/panel.rs

Purpose:
The template list of the «Библиотека знаков» dock panel while «Водяные знаки» is active (under
the session section, `result_view.rs`): previews, names, copy counts and the per-side group
summary, inline rename, the two-click delete, «Дополнить из этой главы», «Найти в главе» and
the template's stored detection result (with «Очистить результаты»); results of templates no
longer listed follow the list. A template with unapplied removal layers cannot be searched again
or have its result cleared (the layers address its copies). Damaged folders are listed with their error and can only be
deleted.

Key structures:
- `PanelState`: rows, the inline rename and delete arm, the error line and the request the
  panel raised for the tool.
- `PanelRow`: one listed folder as the panel shows it.
- `SideTotals`: groups and copies per background side.

Key functions:
- `draw_panel()`: the panel body.
- `row_actions()`: which actions a row offers (pure).
- `side_totals()`, `group_summary_text()`: the summary line (pure).

Notes:
Draw only: the panel runs inside `CanvasView::draw` and never starts a job; a button stores a
`StoreRequest` in `PanelState::pending` (or a `SessionCommand` in `session_command`, a
`DetectCommand` in `detect_command`), which the
tool starts in its next `draw_overlay_ui` (`CleaningTool::draw_library_panel` contract). Every
store action is disabled while a job runs or a request is pending.
*/

use std::collections::HashSet;

use eframe::egui;
use ms_watermark::{GroupSummary, PickBackground, TemplateId, TemplateSummary};
use ms_widgets::{ArmedDeleteButton, ArmedDeleteStep, warning_mark};

use super::detection::{self, DetectCommand, RunView};
use super::session::{ExtendTarget, SessionCommand};
use super::store_jobs::StoreRequest;

/// Largest preview size in the list, in points.
const PREVIEW_MAX_POINTS: f32 = 96.0;

/// One listed folder as the panel shows it.
pub(super) enum PanelRow {
    /// A readable template and its preview texture (`None`: no readable preview).
    Template { summary: TemplateSummary, texture: Option<egui::TextureHandle> },
    /// A damaged folder (`id` is `None` only for a folder name that is not an id).
    Broken { folder: String, id: Option<TemplateId>, error_text: String },
}

/// The actions a row offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RowActions {
    pub(super) rename: bool,
    pub(super) delete: bool,
}

/// What a row offers: a template can be renamed and deleted; a damaged folder only deleted
/// (store contract: `delete` is the one operation that touches it), and only when its name is
/// an id.
pub(super) fn row_actions(row: &PanelRow) -> RowActions {
    match row {
        PanelRow::Template { .. } => RowActions { rename: true, delete: true },
        PanelRow::Broken { id, .. } => RowActions { rename: false, delete: id.is_some() },
    }
}

/// The inline rename in progress.
#[derive(Debug)]
pub(super) struct RenameEdit {
    pub(super) id: TemplateId,
    /// The revision the row showed when the edit opened (the store's optimistic check).
    pub(super) expected_revision: u64,
    pub(super) buffer: String,
}

/// The panel's state, owned by the tool.
#[derive(Default)]
pub(super) struct PanelState {
    pub(super) rows: Vec<PanelRow>,
    /// Whether a listing has arrived at least once (an empty list before it is not "empty").
    pub(super) listed: bool,
    /// The last failure, as user text (cleared by the next successful job).
    pub(super) error: Option<String>,
    pub(super) rename: Option<RenameEdit>,
    /// The template whose delete button is armed.
    pub(super) armed_delete: Option<TemplateId>,
    /// The request a button raised this frame, started by the tool's next `draw_overlay_ui`.
    pub(super) pending: Option<StoreRequest>,
    /// The session command a button raised this frame (session section or «Дополнить»).
    pub(super) session_command: Option<SessionCommand>,
    /// The detection command a button raised this frame («Найти в главе», its block, a result).
    pub(super) detect_command: Option<DetectCommand>,
}

/// What the list needs to know about detection this frame.
pub(super) struct DetectView<'a> {
    /// Why «Найти в главе» is disabled on every row (`None` = enabled).
    pub(super) unavailable: Option<&'a str>,
    /// The template a run is searching for (its rename and delete are disabled).
    pub(super) running: Option<&'a TemplateId>,
    /// The stored runs.
    pub(super) runs: &'a [RunView],
    /// Templates with unapplied removal layers: their «Найти в главе» and «Очистить результаты»
    /// are disabled (either would orphan the layers' copies).
    pub(super) removal_locked: &'a HashSet<TemplateId>,
    /// Why every «Очистить результаты» is disabled now: a removal run or apply is in progress (it
    /// works from the records). `None` = not blocked.
    pub(super) clear_unavailable: Option<&'a str>,
}

impl DetectView<'_> {
    /// Why «Найти в главе» of template `id` is disabled because of its removal layers (`None` =
    /// not locked).
    fn removal_block(&self, id: &TemplateId) -> Option<&'static str> {
        self.removal_locked.contains(id).then(|| t!("cleaning.tools.watermark_templates.removal_locked_tooltip"))
    }

    /// Why «Очистить результаты» of template `id` is disabled: a removal in progress, or its
    /// removal layers.
    fn clear_block(&self, id: &TemplateId) -> Option<&str> {
        self.clear_unavailable.or_else(|| self.removal_block(id))
    }
}

impl PanelState {
    /// Drops the transient UI state (inline rename, delete arm) — on tool deactivation.
    pub(super) fn reset_transient(&mut self) {
        self.rename = None;
        self.armed_delete = None;
    }
}

/// Groups and copies per background side of one template.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct SideTotals {
    pub(super) light_groups: usize,
    pub(super) light_copies: u64,
    pub(super) dark_groups: usize,
    pub(super) dark_copies: u64,
}

impl SideTotals {
    /// Whether one side holds at most one copy: the fit there rests on a single sample, so the
    /// row warns and asks for more copies.
    pub(super) fn needs_more_copies(&self) -> bool {
        self.light_copies <= 1 || self.dark_copies <= 1
    }
}

/// Sums the groups of a template per background side (`GroupSummary::side`, the engine's one
/// light / dark rule).
pub(super) fn side_totals(groups: &[GroupSummary]) -> SideTotals {
    groups.iter().fold(SideTotals::default(), |mut totals, group| {
        match group.side {
            PickBackground::Light => {
                totals.light_groups += 1;
                totals.light_copies += u64::from(group.n);
            }
            PickBackground::Dark => {
                totals.dark_groups += 1;
                totals.dark_copies += u64::from(group.n);
            }
        }
        totals
    })
}

/// The summary line, e.g. «светлые: 1 группа / 8 копий · тёмные: 1 группа / 1 копия».
pub(super) fn group_summary_text(totals: &SideTotals) -> String {
    let side = |groups: usize, copies: u64| {
        tf!(
            "cleaning.tools.watermark_templates.side_counts_label",
            groups = tp!("cleaning.tools.watermark_templates.groups_count", groups),
            copies = tp!("cleaning.tools.watermark_templates.copies_count", copies),
        )
    };
    tf!(
        "cleaning.tools.watermark_templates.group_summary_label",
        light = side(totals.light_groups, totals.light_copies),
        dark = side(totals.dark_groups, totals.dark_copies),
    )
}

/// Whether `buffer` may replace `current` as a name: not blank and actually different. The
/// store's own rule (length, control characters) is checked by the store; its refusal is shown
/// as the panel error.
fn rename_is_valid(buffer: &str, current: &str) -> bool {
    let trimmed = buffer.trim();
    !trimmed.is_empty() && trimmed != current
}

/// Draws the template list. `busy`: a job runs, so every store action is disabled.
/// `extend_unavailable`: why «Дополнить из этой главы» is disabled (`None` = enabled).
/// `in_use`: the template an extension session is working on; its rename and delete are
/// disabled (they would make the session's save a revision conflict or a vanished template).
/// `detect`: the detection facts (the searched template is locked the same way).
pub(super) fn draw_panel(ui: &mut egui::Ui, state: &mut PanelState, busy: bool, extend_unavailable: Option<&str>, in_use: Option<&TemplateId>, detect: &DetectView<'_>) {
    let busy = busy || state.pending.is_some();
    if busy {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(t!("cleaning.tools.watermark_templates.loading_status"));
        });
    }
    if let Some(error) = &state.error {
        ui.colored_label(ms_theme::status::ERROR, error.as_str());
    }
    if state.listed && state.rows.is_empty() {
        ui.weak(t!("cleaning.tools.watermark_templates.empty_label"));
    }
    let PanelState { rows, listed, rename, armed_delete, pending, session_command, detect_command, .. } = state;
    let mut edits = RowEdits { busy, extend_unavailable, in_use, detect, rename, armed_delete, pending, session_command, detect_command };
    for row in rows.iter() {
        let actions = row_actions(row);
        egui::Frame::group(ui.style()).show(ui, |ui| match row {
            PanelRow::Template { summary, texture } => {
                ui.push_id(("cleaning.tools.watermark_templates.row", summary.id.as_str()), |ui| {
                    draw_template_row(ui, summary, texture.as_ref(), actions, &mut edits);
                });
            }
            PanelRow::Broken { folder, id, error_text } => {
                ui.push_id(("cleaning.tools.watermark_templates.broken_row", folder.as_str()), |ui| {
                    ui.label(tf!("cleaning.tools.watermark_templates.broken_label", folder = folder, error = error_text));
                    if let Some(id) = id.as_ref().filter(|_| actions.delete) {
                        draw_delete_button(ui, id, &mut edits);
                    }
                });
            }
        });
    }
    // Results whose template is no longer listed (deleted since the run). Before the first
    // listing nothing is known to be gone.
    if *listed {
        for run in detect.runs.iter().filter(|run| !is_listed(rows, &run.id)) {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.push_id(("cleaning.tools.watermark_templates.orphan_run", run.id.as_str()), |ui| {
                    ui.strong(tf!("cleaning.tools.watermark_templates.detect_orphan_label", name = run.name));
                    detection::draw_run_summary(ui, run, None, detect.clear_block(&run.id), edits.detect_command);
                });
            });
        }
    }
}

/// Whether template `id` is listed as a readable template.
fn is_listed(rows: &[PanelRow], id: &TemplateId) -> bool {
    rows.iter().any(|row| matches!(row, PanelRow::Template { summary, .. } if &summary.id == id))
}

/// The parts of `PanelState` a row may change, borrowed apart from the rows being iterated.
struct RowEdits<'a> {
    /// A job runs or a request is pending: every store action is disabled.
    busy: bool,
    /// Why «Дополнить из этой главы» is disabled (`None` = enabled).
    extend_unavailable: Option<&'a str>,
    /// The template an extension session works on (its rename and delete are disabled).
    in_use: Option<&'a TemplateId>,
    detect: &'a DetectView<'a>,
    rename: &'a mut Option<RenameEdit>,
    armed_delete: &'a mut Option<TemplateId>,
    pending: &'a mut Option<StoreRequest>,
    session_command: &'a mut Option<SessionCommand>,
    detect_command: &'a mut Option<DetectCommand>,
}

/// Why a store action on template `id` is disabled now (`None` = enabled): an extension
/// session works on it, a detection searches for it, or a store job runs.
pub(super) fn row_block(id: &TemplateId, busy: bool, in_use: Option<&TemplateId>, detecting: Option<&TemplateId>) -> Option<&'static str> {
    if in_use == Some(id) {
        Some(t!("cleaning.tools.watermark_templates.template_in_use_tooltip"))
    } else if detecting == Some(id) {
        Some(t!("cleaning.tools.watermark_templates.template_detecting_tooltip"))
    } else if busy {
        Some(t!("cleaning.tools.watermark_templates.busy_tooltip"))
    } else {
        None
    }
}

/// One readable template: preview, name, counts, summary and its actions.
fn draw_template_row(ui: &mut egui::Ui, summary: &TemplateSummary, texture: Option<&egui::TextureHandle>, actions: RowActions, edits: &mut RowEdits<'_>) {
    let blocked = row_block(&summary.id, edits.busy, edits.in_use, edits.detect.running);
    ui.horizontal(|ui| {
        match texture {
            Some(texture) => {
                ui.add(egui::Image::from_texture(texture).max_size(egui::Vec2::splat(PREVIEW_MAX_POINTS)));
            }
            None => {
                ui.weak(t!("cleaning.tools.watermark_templates.no_preview_label"));
            }
        }
        ui.vertical(|ui| {
            ui.strong(summary.name.as_str());
            ui.label(tp!("cleaning.tools.watermark_templates.copies_count", summary.copies));
            let totals = side_totals(&summary.groups);
            ui.horizontal_wrapped(|ui| {
                ui.label(group_summary_text(&totals));
                if totals.needs_more_copies() {
                    warning_mark(ui, t!("cleaning.tools.watermark_templates.weak_side_tooltip"));
                }
            });
            match edits.rename.as_mut().filter(|edit| edit.id == summary.id) {
                Some(edit) => {
                    ui.add(
                        egui::TextEdit::singleline(&mut edit.buffer)
                            .hint_text(t!("cleaning.tools.watermark_templates.rename_hint"))
                            .id_salt(("cleaning.tools.watermark_templates.rename", summary.id.as_str())),
                    );
                    let mut close = false;
                    ui.horizontal(|ui| {
                        let valid = rename_is_valid(&edit.buffer, &summary.name);
                        let reason = blocked.unwrap_or(t!("cleaning.tools.watermark_templates.rename_invalid_tooltip"));
                        let save = ui
                            .add_enabled(valid && blocked.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.rename_save_button")))
                            .on_disabled_hover_text(reason);
                        if save.clicked() {
                            *edits.pending = Some(StoreRequest::Rename { id: edit.id.clone(), expected_revision: edit.expected_revision, name: edit.buffer.trim().to_owned() });
                            close = true;
                        }
                        if ui.button(t!("cleaning.tools.watermark_templates.rename_cancel_button")).clicked() {
                            close = true;
                        }
                    });
                    if close {
                        *edits.rename = None;
                    }
                }
                None => {
                    ui.horizontal(|ui| {
                        if actions.rename {
                            let button = ui
                                .add_enabled(blocked.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.rename_button")))
                                .on_disabled_hover_text(blocked.unwrap_or_default());
                            if button.clicked() {
                                *edits.rename = Some(RenameEdit { id: summary.id.clone(), expected_revision: summary.revision, buffer: summary.name.clone() });
                            }
                        }
                        if actions.delete {
                            draw_delete_button(ui, &summary.id, edits);
                        }
                    });
                    let extend = ui.add_enabled(edits.extend_unavailable.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.extend_button")));
                    let extend = match edits.extend_unavailable {
                        Some(reason) => extend.on_disabled_hover_text(reason),
                        None => extend.on_hover_text(tf!("cleaning.tools.watermark_templates.extend_button_tooltip", button = t!("cleaning.tools.watermark_templates.save_button"))),
                    };
                    if extend.clicked() {
                        *edits.session_command = Some(SessionCommand::Extend(ExtendTarget { id: summary.id.clone(), revision: summary.revision, name: summary.name.clone() }));
                    }
                    let detect_block = edits.detect.unavailable.or_else(|| edits.detect.removal_block(&summary.id));
                    let detect = ui.add_enabled(detect_block.is_none(), egui::Button::new(t!("cleaning.tools.watermark_templates.detect_button")));
                    let detect = match detect_block {
                        Some(reason) => detect.on_disabled_hover_text(reason),
                        None => detect.on_hover_text(t!("cleaning.tools.watermark_templates.detect_button_tooltip")),
                    };
                    if detect.clicked() {
                        *edits.detect_command = Some(DetectCommand::Start { id: summary.id.clone(), name: summary.name.clone() });
                    }
                }
            }
            if let Some(run) = edits.detect.runs.iter().find(|run| run.id == summary.id) {
                detection::draw_run_summary(ui, run, Some(summary.revision), edits.detect.clear_block(&summary.id), edits.detect_command);
            }
        });
    });
}

/// The two-click delete of one folder; a confirm raises a `Delete` request.
fn draw_delete_button(ui: &mut egui::Ui, id: &TemplateId, edits: &mut RowEdits<'_>) {
    let armed = edits.armed_delete.as_ref() == Some(id);
    let blocked = row_block(id, edits.busy, edits.in_use, edits.detect.running);
    let (response, step) = ArmedDeleteButton::new(t!("cleaning.tools.watermark_templates.delete_button"), t!("cleaning.tools.watermark_templates.delete_confirm_button"))
        .idle_fill(ms_theme::status::DESTRUCTIVE_IDLE_FILL)
        .enabled(blocked.is_none())
        .show(ui, armed);
    response.on_disabled_hover_text(blocked.unwrap_or_default());
    match step {
        ArmedDeleteStep::Confirm => {
            *edits.armed_delete = None;
            *edits.pending = Some(StoreRequest::Delete { id: id.clone() });
        }
        ArmedDeleteStep::Arm => *edits.armed_delete = Some(id.clone()),
        ArmedDeleteStep::Disarm => *edits.armed_delete = None,
        ArmedDeleteStep::Keep => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_watermark::Frame;

    fn group(side: PickBackground, n: u32) -> GroupSummary {
        let bg = match side {
            PickBackground::Light => [240.0; 3],
            PickBackground::Dark => [20.0; 3],
        };
        GroupSummary { bg, n, side }
    }

    /// Serialized on the process-global locale lock with the English catalog installed.
    fn locale_guard() -> std::sync::MutexGuard<'static, ()> {
        let guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let tag = ms_i18n::LocaleTag::parse("en").expect("the `en` tag parses");
        ms_i18n::set_locale(&tag).expect("the embedded English catalog installs");
        guard
    }

    #[test]
    fn side_totals_count_groups_and_copies_per_side() {
        let totals = side_totals(&[group(PickBackground::Light, 5), group(PickBackground::Dark, 1), group(PickBackground::Light, 3)]);
        assert_eq!(totals, SideTotals { light_groups: 2, light_copies: 8, dark_groups: 1, dark_copies: 1 });
        assert!(totals.needs_more_copies(), "one dark copy warns");
        assert!(!side_totals(&[group(PickBackground::Light, 2), group(PickBackground::Dark, 2)]).needs_more_copies());
        assert!(side_totals(&[group(PickBackground::Light, 4)]).needs_more_copies(), "a missing side warns too");
    }

    #[test]
    fn the_group_summary_names_both_sides_with_plurals() {
        let _guard = locale_guard();
        let text = group_summary_text(&SideTotals { light_groups: 1, light_copies: 8, dark_groups: 2, dark_copies: 1 });
        assert_eq!(text, "light: 1 group / 8 copies · dark: 2 groups / 1 copy");
    }

    #[test]
    fn a_broken_row_offers_delete_only() {
        let id = TemplateId::parse("0123456789abcdef0123456789abcdef").expect("a valid id");
        let broken = PanelRow::Broken { folder: id.as_str().to_owned(), id: Some(id.clone()), error_text: "damaged".to_owned() };
        assert_eq!(row_actions(&broken), RowActions { rename: false, delete: true });
        let unnamed = PanelRow::Broken { folder: "x".to_owned(), id: None, error_text: "damaged".to_owned() };
        assert_eq!(row_actions(&unnamed), RowActions { rename: false, delete: false });
        let summary = TemplateSummary {
            id,
            name: "n".to_owned(),
            revision: 1,
            frame: Frame { w: 4, h: 4 },
            copies: 2,
            groups: vec![group(PickBackground::Light, 1), group(PickBackground::Dark, 1)],
            preview_mark: None,
            preview_alpha: None,
            stale_files: Vec::new(),
        };
        assert_eq!(row_actions(&PanelRow::Template { summary, texture: None }), RowActions { rename: true, delete: true });
    }

    #[test]
    fn the_template_under_extension_cannot_be_renamed_or_deleted() {
        let _guard = locale_guard();
        let id = TemplateId::parse("0123456789abcdef0123456789abcdef").expect("a valid id");
        let other = TemplateId::parse("fedcba9876543210fedcba9876543210").expect("a valid id");
        assert_eq!(row_block(&id, false, Some(&id), None), Some(t!("cleaning.tools.watermark_templates.template_in_use_tooltip")));
        assert_eq!(row_block(&id, true, Some(&id), None), Some(t!("cleaning.tools.watermark_templates.template_in_use_tooltip")), "the reason names the session first");
        assert_eq!(row_block(&other, false, Some(&id), None), None);
        assert_eq!(row_block(&other, true, None, None), Some(t!("cleaning.tools.watermark_templates.busy_tooltip")));
    }

    #[test]
    fn the_template_under_detection_cannot_be_renamed_or_deleted() {
        let _guard = locale_guard();
        let id = TemplateId::parse("0123456789abcdef0123456789abcdef").expect("a valid id");
        let other = TemplateId::parse("fedcba9876543210fedcba9876543210").expect("a valid id");
        assert_eq!(row_block(&id, false, None, Some(&id)), Some(t!("cleaning.tools.watermark_templates.template_detecting_tooltip")));
        assert_eq!(row_block(&id, true, None, Some(&id)), Some(t!("cleaning.tools.watermark_templates.template_detecting_tooltip")));
        assert_eq!(row_block(&other, false, None, Some(&id)), None);
    }

    #[test]
    fn a_rename_needs_a_new_non_blank_name() {
        assert!(!rename_is_valid("  ", "a"));
        assert!(!rename_is_valid(" a ", "a"));
        assert!(rename_is_valid("b", "a"));
    }
}
