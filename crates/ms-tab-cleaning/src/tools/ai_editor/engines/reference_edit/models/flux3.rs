/*
File: cleaning/tools/ai_editor/engines/reference_edit/models/flux3.rs

Purpose:
The FLUX.3 klein descriptor: the frame and step limits (mirrored by the backend's
`inpaint/flux3_klein/wire.py`), the `inpaint.flux3_klein*` methods, the prompt library, the
Stable-Diffusion.cpp route, the expert switches, and the texts that name the model.

Main responsibilities:
- map the config vocabulary (`ms_config::{Flux3DitFormat, Flux3EncoderFormat}`) onto
  `FormatChoice` tables and back (`dit_of`, `encoder_of`); a test proves the tables equal the
  vocabulary, so nothing outside this file names those enums in production code;
- bind the catalog functions (`flux3_klein_*`) to the descriptor's seams;
- own what only FLUX.3 sends: `ae_dtype`, `fp8_compute`, `reference_max_pixels`
  (`extra_params`). The «через энкодер» switches are the shared `to_params` keys; FLUX.3's GGUF
  encoder has no vision file (`encoder_vision_path: None`), so the shared rule
  (`RefEditSettings::encoder_images_allowed`) sends both off while one is selected.

Key items:
- `FLUX3`

Notes:
The size rule is declared here and decided by `region_edit_v2::geometry::check_size`. Within
4 MP the region is the model's reference #0 unchanged, so the output is pixel-aligned with the
page; the area and aspect caps together bound the longest side at 4096 px. The default steps
are the package's own sampler default (`config.json` `steps`); the model is distilled and has
no guidance or negative prompt.
*/

use super::*;
// The prompt library's id and precision order (one owner: `ms_config::flux3_weight_format`).
use ms_config::{FLUX3_PROMPT_LIBRARY_ID, Flux3DitFormat, Flux3EncoderFormat, flux3_prompt_cache_precision_order, flux3_prompt_cache_precision_rank};
use ms_sdcpp::ModelFamily;
// The catalog package: its pinned specs per format and the files' paths under the package root.
use ms_sysprobe::ai_models::external_catalog::{FLUX3_KLEIN_BFL_REPO, flux3_klein_dit_relative_path, flux3_klein_dit_spec, flux3_klein_encoder_relative_path, flux3_klein_encoder_spec, flux3_klein_package_specs_for, flux3_klein_sdcpp_paths};

/// The name of the engine in log lines and in the prompt-cache method table.
const LOG_LABEL: &str = "FLUX.3 klein";

/// Every DiT format, in `Flux3DitFormat::all` (quality) order; a test pins the agreement.
static DIT_FORMATS: [FormatChoice; 7] = [
    FormatChoice { wire: "bf16", quant: None },
    FormatChoice { wire: "fp8r", quant: None },
    FormatChoice { wire: "q8_0", quant: Some("Q8_0") },
    FormatChoice { wire: "q6_k", quant: Some("Q6_K") },
    FormatChoice { wire: "q5_k_m", quant: Some("Q5_K_M") },
    FormatChoice { wire: "nvfp4", quant: None },
    FormatChoice { wire: "q4_k_m", quant: Some("Q4_K_M") },
];

/// `Flux3DitFormat::offered_on(SdCpp)`: bf16 and the GGUF quants; a test pins the agreement.
static SDCPP_DIT_FORMATS: [FormatChoice; 5] = [
    FormatChoice { wire: "bf16", quant: None },
    FormatChoice { wire: "q8_0", quant: Some("Q8_0") },
    FormatChoice { wire: "q6_k", quant: Some("Q6_K") },
    FormatChoice { wire: "q5_k_m", quant: Some("Q5_K_M") },
    FormatChoice { wire: "q4_k_m", quant: Some("Q4_K_M") },
];

/// Every text-encoder format, in `Flux3EncoderFormat::all` order; a test pins the agreement.
static ENCODER_FORMATS: [FormatChoice; 3] = [
    FormatChoice { wire: "bf16", quant: None },
    FormatChoice { wire: "q8_0", quant: Some("Q8_0") },
    FormatChoice { wire: "q4_k_m", quant: Some("Q4_K_M") },
];

