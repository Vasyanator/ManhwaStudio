/*
File: crates/ms-launcher/src/new_project/window/width_mismatch.rs

Purpose:
The question asked when a stitch run of the New Project window was refused because its pages
differ in width (`stitching::WidthMismatchPolicy::Refuse`): which pages are off the most common
width, and whether to cancel, scale every page to the most common / widest / narrowest width, or
split the sequence where the width changes (not offered for a cut like a reference chapter,
`ReferenceWidthPolicy`). The chosen policy re-runs the refused run unchanged otherwise.

Key items:
- `show_width_mismatch_dialog`: draws the open question each frame and applies the answer.
- `rerun_stitch`: starts a recorded `StitchRun` again with a policy (the one re-run path for
  every stitch entry).
- `width_mismatch_modal`: the modal itself (an `egui::Modal`, like `crate::confirm_modal`).

Notes:
The width decision itself is owned by `stitching.rs` (`resolve_widths`); this file only asks.
Part of the `window` module split: methods are `impl NewProjectWindowState` blocks over the
type declared in `mod.rs`; items are `pub(super)` and reach siblings through `mod.rs`.
*/

use super::*;

/// Width of the dialog's content column, in points.
const WIDTH_MISMATCH_MODAL_WIDTH: f32 = 460.0;
/// Height of the off-width page list before it scrolls, in points.
const WIDTH_MISMATCH_LIST_HEIGHT: f32 = 200.0;

impl NewProjectWindowState {
    /// Draws the open width-mismatch question (if any) and applies the answer: Cancel leaves the
    /// pages unchanged, a policy re-runs the refused stitch with it.
    pub(super) fn show_width_mismatch_dialog(&mut self, ctx: &egui::Context) {
        let Some(prompt) = &self.width_mismatch_prompt else {
            return;
        };
        let allow_split = match prompt.run {
            StitchRun::Split(_) => true,
            StitchRun::CutLikeReference { .. } => false,
        };
        match width_mismatch_modal(ctx, &prompt.mismatch, allow_split) {
            WidthMismatchAnswer::Pending => {}
            WidthMismatchAnswer::Cancel => {
                self.width_mismatch_prompt = None;
                ms_log::runtime_log::log_info("[new-project] stitch width mismatch: cancelled by the user");
                self.import_status = t!("launcher.new_project.stitch.width_mismatch_cancelled_status").to_string();
            }
            WidthMismatchAnswer::Rerun(policy) => {
                if let Some(prompt) = self.width_mismatch_prompt.take() {
                    ms_log::runtime_log::log_info(format!("[new-project] stitch width mismatch: re-running {:?} with {policy:?}", prompt.run));
                    self.rerun_stitch(prompt.run, policy);
                }
            }
        }
    }

    /// Starts `run` again with `width_policy`; options and pages are read from the window as for
    /// the first start (the ribbon is unchanged: the refused run produced nothing). When it cannot
    /// start (another stitch run is in progress, or split for a cut like a reference, which the
    /// dialog never offers) the status line says so; nothing is lost silently.
    pub(super) fn rerun_stitch(&mut self, run: StitchRun, width_policy: WidthMismatchPolicy) {
        if self.stitch.is_loading() {
            ms_log::runtime_log::log_warn("[new-project] stitch re-run skipped: another stitch run is in progress");
            self.import_status = t!("launcher.new_project.stitch.width_mismatch_busy_status").to_string();
            return;
        }
        match run {
            StitchRun::Split(mode) => self.start_stitch_split_with(mode, width_policy),
            StitchRun::CutLikeReference { reference_dir, status_message } => {
                let reference_policy = match width_policy {
                    WidthMismatchPolicy::Refuse => ReferenceWidthPolicy::Refuse,
                    WidthMismatchPolicy::Scale(target) => ReferenceWidthPolicy::Scale(target),
                    WidthMismatchPolicy::Split => {
                        ms_log::runtime_log::log_warn("[new-project] split refused for a cut like a reference chapter");
                        self.import_status = t!("launcher.new_project.stitch.width_mismatch_cancelled_status").to_string();
                        return;
                    }
                };
                self.start_cut_like_reference_with(reference_dir, &status_message, reference_policy);
            }
        }
    }
}

/// Draws the width-mismatch question for `mismatch` as a modal over `ctx` and reports this
/// frame's answer; the split choice is shown only when `allow_split`. Escape and a click on the
/// backdrop read as Cancel.
pub(super) fn width_mismatch_modal(ctx: &egui::Context, mismatch: &WidthMismatch, allow_split: bool) -> WidthMismatchAnswer {
    let modal = egui::Modal::new(egui::Id::new("launcher.new_project.stitch.width_mismatch_title")).show(ctx, |ui| {
        ui.set_max_width(WIDTH_MISMATCH_MODAL_WIDTH);
        ui.label(RichText::new(t!("launcher.new_project.stitch.width_mismatch_title")).size(18.0).strong());
        ui.add_space(8.0);
        ui.label(tf!(
            "launcher.new_project.stitch.width_mismatch_prompt",
            count = mismatch.off_width.len(),
            total = mismatch.page_count,
            width = mismatch.majority_width
        ));
        ui.add_space(4.0);
        ScrollArea::vertical()
            .id_salt("launcher.new_project.stitch.width_mismatch_list")
            .max_height(WIDTH_MISMATCH_LIST_HEIGHT)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for page in &mismatch.off_width {
                    ui.label(tf!(
                        "launcher.new_project.stitch.width_mismatch_page_row",
                        number = page.index.saturating_add(1),
                        name = page.name,
                        width = page.width
                    ));
                }
            });
        ui.add_space(8.0);
        ui.label(t!("launcher.new_project.stitch.width_mismatch_choice_label"));
        ui.weak(if allow_split {
            t!("launcher.new_project.stitch.width_mismatch_scale_hint")
        } else {
            t!("launcher.new_project.stitch.width_mismatch_scale_only_hint")
        });
        ui.add_space(4.0);
        let scale_choices = [
            (WidthTarget::MostCommon, tf!("launcher.new_project.stitch.width_mismatch_scale_common_button", width = mismatch.target_width(WidthTarget::MostCommon))),
            (WidthTarget::Widest, tf!("launcher.new_project.stitch.width_mismatch_scale_widest_button", width = mismatch.target_width(WidthTarget::Widest))),
            (WidthTarget::Narrowest, tf!("launcher.new_project.stitch.width_mismatch_scale_narrowest_button", width = mismatch.target_width(WidthTarget::Narrowest))),
        ];
        let mut answer = WidthMismatchAnswer::Pending;
        for (target, caption) in scale_choices {
            if ui.button(caption).clicked() {
                answer = WidthMismatchAnswer::Rerun(WidthMismatchPolicy::Scale(target));
            }
        }
        if allow_split
            && ui
                .button(tf!("launcher.new_project.stitch.width_mismatch_split_button", count = mismatch.segment_count))
                .clicked()
        {
            answer = WidthMismatchAnswer::Rerun(WidthMismatchPolicy::Split);
        }
        ui.add_space(12.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.button(t!("launcher.new_project.stitch.width_mismatch_cancel_button")).clicked() {
                answer = WidthMismatchAnswer::Cancel;
            }
        });
        answer
    });
    if modal.inner == WidthMismatchAnswer::Pending && modal.should_close() {
        return WidthMismatchAnswer::Cancel;
    }
    modal.inner
}
