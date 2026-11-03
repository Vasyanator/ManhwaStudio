/*
File: cleaning/tools/ai_editor/engines/reference_edit/models/qwen_image21.rs

Purpose:
The Qwen Image 2.1 Turbo descriptor: the frame (mirrored by the backend's
`inpaint/qwen_image21/wire.py`), the `inpaint.qwen_image21*` methods, the catalog seams and the texts
that name the model. PyTorch only: no Stable-Diffusion.cpp route yet, no prompt library (the
encoder reads the image too, so every encode depends on the pixels), no expert switches, and a step
count fixed by the distilled schedule, so the wire carries the eleven shared keys and both
«через энкодер» switches (`region_to_encoder`, `references_to_encoder`).

Key items:
- `QWEN_IMAGE21`

Notes:
The model has no mask input at all: the backend draws a red ring around the mask's bounding box on
`<image1>`, the instruction calls it «the red rectangle» (the default prompt and the hints teach it,
stage 0 measured this route as the only one to hit the mask every time), and the mask limits the
host's composite, which the ring lies outside of. The area cap is 2 MP because the VAE has no
tiling: 1536x1024 already hit a 16.3 GB device allocation.
Weight formats, their captions and the default selection are `edit_formats.rs`: both models offer
one list (`ms_config::{EditDitFormat, EditEncoderFormat}`).
*/

use super::edit_formats::{EDIT_DEFAULT_DIT, EDIT_DEFAULT_ENCODER, EDIT_DIT_FORMATS, EDIT_ENCODER_FORMATS, edit_dit_hint, edit_dit_label, edit_dit_of, edit_encoder_label, edit_encoder_of};
use super::*;
use ms_sysprobe::ai_models::external_catalog::{QWEN_IMAGE21_VISION, QWEN_IMAGE21_VISION_PATH, qwen_image21_dit_relative_path, qwen_image21_dit_spec, qwen_image21_encoder_relative_path, qwen_image21_encoder_spec, qwen_image21_package_specs};

/// The name of the engine in log lines.
const LOG_LABEL: &str = "Qwen Image 2.1 Turbo";

/// Download size of an encoder format: the weights, and for a GGUF file also the vision file, which
/// the selection cannot run without (the bundle fetches both, so the row says both).
fn encoder_bytes(format: FormatChoice) -> u64 {
    let weights = qwen_image21_encoder_spec(edit_encoder_of(format)).total_bytes();
    if format.is_gguf() { weights.saturating_add(QWEN_IMAGE21_VISION.total_bytes()) } else { weights }
}

/// The Qwen Image 2.1 Turbo engine: one picker entry, «С промптом».
pub(in crate::tools::ai_editor::engines) static QWEN_IMAGE21: EngineDescriptor = EngineDescriptor {
    id: "qwen_image21",
    salt_stem: "cleaning_qwen_image21",
    log_label: LOG_LABEL,
    large_model: "qwen_image21",
    repo: "Qwen/Qwen-Image-2.1-Turbo",
    settings_path: config::qwen_image21_settings_path,
    save_settings: |settings| save_ref_edit_settings(&QWEN_IMAGE21, settings),
    package_dir: config::qwen_image21_dir,
    methods: EngineMethods {
        run: backend_ipc::protocol::METHOD_INPAINT_QWEN_IMAGE21,
        status: backend_ipc::protocol::METHOD_INPAINT_QWEN_IMAGE21_STATUS,
        unload: backend_ipc::protocol::METHOD_INPAINT_QWEN_IMAGE21_UNLOAD,
    },
    frame: FrameConstraints { multiple: 32, min_side: 128, max_area: Some(2_097_152), aspect: Some(AspectLimit::symmetric(4.0)), ..FrameConstraints::UNCONSTRAINED },
    steps: StepPolicy { min: 8, max: 8, default: 8 },
    // The region is the first image (`<image1>`); nine more may follow it.
    max_extra_references: 9,
    marks_reference: true,
    default_prompt: "Remove the text inside the red rectangle and restore the background behind it. Remove the red rectangle too. Keep everything else unchanged.",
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
    dit_bytes: |format| qwen_image21_dit_spec(edit_dit_of(format)).total_bytes(),
    encoder_bytes,
    // No sd.cpp route: the runtime argument stays for the day the model gains one.
    bundle: |_runtime, dit, encoder| qwen_image21_package_specs(edit_dit_of(dit), edit_encoder_of(encoder)),
    // Every candidate carries its path: the bf16 DiT is one file too, nothing is found by layout.
    dit_path: |format| Some(qwen_image21_dit_relative_path(edit_dit_of(format))),
    encoder_path: |format| qwen_image21_encoder_relative_path(edit_encoder_of(format)),
    encoder_vision_path: Some(QWEN_IMAGE21_VISION_PATH),
    // Both switches on is how the model was trained; with none the encoder reads text only.
    encoder_images: Some(EncoderImageCaps { default_on: true }),
    answer_encoder_modes: &["vl", "text"],
    extra_params: |_, _, _| {},
    prompt_library: None,
    sdcpp: None,
    expert: ExpertCaps { fp8_compute: false, ae_dtype: false, reference_cap: false },
    licence: Some(LicenceNote { line: || t!("cleaning.tools.qwen_image21.licence_line"), url: "https://huggingface.co/Qwen/Qwen-Image-2.1-Turbo/blob/main/LICENSE" }),
    texts: EngineTexts {
        title: || t!("cleaning.tools.qwen_image21.title"),
        dialog_title: || t!("cleaning.tools.qwen_image21.model_root_dialog_title"),
        package_hint: || t!("cleaning.tools.qwen_image21.package_folder_hint"),
        download_hint: || t!("cleaning.tools.qwen_image21.catalog_download_hint"),
        prompt_tooltip: || t!("cleaning.tools.qwen_image21.prompt_tooltip"),
        prompt_hint: || t!("cleaning.tools.qwen_image21.prompt_hint"),
        steps_hint: || t!("cleaning.tools.qwen_image21.steps_hint"),
        manual_hint: || t!("cleaning.tools.qwen_image21.source_mode_manual_hint"),
        unload_hint: || t!("cleaning.tools.qwen_image21.unload_hint"),
        mask_hint: || t!("cleaning.tools.qwen_image21.mask_hint"),
        bf16_encoder_hint: || t!("cleaning.tools.qwen_image21.text_encoder_format_bf16_hint"),
        gguf_encoder_hint: || t!("cleaning.tools.qwen_image21.text_encoder_format_gguf_hint"),
        autoencoder_part: || t!("cleaning.tools.qwen_image21.part_autoencoder"),
        model_root_placeholder: || t!("cleaning.tools.qwen_image21.model_root_placeholder"),
        settings_error: |text, detail| match text {
            SettingsText::SaveFailed => tf!("cleaning.tools.qwen_image21.settings_save_error", err = detail),
            SettingsText::SaveBlocked => tf!("cleaning.tools.qwen_image21.settings_save_blocked_error", err = detail),
            SettingsText::MovedAside => tf!("cleaning.tools.qwen_image21.settings_malformed_status", path = detail),
            SettingsText::SerializeFailed => tf!("cleaning.tools.qwen_image21.serialize_settings_error", err = detail),
            SettingsText::WriteFailed => tf!("cleaning.tools.qwen_image21.write_settings_error", err = detail),
        },
        components_missing: |components| tf!("cleaning.tools.qwen_image21.model_components_missing_error", components = components),
    },
};