/// The config format of a table row. The tables are the vocabulary (pinned by a test), so the
/// default is unreachable for a value that came from `FLUX3`.
fn dit_of(format: FormatChoice) -> Flux3DitFormat {
    Flux3DitFormat::from_wire(format.wire).unwrap_or_default()
}

/// The config format of an encoder table row, same rule as [`dit_of`].
fn encoder_of(format: FormatChoice) -> Flux3EncoderFormat {
    Flux3EncoderFormat::from_wire(format.wire).unwrap_or_default()
}

/// The localized name of a DiT format: a native one by its own caption, a GGUF one as `GGUF`
/// with its quant token (a technical literal, `dev-docs/i18n_exclusions.md`).
fn dit_name(format: FormatChoice) -> String {
    match dit_of(format) {
        Flux3DitFormat::Bf16 => t!("cleaning.tools.flux3_klein.format_bf16_label").to_string(),
        Flux3DitFormat::Fp8r => t!("cleaning.tools.flux3_klein.format_fp8r_label").to_string(),
        Flux3DitFormat::Nvfp4 => t!("cleaning.tools.flux3_klein.format_nvfp4_label").to_string(),
        Flux3DitFormat::Q80 | Flux3DitFormat::Q6K | Flux3DitFormat::Q5KM | Flux3DitFormat::Q4KM => {
            tf!("cleaning.tools.reference_edit.format_gguf_label", quant = format.quant.unwrap_or_default())
        }
    }
}

/// The hover of one DiT format row: what choosing it costs.
fn dit_hint(format: FormatChoice) -> &'static str {
    match dit_of(format) {
        Flux3DitFormat::Bf16 => t!("cleaning.tools.flux3_klein.format_bf16_hint"),
        Flux3DitFormat::Fp8r => t!("cleaning.tools.flux3_klein.format_fp8r_hint"),
        Flux3DitFormat::Nvfp4 => t!("cleaning.tools.flux3_klein.format_nvfp4_hint"),
        Flux3DitFormat::Q80 | Flux3DitFormat::Q6K | Flux3DitFormat::Q5KM | Flux3DitFormat::Q4KM => t!("cleaning.tools.reference_edit.format_gguf_hint"),
    }
}

/// The localized name of a text-encoder format: the bf16 shards by their caption, a GGUF file
/// as `GGUF` with its quant token.
pub(super) fn encoder_name(format: FormatChoice) -> String {
    match format.quant {
        None => t!("cleaning.tools.reference_edit.text_encoder_format_bf16_label").to_string(),
        Some(quant) => tf!("cleaning.tools.reference_edit.format_gguf_label", quant = quant),
    }
}

/// FLUX.3's own `params` keys (see `RefEditSettings::to_params`, whose doc holds the rule).
///
/// `fp8_compute` carries the choice only for the fp8r format (`auto` otherwise): the choice is
/// meaningless for the other formats, and a pinned `scaled_mm` must not turn a bf16 run into a
/// refusal.
fn extra_params(settings: &RefEditSettings, format: FormatChoice, params: &mut Map<String, Value>) {
    let fp8_compute = if format.wire == REF_EDIT_FP8_FORMAT { RefEditFp8Compute::from_wire(&settings.fp8_compute) } else { RefEditFp8Compute::Auto };
    params.insert("ae_dtype".to_string(), json!(if settings.ae_bf16 { "bfloat16" } else { "float32" }));
    params.insert("fp8_compute".to_string(), json!(fp8_compute.wire()));
    params.insert("reference_max_pixels".to_string(), json!(settings.reference_max_pixels()));
}

/// The FLUX.3 klein prompt library. A build streams under the run timeout (it reads the Qwen3-VL
/// encoder); the other three are one-shot queries.
static PROMPT_LIBRARY: PromptLibraryCaps = PromptLibraryCaps {
    methods: PromptCacheMethods {
        build: backend_ipc::protocol::METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_BUILD,
        list: backend_ipc::protocol::METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_LIST,
        export: backend_ipc::protocol::METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_EXPORT,
        import: backend_ipc::protocol::METHOD_INPAINT_FLUX3_KLEIN_PROMPT_CACHE_IMPORT,
        build_timeout: REF_EDIT_RUN_TIMEOUT,
        query_timeout: REF_EDIT_QUERY_TIMEOUT,
        log_label: LOG_LABEL,
    },
    id: FLUX3_PROMPT_LIBRARY_ID,
    order: flux3_prompt_cache_precision_order,
    rank: flux3_prompt_cache_precision_rank,
};

