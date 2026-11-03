/*
File: cleaning/tools/ai_editor/engines/reference_edit/models/fibo2.rs

Purpose:
The Fibo 2.0 Edit Turbo descriptor: the frame (mirrored by the backend's
`inpaint/fibo2_edit/wire.py`), the `inpaint.fibo2_edit*` methods, the catalog seams and the texts
that name the model. PyTorch only: no Stable-Diffusion.cpp route yet, no prompt library (the
encoder reads the image too, so every encode depends on the pixels), no expert switches, and a step
count fixed by the distilled schedule, so the wire carries the eleven shared keys and
`region_to_encoder` (the region switch only: the model takes no other reference).

Key items:
- `FIBO2_EDIT`

Notes:
The mask IS an input: the backend paints the masked pixels grey before both encoders, so the prompt
states the final state of that area (the default prompt and both hints teach it) and never says where it is: stage
0 saw the word "masked" draw a literal mask and invent objects. No reference
image in this version, and the marks only go onto the region. The area cap is provisional (plan gap
G4): the model has no hard limit, 2 MP is a ceiling around its ~1 MP training size.
Weight formats, their captions and the default selection are `edit_formats.rs`: both models offer
one list (`ms_config::{EditDitFormat, EditEncoderFormat}`).
*/

use super::edit_formats::{EDIT_DEFAULT_DIT, EDIT_DEFAULT_ENCODER, EDIT_DIT_FORMATS, EDIT_ENCODER_FORMATS, edit_dit_hint, edit_dit_label, edit_dit_of, edit_encoder_label, edit_encoder_of};
use super::*;
use ms_sysprobe::ai_models::external_catalog::{FIBO2_EDIT_VISION, FIBO2_EDIT_VISION_PATH, fibo2_edit_dit_relative_path, fibo2_edit_dit_spec, fibo2_edit_encoder_relative_path, fibo2_edit_encoder_spec, fibo2_edit_package_specs};

/// The name of the engine in log lines.
const LOG_LABEL: &str = "Fibo 2.0 Edit Turbo";

/// Download size of an encoder format: the weights, and for a GGUF file also the vision file, which
/// the selection cannot run without (the bundle fetches both, so the row says both).
fn encoder_bytes(format: FormatChoice) -> u64 {
    let weights = fibo2_edit_encoder_spec(edit_encoder_of(format)).total_bytes();
    if format.is_gguf() { weights.saturating_add(FIBO2_EDIT_VISION.total_bytes()) } else { weights }
}

