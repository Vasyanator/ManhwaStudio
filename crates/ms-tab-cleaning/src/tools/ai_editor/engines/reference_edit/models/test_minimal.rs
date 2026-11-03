/*
File: cleaning/tools/ai_editor/engines/reference_edit/models/test_minimal.rs

Purpose:
`cfg(test)` only: a second descriptor with no optional capability — no Stable-Diffusion.cpp, no
prompt library, no expert switches, fixed steps, no extra references, a vision file on its GGUF
encoders and a path on every DiT candidate — and the tests that walk the engine's `None` /
`false` paths with it. Its names are fictional; no backend method of that name exists.

Key items:
- `MINIMAL`, `MINIMAL_GGUF_ENCODER`
*/

use super::*;

/// The DiT formats of the fictional model.
static DIT: [FormatChoice; 2] = [FormatChoice { wire: "bf16", quant: None }, FormatChoice { wire: "q4_k_m", quant: Some("Q4_K_M") }];
/// Its text-encoder formats.
static ENCODER: [FormatChoice; 2] = [FormatChoice { wire: "bf16", quant: None }, MINIMAL_GGUF_ENCODER];
/// The GGUF text encoder of the fictional model.
const MINIMAL_GGUF_ENCODER: FormatChoice = FormatChoice { wire: "q8_0", quant: Some("Q8_0") };

/// The prompt a fresh document of the fictional model starts from.
const DEFAULT_PROMPT: &str = "describe the final state";

/// The descriptor with every optional capability off.
static MINIMAL: EngineDescriptor = EngineDescriptor {
    id: "ref_edit_minimal",
    salt_stem: "cleaning_ref_edit_minimal",
    log_label: "minimal",
    large_model: "ref_edit_minimal",
    repo: "example/minimal",
    settings_path: || std::env::temp_dir().join("ms_ref_edit_minimal_never_written.json"),
    save_settings: |settings| save_ref_edit_settings(&MINIMAL, settings),
    package_dir: || std::env::temp_dir().join("ms_ref_edit_minimal_package"),
    methods: EngineMethods { run: "inpaint.ref_edit_minimal", status: "inpaint.ref_edit_minimal.status", unload: "inpaint.ref_edit_minimal.unload" },
    frame: FrameConstraints { multiple: 32, min_side: 128, ..FrameConstraints::UNCONSTRAINED },
    steps: StepPolicy { min: 8, max: 8, default: 8 },
    max_extra_references: 0,
    marks_reference: false,
    default_prompt: DEFAULT_PROMPT,
    mask_tint: Color32::from_rgb(1, 2, 3),
    mask_label_key: "cleaning.tools.reference_edit.mask_heading",
    encoder_on_cpu_default: false,
    default_dit: FormatChoice { wire: "bf16", quant: None },
    default_encoder: FormatChoice { wire: "bf16", quant: None },
    dit_formats: || &DIT,
    encoder_formats: || &ENCODER,
    dit_label: |format| format.wire.to_string(),
    dit_hint: |format| format.wire,
    encoder_label: |format| format.wire.to_string(),
    dit_bytes: |_| 1,
    encoder_bytes: |_| 1,
    bundle: |_, _, _| Vec::new(),
    dit_path: |format| Some(if format.is_gguf() { "diffusion_models/minimal-Q4_K_M.gguf" } else { "diffusion_models/minimal.safetensors" }),
    encoder_path: |_| "text_encoder_gguf/minimal-Q8_0.gguf",
    encoder_vision_path: Some("text_encoder_gguf/mmproj.gguf"),
    encoder_images: None,
    answer_encoder_modes: &["vl"],
    extra_params: |_, _, _| {},
    prompt_library: None,
    sdcpp: None,
    expert: ExpertCaps { fp8_compute: false, ae_dtype: false, reference_cap: false },
    licence: None,
    texts: EngineTexts {
        title: || "minimal",
        dialog_title: || "dialog",
        package_hint: || "package",
        download_hint: || "download",
        prompt_tooltip: || "tooltip",
        prompt_hint: || "prompt",
        steps_hint: || "steps",
        manual_hint: || "manual",
        unload_hint: || "unload",
        mask_hint: || "mask",
        bf16_encoder_hint: || "bf16",
        gguf_encoder_hint: || "gguf",
        autoencoder_part: || "autoencoder",
        model_root_placeholder: || "folder",
        settings_error: |_, detail| detail.to_string(),
        components_missing: |components| components.to_string(),
    },
};

/// `to_params` keys of the model: exactly the shared set, nothing FLUX.3 adds. A fixed step count
/// and a missing library send no key.
#[test]
fn a_minimal_descriptor_sends_only_the_shared_params() {
    const FIELDS: [&str; 11] = ["dit_formats", "encoder_on_cpu", "format", "prompt", "ram_step", "seed", "source_root", "text_encoder_format", "text_encoder_formats", "vram_step", "whole_region"];
    let params = RefEditSettings::defaults_for(&MINIMAL).normalized(&MINIMAL).to_params(&MINIMAL, false);
    let mut keys: Vec<&str> = params.as_object().expect("an object").keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, FIELDS);
}

