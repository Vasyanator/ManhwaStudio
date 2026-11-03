/*
File: cleaning/tools/ai_editor/engines/flux2_klein/ui/object_remove.rs

Purpose:
«LoRA быстрого удаления объектов», the FLUX.2 klein 4B panel section between the prompt and
«Сила изменения», on both runtimes: the switch, the LoRA's own download row while it is not
installed, the «Рекомендуемые параметры:» ✓ / ✗ line with «Применить», and the hint on how to
draw the highlight while no mark exists.

Key functions:
- `Flux2PanelCtx::draw_object_remove_lora()`

Notes:
Decides nothing: which recommended parameters are met is `object_remove_recommendation`
(`../object_remove_lora.rs`), the marks facts come from the host (`ParametersCtx`), and the
marks mode / colour «Применить» sets travel back to the host as a `ParametersRequest`. The
hint names the marks-rectangle binding through the host's registry label, never a spelled one.
*/

use super::*;

impl Flux2PanelCtx<'_> {
    /// Draws the object-removal LoRA section; nothing for a variant the LoRA does not fit (9B).
    ///
    /// The switch is the persisted `object_remove_lora`. While it is on: the LoRA's download
    /// row unless it is installed (the shared `draw_ocr_model_download`; its click is folded by
    /// the engine), then one line «Рекомендуемые параметры:» with ✓ (green) when every item of
    /// [`object_remove_recommendation`] is met and ✗ (yellow) otherwise, «Применить» beside a ✗
    /// (it writes the trained prompt and asks the host for marks drawn on the image in pure red;
    /// it cannot draw a mark), and, while the frame holds no mark, the hint naming the
    /// `cleaning.frame.marks_rect` binding.
    pub(super) fn draw_object_remove_lora(&mut self, ui: &mut egui::Ui) {
        if self.variant != Flux2Variant::Klein4B {
            return;
        }
        ui.separator();
        *self.settings_changed |= ui.checkbox(&mut self.settings.object_remove_lora, t!("cleaning.tools.flux2_klein.object_remove_lora_label")).changed();
        if !self.settings.object_remove_lora {
            return;
        }
        if let Some(snapshot) = self.object_remove_lora_snapshot
            && !matches!(snapshot.state, OcrModelDownloadState::Installed)
        {
            let action = draw_ocr_model_download(ui, snapshot);
            if action != ModelDownloadAction::None {
                *self.object_remove_lora_action = action;
            }
        }
        let verdict = object_remove_recommendation(&self.settings.prompt, self.host.marks_mode, self.host.marks_color, self.host.marks_drawn);
        let met = verdict.all_met();
        let (mark, color) = if met { ("✓", ms_theme::status::SUCCESS) } else { ("✗", ms_theme::status::WARNING) };
        let mut apply = false;
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(color, t!("cleaning.tools.flux2_klein.object_remove_recommended_label"));
            ui.colored_label(color, mark);
            if !met {
                apply = ui.small_button(t!("cleaning.tools.flux2_klein.object_remove_apply_button")).clicked();
            }
        });
        if apply {
            if self.settings.prompt != FLUX2_OBJECT_REMOVE_PROMPT {
                self.settings.prompt = FLUX2_OBJECT_REMOVE_PROMPT.to_string();
                self.note_prompt_changed();
            }
            self.host_request.marks_mode = Some(MarksMode::OverlayOnRegion);
            self.host_request.marks_color = Some(FLUX2_OBJECT_REMOVE_MARKS_COLOR);
        }
        if !self.host.marks_drawn {
            ui.small(tf!("cleaning.tools.flux2_klein.object_remove_marks_hint", binding = self.host.marks_rect_binding));
        }
    }
}