/// The Fibo 2.0 Edit Turbo engine: one picker entry, «С промптом».
pub(in crate::tools::ai_editor::engines) static FIBO2_EDIT: EngineDescriptor = EngineDescriptor {
    id: "fibo2_edit",
    salt_stem: "cleaning_fibo2_edit",
    log_label: LOG_LABEL,
    large_model: "fibo2_edit",
    repo: "Comfy-Org/Fibo-2.0",
    settings_path: config::fibo2_edit_settings_path,
    save_settings: |settings| save_ref_edit_settings(&FIBO2_EDIT, settings),
    package_dir: config::fibo2_edit_dir,
    methods: EngineMethods {
        run: backend_ipc::protocol::METHOD_INPAINT_FIBO2_EDIT,
        status: backend_ipc::protocol::METHOD_INPAINT_FIBO2_EDIT_STATUS,
        unload: backend_ipc::protocol::METHOD_INPAINT_FIBO2_EDIT_UNLOAD,
    },
    frame: FrameConstraints { multiple: 16, min_side: 128, max_area: Some(2_097_152), aspect: Some(AspectLimit::symmetric(4.0)), ..FrameConstraints::UNCONSTRAINED },
    steps: StepPolicy { min: 4, max: 4, default: 4 },
    // One image per run: the reference pipeline refuses a mask with several images.
    max_extra_references: 0,
    marks_reference: false,
    default_prompt: "Clean background with no text or sound effects",
    mask_tint: Color32::from_rgb(120, 220, 160),
    mask_label_key: "cleaning.tools.reference_edit.mask_heading",
    // Provisional until the CPU time of the vision tower is measured (plan gap G5); the backend's
    // wire default agrees.
    encoder_on_cpu_default: false,
    default_dit: EDIT_DEFAULT_DIT,
    default_encoder: EDIT_DEFAULT_ENCODER,
    dit_formats: || &EDIT_DIT_FORMATS,
    encoder_formats: || &EDIT_ENCODER_FORMATS,
    dit_label: edit_dit_label,
    dit_hint: edit_dit_hint,
    encoder_label: edit_encoder_label,
    dit_bytes: |format| fibo2_edit_dit_spec(edit_dit_of(format)).total_bytes(),
    encoder_bytes,
    // No sd.cpp route: the runtime argument stays for the day the model gains one.
    bundle: |_runtime, dit, encoder| fibo2_edit_package_specs(edit_dit_of(dit), edit_encoder_of(encoder)),
    // Every candidate carries its path: the bf16 DiT is one file too, nothing is found by layout.
    dit_path: |format| Some(fibo2_edit_dit_relative_path(edit_dit_of(format))),
    encoder_path: |format| fibo2_edit_encoder_relative_path(edit_encoder_of(format)),
    encoder_vision_path: Some(FIBO2_EDIT_VISION_PATH),
    // Both switches on is how the model was trained; with none the encoder reads text only.
    encoder_images: Some(EncoderImageCaps { default_on: true }),
    answer_encoder_modes: &["vl", "text"],
    extra_params: |_, _, _| {},
    prompt_library: None,
    sdcpp: None,
    expert: ExpertCaps { fp8_compute: false, ae_dtype: false, reference_cap: false },
    licence: Some(LicenceNote { line: || t!("cleaning.tools.fibo2_edit.licence_line"), url: "https://creativecommons.org/licenses/by-nc/4.0/" }),
    texts: EngineTexts {
        title: || t!("cleaning.tools.fibo2_edit.title"),
        dialog_title: || t!("cleaning.tools.fibo2_edit.model_root_dialog_title"),
        package_hint: || t!("cleaning.tools.fibo2_edit.package_folder_hint"),
        download_hint: || t!("cleaning.tools.fibo2_edit.catalog_download_hint"),
        prompt_tooltip: || t!("cleaning.tools.fibo2_edit.prompt_tooltip"),
        prompt_hint: || t!("cleaning.tools.fibo2_edit.prompt_hint"),
        steps_hint: || t!("cleaning.tools.fibo2_edit.steps_hint"),
        manual_hint: || t!("cleaning.tools.fibo2_edit.source_mode_manual_hint"),
        unload_hint: || t!("cleaning.tools.fibo2_edit.unload_hint"),
        mask_hint: || t!("cleaning.tools.fibo2_edit.mask_hint"),
        bf16_encoder_hint: || t!("cleaning.tools.fibo2_edit.text_encoder_format_bf16_hint"),
        gguf_encoder_hint: || t!("cleaning.tools.fibo2_edit.text_encoder_format_gguf_hint"),
        autoencoder_part: || t!("cleaning.tools.fibo2_edit.part_autoencoder"),
        model_root_placeholder: || t!("cleaning.tools.fibo2_edit.model_root_placeholder"),
        settings_error: |text, detail| match text {
            SettingsText::SaveFailed => tf!("cleaning.tools.fibo2_edit.settings_save_error", err = detail),
            SettingsText::SaveBlocked => tf!("cleaning.tools.fibo2_edit.settings_save_blocked_error", err = detail),
            SettingsText::MovedAside => tf!("cleaning.tools.fibo2_edit.settings_malformed_status", path = detail),
            SettingsText::SerializeFailed => tf!("cleaning.tools.fibo2_edit.serialize_settings_error", err = detail),
            SettingsText::WriteFailed => tf!("cleaning.tools.fibo2_edit.write_settings_error", err = detail),
        },
        components_missing: |components| tf!("cleaning.tools.fibo2_edit.model_components_missing_error", components = components),
    },
};
