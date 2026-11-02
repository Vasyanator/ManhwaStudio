/*
File: crates/ms-settings-ui/src/models_panel/tree.rs

Purpose:
Draws the rows `rows::rows_for` built: Type -> Model -> Part as collapsing groups with a summary on
the header, a variant as two lines (name; details and buttons). Decides nothing: a click becomes a
`PaneAction` for `mod.rs`.

Key items:
- `draw_rows()`: the tree.
- `TreeState`: what the tree borrows from the pane (armed delete, token fields, the action).

Notes:
- Ids come from registry ids, never from a label: the tree keeps its open state over a language
  switch.
- A collapsed `CollapsingState` draws no body, so a closed model costs one line.
*/

use std::collections::HashMap;

use egui::collapsing_header::CollapsingState;
use egui::{Align, Label, Layout, ProgressBar, RichText, Sense};
use ms_model_store::display::format_bytes;
use ms_model_store::hf_token_row::{HfTokenAction, HfTokenControl, HfTokenView, draw_hf_token_row, token_save_button_label};
use ms_model_store::jobs::{JobKind, JobTarget};
use ms_sysprobe::hf_token::hf_token_state;
use ms_widgets::{ArmedDeleteButton, ArmedDeleteStep, HfAccessHint};

use super::rows::{DownloadOffer, GroupRow, LeafRow, RowStatus, RowView};

/// What a click asks of the pane.
#[derive(Debug, Clone)]
pub(super) enum PaneAction {
    /// Start a job.
    Start(JobKind, JobTarget),
    /// Cancel the running job with this `seq`.
    Cancel(u64),
}

/// What the tree borrows from the pane for one frame.
pub(super) struct TreeState<'a> {
    /// The row id whose delete button is armed.
    pub(super) delete_armed: &'a mut Option<String>,
    /// The token field of each gated model, by group salt.
    pub(super) tokens: &'a mut HashMap<String, HfTokenControl>,
    /// The one click of this frame.
    pub(super) action: &'a mut Option<PaneAction>,
    /// Set when the Reline row is open: the pane then reads the catalog.
    pub(super) reline_row_open: &'a mut bool,
}

/// Draws `rows` and everything under them.
pub(super) fn draw_rows(ui: &mut egui::Ui, rows: &[RowView], state: &mut TreeState<'_>) {
    for row in rows {
        match row {
            RowView::Group(group) => draw_group(ui, group, state),
            RowView::Leaf(leaf) => draw_leaf(ui, leaf, state),
        }
    }
}

/// The header summary of a group.
fn summary_text(group: &GroupRow) -> String {
    tf!("settings.models.group_summary_label", downloaded = group.downloaded, listed = group.listed, size = format_bytes(group.bytes))
}

/// One collapsing group.
fn draw_group(ui: &mut egui::Ui, group: &GroupRow, state: &mut TreeState<'_>) {
    let id = ui.make_persistent_id(("settings.models.group", group.salt.as_str()));
    let mut title_clicked = false;
    let mut header = CollapsingState::load_with_default_open(ui.ctx(), id, group.default_open).show_header(ui, |ui| {
        title_clicked = ui.add(Label::new(RichText::new(&group.title).strong()).selectable(false).sense(Sense::click())).clicked();
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.weak(summary_text(group));
        });
    });
    if title_clicked {
        let open = header.is_open();
        header.set_open(!open);
    }
    header.body(|ui| {
        *state.reline_row_open |= group.reads_reline_catalog;
        for note in &group.notes {
            ui.small(*note);
        }
        if !group.gated_repos.is_empty() {
            draw_token_row(ui, group, state);
        }
        draw_rows(ui, &group.children, state);
    });
}

/// The Hugging Face token row and access hint of a gated model: once per model, not per quant.
fn draw_token_row(ui: &mut egui::Ui, group: &GroupRow, state: &mut TreeState<'_>) {
    let hint_salt = format!("settings.models.hf_access.{}", group.salt);
    let field_salt = format!("settings.models.hf_token.{}", group.salt);
    let hint = group.gated_repos.iter().fold(HfAccessHint::new(&hint_salt, token_save_button_label()), |hint, repo| hint.repo(&group.title, repo));
    let control = state.tokens.entry(group.salt.clone()).or_default();
    let busy = control.busy();
    let mut action: Option<HfTokenAction> = None;
    let view = HfTokenView { state: hf_token_state(), input: &mut control.input, status: control.status.as_deref(), busy };
    draw_hf_token_row(ui, view, &field_salt, Some(hint), &mut action);
    if let Some(action) = action {
        control.apply(action);
    }
}

