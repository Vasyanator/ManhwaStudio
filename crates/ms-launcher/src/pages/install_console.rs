/*
File: crates/ms-launcher/src/pages/install_console.rs

Purpose:
The launcher's install progress view: the stage and overall progress bars with their labels and
the scrolling console of installer output, fed by `ms_installer::install::InstallEvent`s. Shared
by every settings tab that runs an installer worker (the PyTorch upgrade, the Python
dependencies repair).

Main responsibilities:
- `InstallProgressView::apply`: fold the progress events (`Step`, `ConsoleLine`, `Progress`)
  into the view and hand every other event back to the caller, whose state machine owns them;
- `InstallProgressView::draw`: draw it.

Notes:
State only; no worker, no channel. The console keeps at most `CONSOLE_MAX_LINES` lines, dropping
the oldest `CONSOLE_DRAIN_LINES` at once when it overflows (one shift per batch, not per line).
Native only (the installer is compiled out on web).
*/

use egui::{Color32, CornerRadius, Frame, ScrollArea, Stroke, Ui};
use ms_installer::install::InstallEvent;

use crate::theme;

/// The console's line cap; above it the oldest [`CONSOLE_DRAIN_LINES`] are dropped.
const CONSOLE_MAX_LINES: usize = 2000;
/// How many of the oldest lines one overflow drops.
const CONSOLE_DRAIN_LINES: usize = 200;

/// Progress bars, their labels and the console of one installer run. Fractions are kept in
/// `0.0..=1.0` whatever the worker sends.
#[derive(Debug, Default)]
pub(crate) struct InstallProgressView {
    stage_progress: f32,
    stage_label: String,
    overall_progress: f32,
    overall_label: String,
    console_lines: Vec<String>,
}

impl InstallProgressView {
    /// A fresh view at zero progress with the given labels and an empty console.
    pub(crate) fn new(stage_label: impl Into<String>, overall_label: impl Into<String>) -> Self {
        Self { stage_label: stage_label.into(), overall_label: overall_label.into(), ..Self::default() }
    }

    /// Folds a progress event into the view. Returns the event back when it is not a progress
    /// event (`TorchPreflightReady`, `Finished`): the caller's state machine decides on those.
    pub(crate) fn apply(&mut self, event: InstallEvent) -> Option<InstallEvent> {
        match event {
            InstallEvent::Step(text) => self.stage_label = text,
            InstallEvent::ConsoleLine(line) => self.push_line(line),
            InstallEvent::Progress { stage_value, stage_label, overall_value, overall_label } => {
                self.stage_progress = stage_value.clamp(0.0, 1.0);
                self.stage_label = stage_label;
                self.overall_progress = overall_value.clamp(0.0, 1.0);
                self.overall_label = overall_label;
            }
            other @ (InstallEvent::TorchPreflightReady(_) | InstallEvent::Finished(_)) => return Some(other),
        }
        None
    }

    /// Appends one console line, enforcing the line cap.
    pub(crate) fn push_line(&mut self, line: String) {
        self.console_lines.push(line);
        if self.console_lines.len() > CONSOLE_MAX_LINES {
            self.console_lines.drain(0..CONSOLE_DRAIN_LINES);
        }
    }

    /// Replaces the overall label (e.g. with a preflight's summary).
    pub(crate) fn set_overall_label(&mut self, label: String) {
        self.overall_label = label;
    }

    /// Fills both bars: the run finished successfully.
    pub(crate) fn complete(&mut self) {
        self.stage_progress = 1.0;
        self.overall_progress = 1.0;
    }

    /// Draws the stage line and bar, the overall line and bar, and the console. `id_salt` keeps
    /// the console's scroll state apart from other consoles of the page.
    pub(crate) fn draw(&self, ui: &mut Ui, id_salt: &str) {
        ui.label(theme::status(&tf!("launcher.settings.torch_stage_status", arg = self.stage_label), theme::TEXT_MUTED));
        ui.add(egui::ProgressBar::new(self.stage_progress).show_percentage());
        ui.label(theme::status(&self.overall_label, theme::TEXT_MUTED));
        ui.add(egui::ProgressBar::new(self.overall_progress).show_percentage());
        ui.add_space(10.0);
        Frame::new()
            .fill(Color32::from_rgba_premultiplied(8, 8, 10, 190))
            .stroke(Stroke::new(1.0, theme::BUTTON_STROKE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_min_height(220.0);
                ScrollArea::vertical().id_salt(id_salt).stick_to_bottom(true).max_height(260.0).show(ui, |ui| {
                    for line in &self.console_lines {
                        ui.monospace(line);
                    }
                });
            });
    }
}

#[cfg(test)]
mod tests {
    use super::{CONSOLE_DRAIN_LINES, CONSOLE_MAX_LINES, InstallProgressView};
    use ms_installer::install::InstallEvent;

    #[test]
    fn the_console_drops_its_oldest_lines_past_the_cap() {
        let mut view = InstallProgressView::default();
        for index in 0..=CONSOLE_MAX_LINES {
            assert!(view.apply(InstallEvent::ConsoleLine(format!("line {index}"))).is_none());
        }
        assert_eq!(view.console_lines.len(), CONSOLE_MAX_LINES + 1 - CONSOLE_DRAIN_LINES);
        assert_eq!(view.console_lines.first().map(String::as_str), Some("line 200"));
        assert_eq!(view.console_lines.last().map(String::as_str), Some("line 2000"));
    }

    #[test]
    fn progress_is_clamped_and_labels_follow_the_worker() {
        let mut view = InstallProgressView::new("stage", "overall");
        let rest = view.apply(InstallEvent::Progress {
            stage_value: 1.7,
            stage_label: "downloading".to_string(),
            overall_value: -0.3,
            overall_label: "installing".to_string(),
        });
        assert!(rest.is_none());
        assert!((view.stage_progress - 1.0).abs() < f32::EPSILON);
        assert!(view.overall_progress.abs() < f32::EPSILON);
        assert_eq!((view.stage_label.as_str(), view.overall_label.as_str()), ("downloading", "installing"));
        assert!(view.apply(InstallEvent::Step("next".to_string())).is_none());
        assert_eq!(view.stage_label, "next");
    }

    #[test]
    fn non_progress_events_are_handed_back_untouched() {
        let mut view = InstallProgressView::new("stage", "overall");
        match view.apply(InstallEvent::Finished(Err("failed".to_string()))) {
            Some(InstallEvent::Finished(Err(message))) => assert_eq!(message, "failed"),
            other => panic!("expected the Finished event back, got {other:?}"),
        }
        assert!(view.console_lines.is_empty());
        assert_eq!(view.stage_label, "stage");
    }
}