/// The Stable-Diffusion.cpp route of FLUX.3 klein.
static SDCPP: SdcppCaps = SdcppCaps {
    dit_formats: || &SDCPP_DIT_FORMATS,
    paths: |root, dit, encoder| flux3_klein_sdcpp_paths(root, dit_of(dit), encoder_of(encoder)),
    family: ModelFamily::Flux3Klein,
};

/// The FLUX.3 klein engine: one picker entry, «С промптом».
pub(in crate::tools::ai_editor::engines) static FLUX3: EngineDescriptor = EngineDescriptor {
    id: "flux3_klein",
    salt_stem: "cleaning_flux3_klein",
    log_label: LOG_LABEL,
    large_model: "flux3_klein",
    repo: FLUX3_KLEIN_BFL_REPO,
    settings_path: config::flux3_klein_settings_path,
    save_settings: |settings| save_ref_edit_settings(&FLUX3, settings),
    package_dir: config::flux3_klein_dir,
    methods: EngineMethods {
        run: backend_ipc::protocol::METHOD_INPAINT_FLUX3_KLEIN,
        status: backend_ipc::protocol::METHOD_INPAINT_FLUX3_KLEIN_STATUS,
        unload: backend_ipc::protocol::METHOD_INPAINT_FLUX3_KLEIN_UNLOAD,
    },
    frame: FrameConstraints { multiple: 16, min_side: 128, max_area: Some(4 * 1024 * 1024), aspect: Some(AspectLimit::symmetric(4.0)), ..FrameConstraints::UNCONSTRAINED },
    steps: StepPolicy { min: 1, max: 64, default: 16 },
    // The model takes ten images and the region is always the first.
    max_extra_references: 9,
    marks_reference: true,
    default_prompt: "Remove any text and sound effects, and restore the background underneath them",
    mask_tint: Color32::from_rgb(120, 220, 160),
    mask_label_key: "cleaning.tools.reference_edit.mask_heading",
    encoder_on_cpu_default: true,
    default_dit: FormatChoice { wire: "fp8r", quant: None },
    default_encoder: FormatChoice { wire: "bf16", quant: None },
    dit_formats: || &DIT_FORMATS,
    encoder_formats: || &ENCODER_FORMATS,
    dit_label: dit_name,
    dit_hint,
    encoder_label: encoder_name,
    dit_bytes: |format| flux3_klein_dit_spec(dit_of(format)).total_bytes(),
    encoder_bytes: |format| flux3_klein_encoder_spec(encoder_of(format)).total_bytes(),
    bundle: |runtime, dit, encoder| flux3_klein_package_specs_for(runtime, dit_of(dit), encoder_of(encoder)),
    // A native id has no path: the backend locates its files under the root.
    dit_path: |format| format.is_gguf().then(|| flux3_klein_dit_relative_path(dit_of(format))),
    encoder_path: |format| flux3_klein_encoder_relative_path(encoder_of(format)),
    // The catalog has no vision file for FLUX.3's GGUF encoder: with one selected the encoder
    // reads text only and the «через энкодер» switches are closed.
    encoder_vision_path: None,
    // Off by default: the reference behaviour (the old `encoder_mode = text`). The answer names
    // the build that ran: `vl_refs` whenever any image went to the encoder.
    encoder_images: Some(EncoderImageCaps { default_on: false }),
    answer_encoder_modes: &["text", "vl_refs"],
    extra_params,
    prompt_library: Some(&PROMPT_LIBRARY),
    sdcpp: Some(&SDCPP),
    expert: ExpertCaps { fp8_compute: true, ae_dtype: true, reference_cap: true },
    licence: None,
    texts: EngineTexts {
        title: || t!("cleaning.tools.flux3_klein.title"),
        dialog_title: || t!("cleaning.tools.flux3_klein.model_root_dialog_title"),
        package_hint: || t!("cleaning.tools.flux3_klein.package_folder_hint"),
        download_hint: || t!("cleaning.tools.flux3_klein.catalog_download_hint"),
        prompt_tooltip: || t!("cleaning.tools.flux3_klein.prompt_tooltip"),
        prompt_hint: || t!("cleaning.tools.reference_edit.prompt_hint"),
        steps_hint: || t!("cleaning.tools.flux3_klein.steps_hint"),
        manual_hint: || t!("cleaning.tools.flux3_klein.source_mode_manual_hint"),
        unload_hint: || t!("cleaning.tools.flux3_klein.unload_hint"),
        mask_hint: || t!("cleaning.tools.reference_edit.mask_hint"),
        bf16_encoder_hint: || t!("cleaning.tools.flux3_klein.text_encoder_format_bf16_hint"),
        gguf_encoder_hint: || t!("cleaning.tools.flux3_klein.text_encoder_format_gguf_hint"),
        autoencoder_part: || t!("cleaning.tools.flux3_klein.part_autoencoder"),
        model_root_placeholder: || t!("cleaning.tools.flux3_klein.model_root_placeholder"),
        settings_error: |text, detail| match text {
            SettingsText::SaveFailed => tf!("cleaning.tools.flux3_klein.settings_save_error", err = detail),
            SettingsText::SaveBlocked => tf!("cleaning.tools.flux3_klein.settings_save_blocked_error", err = detail),
            SettingsText::MovedAside => tf!("cleaning.tools.flux3_klein.settings_malformed_status", path = detail),
            SettingsText::SerializeFailed => tf!("cleaning.tools.flux3_klein.serialize_settings_error", err = detail),
            SettingsText::WriteFailed => tf!("cleaning.tools.flux3_klein.write_settings_error", err = detail),
        },
        components_missing: |components| tf!("cleaning.tools.flux3_klein.model_components_missing_error", components = components),
    },
};

