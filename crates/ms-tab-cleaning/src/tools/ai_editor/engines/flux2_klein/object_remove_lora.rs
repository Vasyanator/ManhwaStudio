/*
File: cleaning/tools/ai_editor/engines/flux2_klein/object_remove_lora.rs

Purpose:
The facts and the PURE decisions of «LoRA быстрого удаления объектов», the optional FLUX.2
klein 4B object-removal LoRA (`fal/flux-2-klein-4B-object-remove-lora`): its scale, the
parameters it was trained for, which of them the current frame meets, its one-spec download
bundle and why a run must be refused while it is wanted but not installed. No `Ui`, no channel,
no disk: the panel (`ui/object_remove.rs`) renders these answers and the engine gates on them.

Main responsibilities:
- `FLUX2_OBJECT_REMOVE_LORA_SCALE`: the one multiplier both runtimes apply (fixed by the user);
- `FLUX2_OBJECT_REMOVE_PROMPT` / `FLUX2_OBJECT_REMOVE_MARKS_COLOR`: what the LoRA was trained on
  (the model card's prompt; a pure red highlight drawn on the image);
- `object_remove_recommendation`: which recommended parameters the frame meets
  (`ObjectRemoveRecommendation`);
- `FLUX2_OBJECT_REMOVE_LORA_BUNDLE`: the LoRA as its own download bundle, never part of the
  4B package bundle (`flux2_catalog_bundle`), so the readiness line ignores it;
- `object_remove_lora_block_reason`: the run gate's LoRA half.

Notes:
Whether a run CARRIES the LoRA is `Flux2KleinSettings::object_remove_lora_path` (wanted AND
probed installed), the same two facts this gate reads, so a run either carries the LoRA or is
refused, never silently without it.
*/

use super::*;
use ms_sysprobe::ai_models::external_catalog::FLUX2_KLEIN_4B_OBJECT_REMOVE_LORA;

/// The LoRA multiplier every run applies, on PyTorch (`params.lora_scale`) and on
/// Stable-Diffusion.cpp (`LoraRef::multiplier`) alike: the scale of the model card's own sample.
pub(super) const FLUX2_OBJECT_REMOVE_LORA_SCALE: f32 = 1.1;

/// The prompt the LoRA was trained with (model card); compared with the field after trimming.
pub(super) const FLUX2_OBJECT_REMOVE_PROMPT: &str = "Remove the highlighted object from the scene";

/// The highlight colour the LoRA's examples use: pure, opaque red.
pub(super) const FLUX2_OBJECT_REMOVE_MARKS_COLOR: Color32 = Color32::from_rgb(255, 0, 0);

/// The LoRA as a one-spec download bundle of the engine's controller.
pub(super) static FLUX2_OBJECT_REMOVE_LORA_BUNDLE: [&ExternalModelSpec; 1] = [&FLUX2_KLEIN_4B_OBJECT_REMOVE_LORA];

/// Which recommended parameters of the object-removal LoRA the current frame meets; each field
/// is `true` when its item is met.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ObjectRemoveRecommendation {
    /// The prompt is exactly [`FLUX2_OBJECT_REMOVE_PROMPT`] (trimmed).
    pub(super) prompt: bool,
    /// The marks are drawn ON the edited image (`MarksMode::OverlayOnRegion`), the one input
    /// image the LoRA was trained with, not a separate reference.
    pub(super) marks_on_image: bool,
    /// The marks colour is [`FLUX2_OBJECT_REMOVE_MARKS_COLOR`].
    pub(super) red_marks: bool,
    /// At least one mark is drawn in the frame: the highlight that names the object.
    pub(super) marks_drawn: bool,
}

impl ObjectRemoveRecommendation {
    /// Whether every recommended parameter is met (the line turns green).
    #[must_use]
    pub(super) fn all_met(self) -> bool {
        self.prompt && self.marks_on_image && self.red_marks && self.marks_drawn
    }
}

/// THE decision "which recommended parameters are met": `prompt` is the prompt field,
/// `marks_mode` the mode in force, `marks_color` the marks colour and `marks_drawn` whether the
/// frame holds a mark (all from the host's `ParametersCtx`, except the prompt).
#[must_use]
pub(super) fn object_remove_recommendation(prompt: &str, marks_mode: MarksMode, marks_color: Color32, marks_drawn: bool) -> ObjectRemoveRecommendation {
    ObjectRemoveRecommendation {
        prompt: prompt.trim() == FLUX2_OBJECT_REMOVE_PROMPT,
        marks_on_image: marks_mode == MarksMode::OverlayOnRegion,
        red_marks: marks_color == FLUX2_OBJECT_REMOVE_MARKS_COLOR,
        marks_drawn,
    }
}