/// Every DiT candidate names its path when the descriptor gives one, and a GGUF encoder candidate
/// also carries the vision file, both under the root; `bf16` stays implicit.
#[test]
fn a_gguf_encoder_candidate_carries_the_vision_path() {
    let root = (MINIMAL.package_dir)().to_string_lossy().to_string();
    let params = RefEditSettings::defaults_for(&MINIMAL).normalized(&MINIMAL).to_params(&MINIMAL, false);
    assert_eq!(params["dit_formats"][0]["id"], json!("bf16"));
    assert_eq!(params["dit_formats"][0]["path"], json!(package_path(&root, "diffusion_models/minimal.safetensors")));
    let encoders = params["text_encoder_formats"].as_array().expect("a list");
    assert_eq!(encoders.len(), 1, "the GGUF encoders only");
    assert_eq!(encoders[0]["id"], json!(MINIMAL_GGUF_ENCODER.wire));
    assert_eq!(encoders[0]["path"], json!(package_path(&root, "text_encoder_gguf/minimal-Q8_0.gguf")));
    assert_eq!(encoders[0]["vision_path"], json!(package_path(&root, "text_encoder_gguf/mmproj.gguf")));
}

/// A fresh document reads the descriptor's own defaults (never FLUX.3's fp8r), a partial one
/// overlays them, and a document without any capability key round-trips.
#[test]
fn a_document_reads_the_descriptors_defaults() {
    let defaults = RefEditSettings::defaults_for(&MINIMAL);
    assert_eq!((defaults.format.as_str(), defaults.steps, defaults.encoder_on_cpu), ("bf16", 8, false));
    assert_eq!(defaults.prompt, DEFAULT_PROMPT);
    assert!(!serde_json::to_string(&defaults).expect("serializes").contains("fp8r"), "a new engine never carries fp8r");
    let loaded = settings_from_json(&json!({ "seed": 7, "prompt": " " }), &MINIMAL).expect("loads");
    assert_eq!((loaded.seed, loaded.format.as_str(), loaded.encoder_on_cpu), (Some(7), "bf16", false));
    assert_eq!(loaded.prompt, DEFAULT_PROMPT, "a blank prompt reads as the model's own default");
    assert!(settings_from_json(&json!({ "steps": "many" }), &MINIMAL).is_err(), "a wrong type is a damaged file");
    let text = serde_json::to_string(&loaded).expect("serializes");
    assert_eq!(settings_from_json(&serde_json::from_str(&text).expect("json"), &MINIMAL).expect("loads"), loaded);
}

/// A format of another model's document falls back to the model's own default on read and on the
/// wire, a capability key in the file stays there and never travels, and the fixed step count wins.
#[test]
fn keys_a_capability_turned_off_stay_in_the_file_and_never_travel() {
    let stored = settings_from_json(&json!({ "format": "fp8r", "steps": 30, "region_to_encoder": true, "references_to_encoder": true, "ae_bf16": true, "runtime": "sdcpp", "reference_max_side": 512 }), &MINIMAL).expect("loads");
    assert!(stored.region_to_encoder && stored.references_to_encoder && stored.ae_bf16, "the stored values are kept");
    assert_eq!(stored.dit_format(&MINIMAL), MINIMAL.default_dit);
    assert_eq!(stored.runtime(&MINIMAL), ImageEditRuntime::PyTorch, "without sd.cpp the runtime is PyTorch");
    assert_eq!(stored.run_dit_format(&MINIMAL), MINIMAL.default_dit);
    assert!(!stored.encoder_images_allowed(&MINIMAL), "no «через энкодер» capability, no image in the encoder");
    assert!(stored.text_mode_in_effect(&MINIMAL), "no switch, no image in the encoder");
    assert!(!RefEditSettings::defaults_for(&MINIMAL).region_to_encoder, "a model without the switches defaults them off");
    let normalized = stored.normalized(&MINIMAL);
    assert_eq!(normalized.steps, 8);
    let params = normalized.to_params(&MINIMAL, false);
    for key in ["steps", "encoder_mode", "region_to_encoder", "references_to_encoder", "ae_dtype", "fp8_compute", "reference_max_pixels", "prompt_library", "prompt_cache_precision_order", "runtime"] {
        assert!(params.get(key).is_none(), "{key}");
    }
}

/// Without sd.cpp: the picker requires Torch, selecting the engine never switches a runtime, a run
/// never names the sd.cpp way out, and the files key answers without panicking.
#[test]
fn without_sdcpp_the_engine_is_a_pytorch_engine() {
    let _locale = english();
    let mut engine = ReferenceEditEngine::at_rest(&MINIMAL);
    assert_eq!(engine.ai_requirement(), Some(AiRequirement::Torch));
    engine.settings.runtime = "sdcpp".to_string();
    assert!(engine.requires_torch(), "a stored sd.cpp runtime reads as PyTorch");
    let no_torch = AiCaps { backend: Some(true), torch: Some(false), ort: None, sdcpp: None, backend_starting: false };
    engine.settings.runtime = "pytorch".to_string();
    engine.on_selected(&no_torch);
    assert_eq!(engine.settings.runtime, "pytorch");
    assert!(!engine.dirty, "nothing moved");
    engine.set_torch_available(false);
    assert_eq!(engine.run_block_reason(), None, "the host's generic refusal applies");
    assert_eq!(engine.sdcpp_files_state(), RefEditSdcppFilesState::Checking);
    assert!(matches!(ref_edit_sdcpp_model_files(&MINIMAL, &engine.settings), Err(RefEditSdcppFilesError::Files(_))));
}