#[cfg(test)]
mod tests {
    use super::*;

    fn dit_row(format: Flux3DitFormat) -> FormatChoice {
        FormatChoice { wire: format.wire(), quant: format.quant_token() }
    }

    fn encoder_row(format: Flux3EncoderFormat) -> FormatChoice {
        FormatChoice { wire: format.wire(), quant: format.quant_token() }
    }

    /// The tables ARE the vocabulary: same formats in the same order, on both runtimes, the
    /// defaults included, and every row maps back onto its config format.
    #[test]
    fn the_format_tables_equal_the_config_vocabulary() {
        assert_eq!((FLUX3.dit_formats)(), Flux3DitFormat::all().iter().copied().map(dit_row).collect::<Vec<_>>());
        assert_eq!((FLUX3.encoder_formats)(), Flux3EncoderFormat::all().iter().copied().map(encoder_row).collect::<Vec<_>>());
        for runtime in ImageEditRuntime::ALL {
            assert_eq!(FLUX3.dit_offered(runtime), Flux3DitFormat::offered_on(runtime).iter().copied().map(dit_row).collect::<Vec<_>>(), "{runtime:?}");
        }
        assert_eq!(FLUX3.default_dit, dit_row(Flux3DitFormat::default()));
        assert_eq!(FLUX3.default_encoder, encoder_row(Flux3EncoderFormat::default()));
        for &format in Flux3DitFormat::all() {
            assert_eq!(dit_of(dit_row(format)), format);
        }
        for &format in Flux3EncoderFormat::all() {
            assert_eq!(encoder_of(encoder_row(format)), format);
        }
        assert_eq!(REF_EDIT_FP8_FORMAT, Flux3DitFormat::Fp8r.wire());
    }

    /// The seams answer what the catalog does: a native DiT candidate has no path, a GGUF one
    /// its catalog path; the salt stem is the id's.
    #[test]
    fn the_catalog_seams_answer_for_every_format() {
        for &format in Flux3DitFormat::all() {
            let expected = format.is_gguf().then(|| flux3_klein_dit_relative_path(format));
            assert_eq!((FLUX3.dit_path)(dit_row(format)), expected, "{format:?}");
            assert_eq!((FLUX3.dit_bytes)(dit_row(format)), flux3_klein_dit_spec(format).total_bytes());
        }
        for &format in Flux3EncoderFormat::all() {
            assert_eq!((FLUX3.encoder_path)(encoder_row(format)), flux3_klein_encoder_relative_path(format));
            assert_eq!((FLUX3.encoder_bytes)(encoder_row(format)), flux3_klein_encoder_spec(format).total_bytes());
        }
        assert_eq!(FLUX3.salt_stem, format!("cleaning_{}", FLUX3.id));
        assert_eq!(FLUX3.salt("memory"), "cleaning_flux3_klein_memory");
    }
}