/// Why a run must be refused for the LoRA: it is `wanted` (switch on, 4B) and not `installed`
/// (the last probe). The refusal names the download button, whose caption `button` supplies
/// (only called when refusing). `None` otherwise.
#[must_use]
pub(super) fn object_remove_lora_block_reason(wanted: bool, installed: bool, button: impl FnOnce() -> String) -> Option<String> {
    (wanted && !installed).then(|| tf!("cleaning.tools.flux2_klein.object_remove_lora_missing_error", button = button()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frame that meets every item.
    fn verdict_all_met() -> ObjectRemoveRecommendation {
        object_remove_recommendation(FLUX2_OBJECT_REMOVE_PROMPT, MarksMode::OverlayOnRegion, FLUX2_OBJECT_REMOVE_MARKS_COLOR, true)
    }

    #[test]
    fn every_item_met_turns_the_line_green() {
        let verdict = verdict_all_met();
        assert_eq!(verdict, ObjectRemoveRecommendation { prompt: true, marks_on_image: true, red_marks: true, marks_drawn: true });
        assert!(verdict.all_met());
    }

    #[test]
    fn no_item_met_reports_each_one() {
        let verdict = object_remove_recommendation("Remove any text", MarksMode::SeparateReference, Color32::from_rgb(0, 0, 255), false);
        assert_eq!(verdict, ObjectRemoveRecommendation { prompt: false, marks_on_image: false, red_marks: false, marks_drawn: false });
        assert!(!verdict.all_met());
    }

    #[test]
    fn the_prompt_must_equal_the_trained_one_after_trimming() {
        let padded = format!("  {FLUX2_OBJECT_REMOVE_PROMPT}\n");
        assert!(object_remove_recommendation(&padded, MarksMode::OverlayOnRegion, FLUX2_OBJECT_REMOVE_MARKS_COLOR, true).all_met(), "surrounding whitespace is ignored");
        for other in ["remove the highlighted object from the scene", "Remove the highlighted object from the scene.", ""] {
            let verdict = object_remove_recommendation(other, MarksMode::OverlayOnRegion, FLUX2_OBJECT_REMOVE_MARKS_COLOR, true);
            assert!(!verdict.prompt && !verdict.all_met(), "{other:?}");
            assert!(verdict.marks_on_image && verdict.red_marks && verdict.marks_drawn, "only the prompt item fails");
        }
    }

    #[test]
    fn the_marks_must_be_drawn_on_the_image() {
        for mode in MarksMode::ALL {
            let verdict = object_remove_recommendation(FLUX2_OBJECT_REMOVE_PROMPT, mode, FLUX2_OBJECT_REMOVE_MARKS_COLOR, true);
            assert_eq!(verdict.marks_on_image, mode == MarksMode::OverlayOnRegion, "{mode:?}");
            assert_eq!(verdict.all_met(), mode == MarksMode::OverlayOnRegion, "{mode:?}");
        }
    }

    #[test]
    fn the_marks_must_be_pure_opaque_red() {
        for color in [Color32::from_rgb(254, 0, 0), Color32::from_rgb(255, 0, 1), Color32::from_rgba_unmultiplied(255, 0, 0, 128), Color32::from_rgb(0, 255, 0)] {
            let verdict = object_remove_recommendation(FLUX2_OBJECT_REMOVE_PROMPT, MarksMode::OverlayOnRegion, color, true);
            assert!(!verdict.red_marks && !verdict.all_met(), "{color:?}");
        }
        assert!(verdict_all_met().red_marks);
    }

    #[test]
    fn a_frame_without_marks_is_not_recommended() {
        let verdict = object_remove_recommendation(FLUX2_OBJECT_REMOVE_PROMPT, MarksMode::OverlayOnRegion, FLUX2_OBJECT_REMOVE_MARKS_COLOR, false);
        assert!(!verdict.marks_drawn && !verdict.all_met());
        assert!(verdict.prompt && verdict.marks_on_image && verdict.red_marks, "only the marks item fails");
    }

    #[test]
    fn the_run_is_refused_only_while_the_lora_is_wanted_and_missing() {
        // Held for the whole test: the refusal text is read from the process-global catalog.
        let _locale = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(err) = ms_i18n::set_locale(&ms_i18n::LocaleTag::english()) {
            panic!("embedded English catalog must load: {err}");
        }
        let refusal = object_remove_lora_block_reason(true, false, || "Download (73 MB)".to_string());
        assert!(refusal.as_deref().is_some_and(|text| text.contains("Download (73 MB)")), "the refusal names the download button: {refusal:?}");
        for (wanted, installed) in [(true, true), (false, false), (false, true)] {
            let refusal = object_remove_lora_block_reason(wanted, installed, || panic!("the caption is read only to refuse"));
            assert_eq!(refusal, None, "wanted {wanted}, installed {installed}");
        }
    }
}