/// The download button of a row.
fn draw_download(ui: &mut egui::Ui, offer: &DownloadOffer, action: &mut Option<PaneAction>) {
    let mut response = ui.add_enabled(offer.disabled_reason.is_none(), egui::Button::new(&offer.caption));
    if let Some(reason) = &offer.disabled_reason {
        response = response.on_disabled_hover_text(reason.as_str());
    }
    if let Some(tooltip) = &offer.tooltip {
        response = response.on_hover_text(tooltip.as_str());
    }
    if response.clicked() {
        *action = Some(PaneAction::Start(JobKind::Download, offer.target.clone()));
    }
}

/// The delete button of a row, with the armed-state recipe of `ArmedDeleteButton`.
fn draw_delete(ui: &mut egui::Ui, row: &LeafRow, target: &JobTarget, state: &mut TreeState<'_>) {
    let armed = state.delete_armed.as_deref() == Some(row.leaf_id.as_str());
    let (response, step) = ArmedDeleteButton::new(t!("settings.models.delete_button"), t!("settings.models.delete_confirm_button")).show(ui, armed);
    if let Some(warning) = &row.delete_warning {
        response.on_hover_text(warning.as_str());
    }
    match step {
        ArmedDeleteStep::Confirm => {
            *state.action = Some(PaneAction::Start(JobKind::Delete, target.clone()));
            *state.delete_armed = None;
        }
        ArmedDeleteStep::Arm => *state.delete_armed = Some(row.leaf_id.clone()),
        ArmedDeleteStep::Disarm => *state.delete_armed = None,
        ArmedDeleteStep::Keep => {}
    }
}

/// The status word of a row and its colour; `None` for a running one, which shows its bar.
fn status_label(ui: &egui::Ui, status: &RowStatus) -> Option<(&'static str, egui::Color32)> {
    match status {
        RowStatus::Installed => Some((t!("settings.models.status_installed_label"), ms_theme::status::SUCCESS)),
        RowStatus::Partial => Some((t!("settings.models.status_partial_label"), ms_theme::status::WARNING)),
        RowStatus::Missing => Some((t!("settings.models.status_missing_label"), ui.visuals().weak_text_color())),
        RowStatus::Running(..) => None,
    }
}

/// One variant: the name, then details on the left and the buttons on the right. The details give
/// way (truncated, the full text on hover) when the column is narrow, the buttons never do.
fn draw_leaf(ui: &mut egui::Ui, row: &LeafRow, state: &mut TreeState<'_>) {
    ui.push_id(row.leaf_id.as_str(), |ui| {
        ui.add(Label::new(&row.name).wrap());
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(target) = &row.delete {
                    draw_delete(ui, row, target, state);
                }
                if let Some(target) = &row.verify
                    && ui.button(t!("translation.ocr_model.verify_button")).clicked()
                {
                    *state.action = Some(PaneAction::Start(JobKind::Verify, target.clone()));
                }
                if let Some(offer) = &row.download {
                    draw_download(ui, offer, state.action);
                }
                if let Some((text, color)) = status_label(ui, &row.status) {
                    ui.label(RichText::new(text).small().color(color));
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let details = tf!("settings.models.row_details_label", size = row.size, runtimes = row.runtimes);
                    ui.add(Label::new(RichText::new(details).small()).truncate());
                });
            });
        });
        if let RowStatus::Running(fraction, text) = &row.status {
            draw_progress(ui, *fraction, text);
        }
        if state.delete_armed.as_deref() == Some(row.leaf_id.as_str())
            && let Some(warning) = &row.delete_warning
        {
            ui.colored_label(ms_theme::status::WARNING, warning);
        }
    });
}

/// A progress bar, or the text alone while the fraction is unknown.
pub(super) fn draw_progress(ui: &mut egui::Ui, fraction: Option<f32>, text: &str) {
    match fraction {
        Some(fraction) => {
            ui.add(ProgressBar::new(fraction).text(text));
        }
        None => {
            ui.small(text);
        }
    }
}