/// No extra references: the marks stay on the region and a marks reference is refused.
#[test]
fn without_references_the_marks_stay_on_the_region() {
    let engine = ReferenceEditEngine::at_rest(&MINIMAL);
    assert_eq!(engine.marks_support(), MarksSupport::OVERLAY_ONLY);
    let request = |marks| EngineRunRequest {
        page_idx: 0,
        rect_px: OverlayRectPx { x: 0, y: 0, w: 128, h: 128 },
        region: egui::ColorImage::filled([128, 128], Color32::WHITE),
        masks: vec![vec![255; 128 * 128]],
        marks,
        variant_index: 0,
    };
    assert!(ReferenceEditEngine::run_input(&MINIMAL, request(RunMarks::None), &engine.references).is_ok());
    let reference = RunMarks::Reference(egui::ColorImage::filled([128, 128], Color32::RED));
    assert!(ReferenceEditEngine::run_input(&MINIMAL, request(reference), &engine.references).is_err());
}

/// A `.status` answer saying the prompt is cached waives nothing without a library, and a fresh
/// engine neither polls a library nor owes a token row (the bundle is ungated).
#[test]
fn without_a_library_nothing_is_waived_or_polled() {
    let status = RefEditStatus { prompt_cached: Some(true), ..RefEditStatus::default() };
    let settings = RefEditSettings::defaults_for(&MINIMAL);
    let missing = ref_edit_model_readiness(&MINIMAL, &settings, Some(&status), Some(true));
    assert!(matches!(&missing, RefEditModelReadiness::Missing(parts) if parts.0.contains(&RefEditPart::TextEncoder(MINIMAL.default_encoder))), "{missing:?}");
    let mut engine = ReferenceEditEngine::at_rest(&MINIMAL);
    engine.ai_backend_available = true;
    engine.prompt_cache.arm_list();
    engine.poll_and_maybe_query_prompt_cache_list();
    assert!(!engine.prompt_cache.list_busy(), "nothing asked");
    assert!(catalog_gated_repos_missing(&ref_edit_catalog_bundle(&MINIMAL, &settings), |_| false).is_empty());
}

/// A run answer reports the descriptor's own encoder mode and fixed step count.
#[test]
fn a_run_answer_is_checked_against_the_descriptor() {
    let header = json!({
        "image_len": 1, "seed": 1, "steps": 8, "width": 128, "height": 128, "text_tokens": 1,
        "applied": { "format": "q4_k_m", "fp8_compute": null, "compute_path": "gguf", "encoder_mode": "vl", "ae_dtype": "float32" },
        "vram_step": "auto", "ram_step": "auto", "vram_step_effective": "half", "ram_step_effective": "run",
        "degraded": false, "degrade_reason": null
    });
    assert!(parse_ref_edit_answer_fields(&MINIMAL, &header, [128, 128]).is_ok());
    assert_eq!(parse_ref_edit_answer_fields(&FLUX3, &header, [128, 128]).err(), Some("encoder_mode"), "a FLUX.3 run never answers `vl`");
    let mut other_steps = header;
    other_steps["steps"] = json!(9);
    assert_eq!(parse_ref_edit_answer_fields(&MINIMAL, &other_steps, [128, 128]).err(), Some("steps"));
}

/// The whole panel and a poll run with every capability off: no panic, no job started.
#[test]
fn the_panel_and_the_poll_run_without_any_capability() {
    let _locale = english();
    let mut engine = ReferenceEditEngine::at_rest(&MINIMAL);
    let ctx = egui::Context::default();
    ctx.run_ui(egui::RawInput::default(), |ui| assert_eq!(engine.draw_parameters(ui, ParametersCtx::NO_MARKS), ParametersRequest::default(), "the engine asks nothing of the host's marks")).drop_without_applying_deltas();
    assert!(matches!(engine.poll(&ctx), EnginePoll::Idle));
    assert!(!engine.pipeline_busy());
    assert!(engine.status_rx.is_none(), "the backend is down: nothing asked");
}

/// The same frame with FLUX.3's every capability on, for the salts and the sections it reaches.
#[test]
fn the_panel_runs_with_every_capability() {
    let _locale = english();
    let mut engine = ReferenceEditEngine::at_rest(&FLUX3);
    let ctx = egui::Context::default();
    ctx.run_ui(egui::RawInput::default(), |ui| assert_eq!(engine.draw_parameters(ui, ParametersCtx::NO_MARKS), ParametersRequest::default(), "the engine asks nothing of the host's marks")).drop_without_applying_deltas();
    assert_eq!(engine.mask_layers()[0].label_key, FLUX3.mask_label_key);
}
