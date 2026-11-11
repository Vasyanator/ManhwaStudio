/*
File: crates/ms-launcher/src/pages/python_deps/view.rs

Purpose:
egui drawing of the Python dependencies tab: the header (status line, Refresh), the
interpreter line and "install / repair all", the last job's outcome, the install console, and
the dependency table (base rows, torch-dependent extras, the read-only PyTorch row).

Main responsibilities:
- `draw`: draw everything from a borrowed `ViewInput` and return the user's click
  (`ViewAction`) for `mod.rs` to act on; no state is changed here.

Notes:
The table is one `egui::Grid` with a stable id inside the settings page's content scroll. The
wrapping status and note columns get explicit minimum widths (a wrapping label in an
auto-sized grid column shrinks to its narrowest word). Every action button is disabled, with
the reason as its hover text, while a scan or any environment job runs.
*/

use egui::{Grid, Layout, RichText, Ui};
use ms_installer::python_deps::{DependencyGroup, DependencyReport, DependencyScanError, EnvJobBusy, EnvJobKind, RepairAvailability, RepairSelection};

use super::row_view::{ActionView, Tone, installed_text, required_text, row_view, scan_error_text, status_text, torch_row_view};
use super::{JobNotice, ScanResult};
use crate::pages::env_maintenance;
use crate::pages::install_console::InstallProgressView;
use crate::pages::settings_page::torch_upgrade_tab_label;
use crate::theme;

/// Minimum width of the wrapping status column.
const STATUS_COLUMN_MIN_WIDTH: f32 = 220.0;
/// Minimum width of the action column (buttons or a wrapping note).
const ACTION_COLUMN_MIN_WIDTH: f32 = 160.0;
/// Id salt of the install console's scroll area.
const CONSOLE_ID: &str = "launcher.settings.python_deps.console";

/// What the user clicked this frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ViewAction {
    /// Scan the environment again.
    Refresh,
    /// Install / repair the selected rows.
    Repair(RepairSelection),
}

/// Everything `draw` shows, borrowed from the tab state for one frame.
pub(super) struct ViewInput<'a> {
    /// The last scan's answer; `None` before the first one finished.
    pub(super) report: Option<&'a ScanResult>,
    /// Why the last scan produced no answer (worker not started or lost).
    pub(super) scan_error: Option<&'a str>,
    pub(super) scanning: bool,
    pub(super) repairing: bool,
    /// Another environment job (not this tab's) holds the environment.
    pub(super) foreign_job: Option<EnvJobKind>,
    pub(super) last_outcome: Option<&'a JobNotice>,
    /// The console of this tab's running or last job.
    pub(super) console: Option<&'a InstallProgressView>,
}

impl ViewInput<'_> {
    /// The localized reason the action buttons are disabled; `None` when they are enabled.
    fn busy_reason(&self) -> Option<String> {
        if self.repairing {
            Some(t!("launcher.settings.python_deps.repairing_status").to_string())
        } else if let Some(running) = self.foreign_job {
            Some(env_maintenance::busy_message(EnvJobBusy { running }))
        } else if self.scanning {
            Some(t!("launcher.settings.python_deps.scanning_status").to_string())
        } else {
            None
        }
    }
}

/// Draws the tab and returns the click to act on, if any.
pub(super) fn draw(ui: &mut Ui, input: &ViewInput<'_>) -> Option<ViewAction> {
    let busy_reason = input.busy_reason();
    let mut action = None;

    ui.add(egui::Label::new(theme::status(t!("launcher.settings.python_deps.intro_label"), theme::TEXT_MUTED)).wrap());
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        if let Some(reason) = &busy_reason {
            ui.spinner();
            ui.add(egui::Label::new(theme::status(reason, theme::TEXT_MUTED)).wrap());
        }
        ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
            let refresh = theme::launcher_button(ui, t!("launcher.common.refresh_button"), egui::vec2(112.0, 34.0), busy_reason.is_none());
            if with_busy_hint(refresh, busy_reason.as_deref()).clicked() {
                action = Some(ViewAction::Refresh);
            }
        });
    });
    ui.add_space(10.0);

    if let Some(outcome) = input.last_outcome {
        ui.add(egui::Label::new(theme::status(&outcome.text, outcome.tone.color())).wrap());
        ui.add_space(8.0);
    }
    if let Some(console) = input.console {
        console.draw(ui, CONSOLE_ID);
        ui.add_space(12.0);
    }
    if let Some(error) = input.scan_error {
        ui.add(egui::Label::new(theme::status(error, theme::STATUS_ERROR)).wrap());
        return action;
    }
    match input.report {
        None => {}
        Some(Err(error)) => {
            let text = scan_error_text(error);
            if *error == DependencyScanError::InstallTypeUnknown {
                theme::notice_banner(ui, "launcher.settings.python_deps.install_type_none_notice_label", ui.available_width(), &text, None);
            } else {
                ui.add(egui::Label::new(theme::status(&text, theme::STATUS_ERROR)).wrap());
            }
        }
        Some(Ok(report)) => {
            if let Some(clicked) = draw_report(ui, report, busy_reason.as_deref()) {
                action = Some(clicked);
            }
        }
    }
    action
}

