/*
File: crates/ms-settings-ui/src/models_panel/tree.rs

Purpose:
Draws the rows `rows::rows_for` built: Type -> Model -> Part as collapsing groups with a summary on
the header, a variant as one line of fixed columns. Decides nothing: a click becomes a `PaneAction`
for `mod.rs`.

Key items:
- `draw_rows()`: the tree.
- `TreeColumns`: where the columns lie, the same for every depth.
- `TreeState`: what the tree borrows from the pane (columns, armed delete, token fields, the action).
- `StatusIcon`: the status mark of a row; painted, so it depends on no font of the UI stack.

Notes:
- Ids come from registry ids, never from a label: the tree keeps its open state over a language
  switch.
- A collapsed `CollapsingState` draws no body, so a closed model costs one line.
- Columns are absolute x positions taken once from the tree's rect: an indented `Ui` only shortens
  the name cell, so size, runtime, status and actions stay on one vertical at any depth.
- Each cell is a `Ui::new_child` over a rect of the line already allocated: a child does not move the
  parent's cursor, so the cells of one line cannot push each other.
*/

use std::collections::HashMap;

use egui::collapsing_header::CollapsingState;
use egui::{Align, Color32, CornerRadius, Label, Layout, Painter, Pos2, ProgressBar, Rect, RichText, Sense, Shape, Spinner, Stroke, Ui, UiBuilder, pos2, vec2};
use ms_model_store::display::format_bytes;
use ms_model_store::hf_token_row::{HfTokenAction, HfTokenControl, HfTokenView, draw_hf_token_row, token_save_button_label};
use ms_model_store::jobs::{JobKind, JobTarget};
use ms_sysprobe::hf_token::hf_token_state;
use ms_widgets::{ArmedDeleteButton, ArmedDeleteStep, HfAccessHint};

use super::rows::{DownloadOffer, GroupRow, LeafRow, RowStatus, RowView};

/// The widest the tree gets: on a wide window the buttons stay next to the names.
pub(super) const TREE_MAX_WIDTH: f32 = 960.0;
/// Room for three buttons: "Accept files", "Resume" and "Delete".
const ACTIONS_WIDTH: f32 = 286.0;
/// The status mark.
const STATUS_WIDTH: f32 = 18.0;
/// A size like "1023.9 MB".
const SIZE_WIDTH: f32 = 86.0;
/// The widest runtime list; narrower windows shrink it first.
const RUNTIME_WIDTH: f32 = 190.0;
/// Between two columns.
const COLUMN_GAP: f32 = 10.0;
/// What the name keeps before the runtime column gives way.
const NAME_MIN_WIDTH: f32 = 160.0;
/// Radius of a status mark, in points.
const ICON_RADIUS: f32 = 6.0;
/// Line width of a status mark, in points.
const ICON_STROKE: f32 = 1.5;
/// How strongly a row under the pointer is lit: the hovered fill would hide its buttons at full
/// strength.
const ROW_HOVER_STRENGTH: f32 = 0.35;

/// Where the columns of the tree lie, as absolute x positions. The name column is what is left of
/// the width; it starts at each row's own indent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct TreeColumns {
    left: f32,
    right: f32,
    name_right: f32,
    size_right: f32,
    runtime_left: f32,
    runtime_right: f32,
    status_left: f32,
    actions_left: f32,
}

impl TreeColumns {
    /// The columns of a tree of `width` points starting at `left`. Actions, status and size keep
    /// their width; on a narrow window the runtime column gives way before the name goes under
    /// [`NAME_MIN_WIDTH`], then the name.
    pub(super) fn for_width(left: f32, width: f32) -> Self {
        let right = left + width;
        let actions_left = right - ACTIONS_WIDTH;
        let status_left = actions_left - COLUMN_GAP - STATUS_WIDTH;
        let runtime_right = status_left - COLUMN_GAP;
        let spare = runtime_right - left - SIZE_WIDTH - COLUMN_GAP - NAME_MIN_WIDTH - COLUMN_GAP;
        let runtime_width = spare.clamp(0.0, RUNTIME_WIDTH);
        let runtime_left = runtime_right - runtime_width;
        let size_right = if runtime_width > 0.0 { runtime_left - COLUMN_GAP } else { runtime_right };
        Self { left, right, name_right: size_right - SIZE_WIDTH - COLUMN_GAP, size_right, runtime_left, runtime_right, status_left, actions_left }
    }