/// The interpreter line, "install / repair all" and the table of a successful scan.
fn draw_report(ui: &mut Ui, report: &DependencyReport, busy_reason: Option<&str>) -> Option<ViewAction> {
    let mut action = None;
    let enabled = busy_reason.is_none();
    ui.add(
        egui::Label::new(theme::status(
            &tf!("launcher.settings.python_deps.python_label", path = report.python_exe.display(), runner = report.runner_label),
            theme::TEXT_MUTED,
        ))
        .wrap(),
    );
    ui.add_space(8.0);
    let offered = report.rows.iter().filter(|row| row.repair == RepairAvailability::Offered).count();
    ui.horizontal(|ui| {
        let label = tf!("launcher.settings.python_deps.repair_all_button", count = offered);
        let response = theme::launcher_button(ui, &label, egui::vec2(240.0, 34.0), enabled && offered > 0);
        if with_busy_hint(response, busy_reason).clicked() {
            action = Some(ViewAction::Repair(RepairSelection::AllOffered));
        }
        if offered == 0 {
            ui.label(theme::status(t!("launcher.settings.python_deps.nothing_offered_status"), theme::STATUS_SUCCESS));
        }
    });
    ui.add_space(12.0);

    // The PyTorch tab's live label names where the managed rows are handled; the report is
    // never classified for `None`, so the fallback is unreachable in practice.
    let torch_tab = torch_upgrade_tab_label(report.install_type).unwrap_or_default();
    Grid::new("launcher.settings.python_deps.grid").num_columns(5).spacing([16.0, 8.0]).striped(true).show(ui, |ui| {
        for key in [
            t!("launcher.settings.python_deps.col_package_label"),
            t!("launcher.settings.python_deps.col_required_label"),
            t!("launcher.settings.python_deps.col_installed_label"),
            t!("launcher.settings.python_deps.col_status_label"),
            t!("launcher.settings.python_deps.col_action_label"),
        ] {
            ui.label(RichText::new(key).strong());
        }
        ui.end_row();

        for (group, heading) in [
            (DependencyGroup::Base, t!("launcher.settings.python_deps.group_base_label")),
            (DependencyGroup::TorchExtras, t!("launcher.settings.python_deps.group_torch_extras_label")),
        ] {
            let mut rows = report.rows.iter().filter(|row| row.group == group).peekable();
            if rows.peek().is_none() {
                continue;
            }
            ui.label(RichText::new(heading).strong().color(theme::TEXT_MAIN));
            ui.end_row();
            for row in rows {
                let view = row_view(row, enabled);
                let text_color = if view.tone == Tone::Muted { theme::TEXT_FAINT } else { theme::TEXT_MAIN };
                ui.label(RichText::new(&row.package).color(text_color));
                ui.label(RichText::new(required_text(&row.required)).color(text_color));
                ui.label(RichText::new(installed_text(view.installed.as_deref())).color(text_color));
                wrapped_cell(ui, STATUS_COLUMN_MIN_WIDTH, &status_text(&view.status), view.tone);
                match view.action {
                    // No action: a zero-size placeholder keeps the cell, so `end_row` still
                    // closes a five-column row.
                    ActionView::None => {
                        ui.allocate_space(egui::Vec2::ZERO);
                    }
                    ActionView::Install { enabled } | ActionView::Repair { enabled } => {
                        let label = if matches!(view.action, ActionView::Install { .. }) {
                            t!("launcher.settings.python_deps.install_button")
                        } else {
                            t!("launcher.settings.python_deps.repair_button")
                        };
                        let response = theme::launcher_button_small(ui, label, enabled);
                        if with_busy_hint(response, busy_reason).clicked() {
                            action = Some(ViewAction::Repair(RepairSelection::One(row.package.clone())));
                        }
                    }
                    ActionView::ManagedByTorchUpgrade => {
                        let note = tf!("launcher.settings.python_deps.status_managed_by_torch_label", tab = torch_tab);
                        wrapped_cell(ui, ACTION_COLUMN_MIN_WIDTH, &note, Tone::Muted);
                    }
                    ActionView::NeedsTorchFirst => {
                        let note = tf!("launcher.settings.python_deps.status_needs_torch_first_label", tab = torch_tab);
                        wrapped_cell(ui, ACTION_COLUMN_MIN_WIDTH, &note, Tone::Notice);
                    }
                }
                ui.end_row();
            }
        }

        ui.label(RichText::new(t!("launcher.settings.python_deps.group_torch_label")).strong().color(theme::TEXT_MAIN));
        ui.end_row();
        let torch = &report.torch;
        let torch_view = torch_row_view(torch);
        ui.label(t!("launcher.settings.python_deps.torch_row_label"));
        ui.label(required_text(torch.required_torch));
        ui.label(tf!(
            "launcher.settings.python_deps.torch_installed_label",
            torch = installed_text(torch.torch.as_deref()),
            torchvision = installed_text(torch.torchvision.as_deref())
        ));
        wrapped_cell(ui, STATUS_COLUMN_MIN_WIDTH, &torch_view.status, torch_view.tone);
        wrapped_cell(ui, ACTION_COLUMN_MIN_WIDTH, &tf!("launcher.settings.python_deps.torch_managed_label", tab = torch_tab), Tone::Muted);
        ui.end_row();
    });
    action
}

/// Attaches the busy reason as the hover text of a disabled button (no tooltip without one).
fn with_busy_hint(response: egui::Response, busy_reason: Option<&str>) -> egui::Response {
    match busy_reason {
        Some(reason) => response.on_disabled_hover_text(reason),
        None => response,
    }
}

/// A grid cell holding `text` in `tone`, wrapping inside at least `min_width` points.
fn wrapped_cell(ui: &mut Ui, min_width: f32, text: &str, tone: Tone) {
    ui.vertical(|ui| {
        ui.set_min_width(min_width);
        ui.add(egui::Label::new(theme::status(text, tone.color())).wrap());
    });
}