    /// Whether the runtime column is gone: the name's tooltip then says it.
    fn runtime_hidden(&self) -> bool {
        self.runtime_right <= self.runtime_left
    }
}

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
    /// Where the columns lie.
    pub(super) columns: TreeColumns,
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
pub(super) fn draw_rows(ui: &mut Ui, rows: &[RowView], state: &mut TreeState<'_>) {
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

/// The cell `left..right` of the line at `top`. A cell the narrow window left no room for is empty.
fn cell(left: f32, right: f32, top: f32, height: f32) -> Rect {
    Rect::from_min_max(pos2(left, top), pos2(right.max(left), top + height))
}

/// A `Ui` over `rect`, which leaves the parent's cursor alone.
fn cell_ui(ui: &mut Ui, salt: &'static str, rect: Rect, layout: Layout) -> Ui {
    ui.new_child(UiBuilder::new().id_salt(salt).max_rect(rect).layout(layout))
}

/// Lights the line at `top` from edge to edge while the pointer is over it, also over its buttons.
/// Paint before the row: everything drawn after sits on top of it.
fn paint_row_hover(ui: &Ui, columns: &TreeColumns, top: f32, height: f32) {
    let rect = cell(columns.left, columns.right, top, height);
    if ui.rect_contains_pointer(rect) {
        ui.painter().rect_filled(rect, CornerRadius::same(2), ui.visuals().widgets.hovered.bg_fill.gamma_multiply(ROW_HOVER_STRENGTH));
    }
}

/// One collapsing group: the title in the name column, the summary ending at the right edge of the
/// size column, and "Accept all" among the actions.
fn draw_group(ui: &mut Ui, group: &GroupRow, state: &mut TreeState<'_>) {
    let columns = state.columns;
    let id = ui.make_persistent_id(("settings.models.group", group.salt.as_str()));
    let height = ui.spacing().interact_size.y;
    let top = ui.cursor().top();
    paint_row_hover(ui, &columns, top, height);
    let mut title_clicked = false;
    let mut header = CollapsingState::load_with_default_open(ui.ctx(), id, group.default_open).show_header(ui, |ui| {
        let left = ui.cursor().left();
        let mut summary_ui = cell_ui(ui, "summary", cell(left, columns.size_right, top, height), Layout::right_to_left(Align::Center));
        let summary_left = summary_ui.weak(summary_text(group)).rect.left();
        let mut title_ui = cell_ui(ui, "title", cell(left, summary_left - COLUMN_GAP, top, height), Layout::left_to_right(Align::Center));
        title_clicked = title_ui.add(Label::new(RichText::new(&group.title).strong()).selectable(false).sense(Sense::click()).truncate()).clicked();
        if !group.adopt_all.is_empty() {
            let mut actions_ui = cell_ui(ui, "actions", cell(columns.actions_left, columns.right, top, height), Layout::right_to_left(Align::Center));
            if actions_ui.button(t!("settings.models.adopt_all_button")).on_hover_text(tf!("settings.models.adopt_all_tooltip", count = group.adopt_all.len())).clicked() {
                *state.action = Some(PaneAction::Start(JobKind::Adopt, JobTarget::Pinned(group.adopt_all.clone())));
            }
        }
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
fn draw_token_row(ui: &mut Ui, group: &GroupRow, state: &mut TreeState<'_>) {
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
fn draw_download(ui: &mut Ui, offer: &DownloadOffer, action: &mut Option<PaneAction>) {
    let mut response = ui.add_enabled(offer.disabled_reason.is_none(), egui::Button::new(&offer.caption));
    if let Some(reason) = &offer.disabled_reason {
        response = response.on_disabled_hover_text(reason.as_str());
    }
    if let Some(tooltip) = offer.hover_text() {
        response = response.on_hover_text(tooltip);
    }
    if response.clicked() {
        *action = Some(PaneAction::Start(JobKind::Download, offer.target.clone()));
    }
}

/// The delete button of a row, with the armed-state recipe of `ArmedDeleteButton`.
fn draw_delete(ui: &mut Ui, row: &LeafRow, target: &JobTarget, state: &mut TreeState<'_>) {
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

/// The mark of a row's status. Shape and colour both differ, so no state rests on colour alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusIcon {
    /// A check mark.
    Installed,
    /// A half-filled circle.
    Partial,
    /// A ring with a dot.
    Unverified,
    /// An arrow up.
    Legacy,
    /// An empty ring.
    Missing,
}

impl StatusIcon {
    /// The mark of `status`; `None` for a running row, which shows a spinner.
    fn of(status: &RowStatus) -> Option<Self> {
        match status {
            RowStatus::Installed => Some(Self::Installed),
            RowStatus::Partial => Some(Self::Partial),
            RowStatus::Unverified => Some(Self::Unverified),
            RowStatus::Legacy => Some(Self::Legacy),
            RowStatus::Missing => Some(Self::Missing),
            RowStatus::Running(..) => None,
        }
    }

    /// Paints the mark around `center`. `weak` is the colour of what asks for no attention.
    fn paint(self, painter: &Painter, center: Pos2, weak: Color32) {
        let at = |x: f32, y: f32| center + vec2(x, y) * ICON_RADIUS;
        match self {
            Self::Installed => {
                painter.line(vec![at(-1.0, 0.1), at(-0.3, 0.8), at(1.0, -0.7)], Stroke::new(2.0, ms_theme::status::SUCCESS));
            }
            Self::Partial => {
                let stroke = Stroke::new(ICON_STROKE, ms_theme::status::WARNING);
                painter.circle_stroke(center, ICON_RADIUS, stroke);
                // The lower half of the disc, a fan of its rim.
                let rim = (0..=12_u8).map(|step| std::f32::consts::PI * f32::from(step) / 12.0).map(|angle| at(angle.cos(), angle.sin())).collect();
                painter.add(Shape::convex_polygon(rim, ms_theme::status::WARNING, Stroke::NONE));
            }
            Self::Unverified => {
                painter.circle_stroke(center, ICON_RADIUS, Stroke::new(ICON_STROKE, ms_theme::status::INFO));
                painter.circle_filled(center, ICON_RADIUS * 0.4, ms_theme::status::INFO);
            }
            Self::Legacy => {
                let stroke = Stroke::new(2.0, ms_theme::status::WARNING);
                painter.line(vec![at(0.0, 1.0), at(0.0, -1.0)], stroke);
                painter.line(vec![at(-0.8, -0.2), at(0.0, -1.0), at(0.8, -0.2)], stroke);
            }
            Self::Missing => {
                painter.circle_stroke(center, ICON_RADIUS, Stroke::new(ICON_STROKE, weak));
            }
        }
    }
}

/// The full status of a row, for the mark's tooltip.
fn status_hover(status: &RowStatus) -> String {
    match status {
        RowStatus::Installed => t!("settings.models.status_installed_label").to_owned(),
        RowStatus::Partial => t!("settings.models.status_partial_label").to_owned(),
        RowStatus::Unverified => tf!("settings.models.status_unverified_tooltip", button = t!("settings.models.adopt_button")),
        RowStatus::Legacy => tf!("settings.models.status_legacy_tooltip", button = t!("settings.models.update_button")),
        RowStatus::Missing => t!("settings.models.status_missing_label").to_owned(),
        RowStatus::Running(_, text) => text.clone(),
    }
}

/// The status column of a row.
fn draw_status(ui: &mut Ui, status: &RowStatus, rect: Rect) {
    let response = ui.interact(rect, ui.id().with("status"), Sense::hover());
    match StatusIcon::of(status) {
        Some(icon) => icon.paint(ui.painter(), rect.center(), ui.visuals().weak_text_color()),
        None => {
            ui.put(rect, Spinner::new().size(ICON_RADIUS * 2.0));
        }
    }
    response.on_hover_text(status_hover(status));
}

/// The buttons of a row, right-aligned in `ui`: the destructive one stays at the far right.
fn draw_actions(ui: &mut Ui, row: &LeafRow, state: &mut TreeState<'_>) {
    if let Some(target) = &row.delete {
        draw_delete(ui, row, target, state);
    }
    if let Some(target) = &row.verify
        && ui.button(t!("settings.models.verify_short_button")).clicked()
    {
        *state.action = Some(PaneAction::Start(JobKind::Verify, target.clone()));
    }
    if let Some(offer) = &row.download {
        draw_download(ui, offer, state.action);
    }
    if let Some(target) = &row.adopt
        && ui.button(t!("settings.models.adopt_button")).clicked()
    {
        *state.action = Some(PaneAction::Start(JobKind::Adopt, target.clone()));
    }
}

/// What the name's tooltip says: the full name, and the runtimes once their column is gone.
fn name_tooltip(row: &LeafRow, columns: &TreeColumns) -> String {
    if columns.runtime_hidden() { format!("{}\n{}", row.full_name, row.runtimes) } else { row.full_name.clone() }
}

/// One variant: a line of columns, then the progress of a running job and an armed delete's
/// warning under it. The arrow's width stays free, so a name lines up with the titles of its
/// sibling groups.
fn draw_leaf(ui: &mut Ui, row: &LeafRow, state: &mut TreeState<'_>) {
    ui.push_id(row.leaf_id.as_str(), |ui| {
        let columns = state.columns;
        let height = ui.spacing().interact_size.y;
        let (line, _response) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let top = line.top();
        paint_row_hover(ui, &columns, top, height);

        let name_left = line.left() + ui.spacing().indent;
        let mut name_ui = cell_ui(ui, "name", cell(name_left, columns.name_right, top, height), Layout::left_to_right(Align::Center));
        if let Some(warning) = &row.code_warning {
            ms_widgets::warning_mark(&mut name_ui, warning);
        }
        name_ui.add(Label::new(&row.name).truncate().show_tooltip_when_elided(false)).on_hover_text(name_tooltip(row, &columns));

        let mut size_ui = cell_ui(ui, "size", cell(columns.size_right - SIZE_WIDTH, columns.size_right, top, height), Layout::right_to_left(Align::Center));
        size_ui.add(Label::new(&row.size).truncate());

        let mut runtime_ui = cell_ui(ui, "runtime", cell(columns.runtime_left, columns.runtime_right, top, height), Layout::left_to_right(Align::Center));
        runtime_ui.add(Label::new(RichText::new(&row.runtimes).small().weak()).truncate());

        draw_status(ui, &row.status, cell(columns.status_left, columns.status_left + STATUS_WIDTH, top, height));

        let mut actions_ui = cell_ui(ui, "actions", cell(columns.actions_left, columns.right, top, height), Layout::right_to_left(Align::Center));
        draw_actions(&mut actions_ui, row, state);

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
pub(super) fn draw_progress(ui: &mut Ui, fraction: Option<f32>, text: &str) {
    match fraction {
        Some(fraction) => {
            ui.add(ProgressBar::new(fraction).text(text));
        }
        None => {
            ui.small(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every depth reads the same absolute positions, and nothing overlaps at the full width.
    #[test]
    fn at_the_full_width_every_column_has_its_room() {
        let columns = TreeColumns::for_width(100.0, TREE_MAX_WIDTH);
        assert_eq!(columns.right, 100.0 + TREE_MAX_WIDTH);
        assert_eq!(columns.runtime_right - columns.runtime_left, RUNTIME_WIDTH);
        assert!(columns.name_right - columns.left > 300.0, "{columns:?}");
        assert!(columns.name_right < columns.size_right - SIZE_WIDTH);
        assert!(columns.size_right < columns.runtime_left);
        assert!(columns.runtime_right < columns.status_left);
        assert!(columns.status_left + STATUS_WIDTH < columns.actions_left);
        assert!(!columns.runtime_hidden());
    }

    #[test]
    fn a_narrow_tree_gives_up_the_runtime_before_the_name() {
        let width = NAME_MIN_WIDTH + SIZE_WIDTH + STATUS_WIDTH + ACTIONS_WIDTH + 3.0 * COLUMN_GAP;
        let columns = TreeColumns::for_width(0.0, width);
        assert!(columns.runtime_hidden(), "{columns:?}");
        assert_eq!(columns.name_right, NAME_MIN_WIDTH);
        assert!(columns.size_right < columns.status_left);

        let some_room = TreeColumns::for_width(0.0, width + 100.0);
        assert!(!some_room.runtime_hidden(), "{some_room:?}");
        assert_eq!(some_room.name_right, NAME_MIN_WIDTH);
    }

    #[test]
    fn a_cell_with_no_room_is_empty_and_keeps_its_place() {
        assert_eq!(cell(50.0, 10.0, 0.0, 20.0).width(), 0.0);
        assert_eq!(cell(50.0, 10.0, 0.0, 20.0).left(), 50.0);
    }

    #[test]
    fn every_state_has_its_own_mark() {
        let marks = [RowStatus::Installed, RowStatus::Partial, RowStatus::Unverified, RowStatus::Legacy, RowStatus::Missing].map(|status| StatusIcon::of(&status));
        assert!(marks.iter().all(Option::is_some));
        for (index, mark) in marks.iter().enumerate() {
            assert!(!marks[index + 1..].contains(mark), "{mark:?} repeats");
        }
        assert_eq!(StatusIcon::of(&RowStatus::Running(None, String::new())), None);
    }
}
