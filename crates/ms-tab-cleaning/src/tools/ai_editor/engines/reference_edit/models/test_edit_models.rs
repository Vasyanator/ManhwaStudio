/*
File: cleaning/tools/ai_editor/engines/reference_edit/models/test_edit_models.rs

Purpose:
`cfg(test)` only: what must hold for the Fibo 2.0 Edit Turbo and Qwen Image 2.1 Turbo descriptors,
each test walking both through one table of their catalog functions: the fixed names, the frame,
the format tables against the config vocabulary, the catalog seams, the wire key set against the
backend's `FIELDS`, the catalog keys and texts in en and ru, the licence line, and the `.status`
life of an engine with a live backend (one request, no repaint loop).

Key items:
- `Model`, `models()`
*/

use super::*;
use super::edit_formats::{edit_dit_of, edit_encoder_of};
use crate::tools::region_edit_v2::geometry::check_size;
use ms_config::{EditDitFormat, EditEncoderFormat};
use ms_sysprobe::ai_models::external::ExternalSource;
use ms_sysprobe::ai_models::external_catalog::{
    FIBO2_EDIT_VISION, FIBO2_EDIT_VISION_PATH, QWEN_IMAGE21_VISION, QWEN_IMAGE21_VISION_PATH, fibo2_edit_dit_relative_path, fibo2_edit_dit_spec, fibo2_edit_encoder_relative_path,
    fibo2_edit_encoder_spec, fibo2_edit_package_specs, qwen_image21_dit_relative_path, qwen_image21_dit_spec, qwen_image21_encoder_relative_path, qwen_image21_encoder_spec,
    qwen_image21_package_specs,
};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The keys every `cleaning.tools.<id>.*` namespace holds, without placeholders.
const PLAIN_KEYS: [&str; 15] = [
    "catalog_download_hint", "licence_line", "mask_hint", "model_root_dialog_title", "model_root_placeholder", "package_folder_hint", "part_autoencoder", "prompt_hint", "prompt_tooltip",
    "source_mode_manual_hint", "steps_hint", "text_encoder_format_bf16_hint", "text_encoder_format_gguf_hint", "title", "unload_hint",
];

/// The keys of those namespaces with the placeholders the code fills.
const PLACEHOLDER_KEYS: [(&str, &str); 6] = [
    ("model_components_missing_error", "{components}"),
    ("serialize_settings_error", "{err}"),
    ("settings_malformed_status", "{path}"),
    ("settings_save_blocked_error", "{err}"),
    ("settings_save_error", "{err}"),
    ("write_settings_error", "{err}"),
];

/// A text of [`EngineTexts`].
type ModelText = fn() -> &'static str;

/// One model with the catalog functions its descriptor binds, for the tests to compare against.
struct Model {
    desc: &'static EngineDescriptor,
    /// The file the autoencoder part is, under the package root.
    vae_path: &'static str,
    licence_url: &'static str,
    dit_spec: fn(EditDitFormat) -> &'static ExternalModelSpec,
    encoder_spec: fn(EditEncoderFormat) -> &'static ExternalModelSpec,
    bundle: fn(EditDitFormat, EditEncoderFormat) -> Vec<&'static ExternalModelSpec>,
    dit_path: fn(EditDitFormat) -> &'static str,
    encoder_path: fn(EditEncoderFormat) -> &'static str,
    vision: &'static ExternalModelSpec,
    vision_path: &'static str,
}

/// Both models.
fn models() -> [Model; 2] {
    [
        Model {
            desc: &FIBO2_EDIT,
            vae_path: "vae/flux2-vae.safetensors",
            licence_url: "https://creativecommons.org/licenses/by-nc/4.0/",
            dit_spec: fibo2_edit_dit_spec,
            encoder_spec: fibo2_edit_encoder_spec,
            bundle: fibo2_edit_package_specs,
            dit_path: fibo2_edit_dit_relative_path,
            encoder_path: fibo2_edit_encoder_relative_path,
            vision: &FIBO2_EDIT_VISION,
            vision_path: FIBO2_EDIT_VISION_PATH,
        },
        Model {
            desc: &QWEN_IMAGE21,
            vae_path: "vae/diffusion_pytorch_model.safetensors",
            licence_url: "https://huggingface.co/Qwen/Qwen-Image-2.1-Turbo/blob/main/LICENSE",
            dit_spec: qwen_image21_dit_spec,
            encoder_spec: qwen_image21_encoder_spec,
            bundle: qwen_image21_package_specs,
            dit_path: qwen_image21_dit_relative_path,
            encoder_path: qwen_image21_encoder_relative_path,
            vision: &QWEN_IMAGE21_VISION,
            vision_path: QWEN_IMAGE21_VISION_PATH,
        },
    ]
}

fn dit_row(format: EditDitFormat) -> FormatChoice {
    FormatChoice { wire: format.wire(), quant: format.quant_token() }
}

fn encoder_row(format: EditEncoderFormat) -> FormatChoice {
    FormatChoice { wire: format.wire(), quant: format.quant_token() }
}

/// One reference catalog as JSON.
fn catalog(tag: &str) -> Value {
    let (_, source) = ms_i18n::embedded_locales().iter().find(|(name, _)| *name == tag).unwrap_or_else(|| panic!("no embedded locale `{tag}`"));
    serde_json::from_str(source).unwrap_or_else(|error| panic!("locale `{tag}` is not valid JSON: {error}"))
}

/// The tables ARE the vocabulary, in its order, the rows map back, and both default to the GGUF
/// quants (`Q4_K_M`), the encoder one needing the vision file.
#[test]
fn the_format_tables_equal_the_config_vocabulary() {
    for Model { desc, .. } in models() {
        assert_eq!((desc.dit_formats)(), EditDitFormat::all().iter().copied().map(dit_row).collect::<Vec<_>>(), "{}", desc.id);
        assert_eq!((desc.encoder_formats)(), EditEncoderFormat::all().iter().copied().map(encoder_row).collect::<Vec<_>>(), "{}", desc.id);
        assert_eq!(desc.default_dit, dit_row(EditDitFormat::Q4KM));
        assert_eq!(desc.default_encoder, encoder_row(EditEncoderFormat::Q4KM));
    }
    for &format in EditDitFormat::all() {
        assert_eq!(edit_dit_of(dit_row(format)), format);
    }
    for &format in EditEncoderFormat::all() {
        assert_eq!(edit_encoder_of(encoder_row(format)), format);
    }
}

/// The "Fixed names" of `dev-docs/fibo_qwen_image/work_packages.md`, literally: a test that asked
/// the descriptor could not catch one drifting from the backend.
#[test]
fn the_fixed_names_are_pinned() {
    type Row = (&'static EngineDescriptor, &'static str, [&'static str; 3], usize, bool, u32, usize, u64, &'static str, &'static str);
    let rows: [Row; 2] = [
        (&FIBO2_EDIT, "fibo2_edit", ["inpaint.fibo2_edit", "inpaint.fibo2_edit.status", "inpaint.fibo2_edit.unload"], 0, false, 4, 16, 2_097_152, "fibo2_edit_settings.json", "Fibo-2.0-Edit-Turbo"),
        (&QWEN_IMAGE21, "qwen_image21", ["inpaint.qwen_image21", "inpaint.qwen_image21.status", "inpaint.qwen_image21.unload"], 9, true, 8, 32, 2_097_152, "qwen_image21_settings.json", "Qwen-Image-2.1-Turbo"),
    ];
    for (desc, id, methods, references, marks, steps, multiple, max_area, settings_file, directory) in rows {
        assert_eq!((desc.id, desc.large_model), (id, id));
        assert_eq!(desc.salt_stem, format!("cleaning_{id}"));
        assert_eq!([desc.methods.run, desc.methods.status, desc.methods.unload], methods);
        assert_eq!((desc.max_extra_references, desc.marks_reference), (references, marks));
        assert_eq!((desc.steps.min, desc.steps.max, desc.steps.default), (steps, steps, steps), "fixed");
        assert!(!desc.steps.is_range());
        let frame = desc.frame;
        assert_eq!((frame.multiple, frame.min_side, frame.max_area), (multiple, 128, Some(max_area)));
        let aspect = frame.aspect.expect("a symmetric limit");
        assert_eq!((aspect.max_w_over_h.to_bits(), aspect.max_h_over_w.to_bits()), (4.0_f32.to_bits(), 4.0_f32.to_bits()));
        assert_eq!((frame.max_side, frame.min_area), (None, None), "only grid, min side, max area, aspect");
        assert!(frame.sizes.is_empty());
        assert_eq!((desc.settings_path)().file_name().and_then(|name| name.to_str()), Some(settings_file));
        assert_eq!((desc.package_dir)().file_name().and_then(|name| name.to_str()), Some(directory));
        assert!(desc.sdcpp.is_none() && desc.prompt_library.is_none() && !desc.expert.any() && !desc.encoder_on_cpu_default, "{id}: PyTorch only, no capability");
        assert_eq!(desc.answer_encoder_modes, ["vl", "text"], "{id}: `text` when no image went to the encoder");
        assert_eq!(desc.encoder_images, Some(EncoderImageCaps { default_on: true }), "{id}: both switches on, as trained");
    }
}

/// The frames answer at their edges: the area cap, the grid, the side and the aspect.
#[test]
fn the_frames_answer_at_their_edges() {
    let valid = |desc: &EngineDescriptor, w: usize, h: usize| check_size(w, h, &desc.frame).is_none();
    assert!(valid(&FIBO2_EDIT, 128, 128) && valid(&FIBO2_EDIT, 144, 128), "the 16 grid");
    assert!(valid(&FIBO2_EDIT, 2048, 1024), "exactly the area cap");
    assert!(!valid(&FIBO2_EDIT, 2064, 1024), "above the area cap");
    assert!(!valid(&FIBO2_EDIT, 136, 128) && !valid(&FIBO2_EDIT, 112, 128), "off the grid, below the side");
    assert!(!valid(&FIBO2_EDIT, 640, 144), "steeper than 4:1");
    assert!(valid(&QWEN_IMAGE21, 128, 128) && valid(&QWEN_IMAGE21, 160, 128), "the 32 grid");
    assert!(valid(&QWEN_IMAGE21, 2048, 1024), "exactly the area cap");
    assert!(!valid(&QWEN_IMAGE21, 2080, 1024), "above the area cap");
    assert!(!valid(&QWEN_IMAGE21, 144, 128), "the Fibo grid is off this one");
    assert!(!valid(&QWEN_IMAGE21, 640, 128), "steeper than 4:1");
}

/// The params are EXACTLY `FIELDS` of the backend's `inpaint/<id>/wire.py` (`PROTOCOL.md`), which
/// refuses any other key by name — the shared eleven, `region_to_encoder` for both, and
/// `references_to_encoder` for Qwen alone (Fibo takes no other reference); every DiT candidate
/// carries its file, bf16 included, and a GGUF encoder candidate its vision file, all absolute
/// under the root.
#[test]
fn the_params_carry_exactly_the_backend_fields() {
    const SHARED: [&str; 11] = ["dit_formats", "encoder_on_cpu", "format", "prompt", "ram_step", "seed", "source_root", "text_encoder_format", "text_encoder_formats", "vram_step", "whole_region"];
    for Model { desc, dit_path, encoder_path, vision_path, .. } in models() {
        let root = (desc.package_dir)().to_string_lossy().to_string();
        let params = RefEditSettings::defaults_for(desc).normalized(desc).to_params(desc, false);
        let mut keys: Vec<&str> = params.as_object().expect("an object").keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut expected = SHARED.to_vec();
        expected.push("region_to_encoder");
        if desc.max_extra_references > 0 {
            expected.push("references_to_encoder");
        }
        expected.sort_unstable();
        assert_eq!(keys, expected, "{}", desc.id);
        assert_eq!(params["region_to_encoder"], json!(true), "{}: the region goes to the encoder by default", desc.id);
        // A GGUF encoder keeps the switches: its vision file lets the encoder see images.
        let gguf = RefEditSettings { region_to_encoder: false, references_to_encoder: true, ..RefEditSettings::defaults_for(desc) }.normalized(desc).to_params(desc, false);
        assert_eq!(gguf["text_encoder_format"], json!("q4_k_m"));
        assert_eq!(gguf["region_to_encoder"], json!(false), "{}: an off switch is sent as off", desc.id);
        assert_eq!((params["format"].as_str(), params["text_encoder_format"].as_str()), (Some("q4_k_m"), Some("q4_k_m")));
        assert_eq!(params["encoder_on_cpu"], json!(false));
        let dit = params["dit_formats"].as_array().expect("a list");
        assert_eq!(dit.len(), EditDitFormat::all().len());
        for (entry, &format) in dit.iter().zip(EditDitFormat::all()) {
            assert_eq!(entry["id"], json!(format.wire()));
            assert_eq!(entry["path"], json!(package_path(&root, dit_path(format))), "{entry}");
        }
        let encoders = params["text_encoder_formats"].as_array().expect("a list");
        let ggufs: Vec<EditEncoderFormat> = EditEncoderFormat::all().iter().copied().filter(|format| format.is_gguf()).collect();
        assert_eq!(encoders.len(), ggufs.len(), "bf16 is implicit");
        for (entry, format) in encoders.iter().zip(ggufs) {
            assert_eq!(entry["id"], json!(format.wire()));
            assert_eq!(entry["path"], json!(package_path(&root, encoder_path(format))));
            assert_eq!(entry["vision_path"], json!(package_path(&root, vision_path)));
        }
    }
}

/// A selection's bundle is the catalog's on either runtime argument, VAE, encoder base, DiT, encoder,
/// and the vision file exactly for a GGUF encoder; the row sizes are the catalog's, a GGUF encoder's
/// with its vision file.
#[test]
fn the_bundles_and_the_sizes_are_the_catalogs() {
    for Model { desc, dit_spec, encoder_spec, bundle, vision, .. } in models() {
        let id = desc.id;
        let dit_id = |format: EditDitFormat| if format.is_gguf() { format!("{id}_dit_gguf_{}", format.wire()) } else { format!("{id}_dit_bf16") };
        let encoder_id = |format: EditEncoderFormat| if format.is_gguf() { format!("{id}_encoder_gguf_{}", format.wire()) } else { format!("{id}_encoder_bf16") };
        for &dit in EditDitFormat::all() {
            assert_eq!((desc.dit_bytes)(dit_row(dit)), dit_spec(dit).total_bytes());
            for &encoder in EditEncoderFormat::all() {
                let mut expected = vec![format!("{id}_vae"), format!("{id}_encoder_base"), dit_id(dit), encoder_id(encoder)];
                if encoder.is_gguf() {
                    expected.push(format!("{id}_vision"));
                }
                for runtime in ImageEditRuntime::ALL {
                    let specs = (desc.bundle)(runtime, dit_row(dit), encoder_row(encoder));
                    assert_eq!(specs.iter().map(|spec| spec.id).collect::<Vec<_>>(), expected, "{runtime:?}");
                    assert_eq!(specs.iter().map(|spec| spec.id).collect::<Vec<_>>(), bundle(dit, encoder).iter().map(|spec| spec.id).collect::<Vec<_>>());
                }
            }
        }
        for &encoder in EditEncoderFormat::all() {
            let weights = encoder_spec(encoder).total_bytes();
            let expected = if encoder.is_gguf() { weights + vision.total_bytes() } else { weights };
            assert_eq!((desc.encoder_bytes)(encoder_row(encoder)), expected, "{encoder:?}");
        }
        assert_eq!(desc.encoder_vision_path, Some("text_encoder_gguf/mmproj-BF16.gguf"));
    }
}

/// `repo` is a repository of the bundle, and no spec is gated: the panel owes no token row.
#[test]
fn the_named_repository_is_the_bundles_and_nothing_is_gated() {
    for Model { desc, .. } in models() {
        let mut settings = RefEditSettings::defaults_for(desc);
        let default_bundle = ref_edit_catalog_bundle(desc, &settings);
        settings.format = "bf16".to_string();
        settings.text_encoder_format = "bf16".to_string();
        let bf16_bundle = ref_edit_catalog_bundle(desc, &settings);
        assert!(catalog_gated_repos_missing(&default_bundle, |_| false).is_empty() && catalog_gated_repos_missing(&bf16_bundle, |_| false).is_empty());
        let repos: Vec<&str> = default_bundle.iter().chain(&bf16_bundle).filter_map(|spec| if let ExternalSource::HuggingFace { repo_id, .. } = spec.source { Some(repo_id) } else { None }).collect();
        assert!(repos.contains(&desc.repo), "{}: {repos:?}", desc.id);
    }
}

/// Every key of the two namespaces and the descriptor's closures agree: both reference catalogs carry
/// each key with its placeholder, and each text the descriptor hands out is its own namespace's.
#[test]
fn the_reference_catalogs_carry_every_key_of_both_models() {
    let _locale = english();
    for Model { desc, .. } in models() {
        for tag in ["en", "ru"] {
            let texts = catalog(tag);
            for key in PLAIN_KEYS {
                let text = texts[format!("cleaning.tools.{}.{key}", desc.id)].as_str().unwrap_or_else(|| panic!("locale `{tag}` lacks `{}.{key}`", desc.id));
                assert!(!text.trim().is_empty(), "{tag}: {key}");
            }
            for (key, placeholder) in PLACEHOLDER_KEYS {
                let text = texts[format!("cleaning.tools.{}.{key}", desc.id)].as_str().unwrap_or_else(|| panic!("locale `{tag}` lacks `{}.{key}`", desc.id));
                assert!(text.contains(placeholder), "{tag}: {key}");
            }
        }
        let en = catalog("en");
        let texts = &desc.texts;
        let plain: [(&str, ModelText); 12] = [
            ("title", texts.title),
            ("model_root_dialog_title", texts.dialog_title),
            ("package_folder_hint", texts.package_hint),
            ("catalog_download_hint", texts.download_hint),
            ("prompt_tooltip", texts.prompt_tooltip),
            ("prompt_hint", texts.prompt_hint),
            ("steps_hint", texts.steps_hint),
            ("source_mode_manual_hint", texts.manual_hint),
            ("unload_hint", texts.unload_hint),
            ("mask_hint", texts.mask_hint),
            ("part_autoencoder", texts.autoencoder_part),
            ("model_root_placeholder", texts.model_root_placeholder),
        ];
        for (key, text) in plain {
            assert_eq!(json!(text()), en[format!("cleaning.tools.{}.{key}", desc.id)], "{key}");
        }
        assert_eq!(json!((texts.gguf_encoder_hint)()), en[format!("cleaning.tools.{}.text_encoder_format_gguf_hint", desc.id)]);
        assert_eq!(json!((texts.bf16_encoder_hint)()), en[format!("cleaning.tools.{}.text_encoder_format_bf16_hint", desc.id)]);
        for (kind, key) in [
            (SettingsText::SaveFailed, "settings_save_error"),
            (SettingsText::SaveBlocked, "settings_save_blocked_error"),
            (SettingsText::MovedAside, "settings_malformed_status"),
            (SettingsText::SerializeFailed, "serialize_settings_error"),
            (SettingsText::WriteFailed, "write_settings_error"),
        ] {
            let spelled = en[format!("cleaning.tools.{}.{key}", desc.id)].as_str().expect("a text").replace("{err}", "D").replace("{path}", "D");
            assert_eq!((texts.settings_error)(kind, &"D"), spelled, "{key}");
        }
        let spelled = en[format!("cleaning.tools.{}.model_components_missing_error", desc.id)].as_str().expect("a text").replace("{components}", "C");
        assert_eq!((texts.components_missing)("C"), spelled);
    }
}

/// The word FLUX is in no text of these models, en or ru, the prompt that travels included. The one
/// exception is a real file name of the Fibo package, spelled lower-case, removed here on purpose.
#[test]
fn no_text_of_these_models_speaks_of_flux() {
    for Model { desc, .. } in models() {
        assert!(!desc.default_prompt.to_lowercase().contains("flux"));
        for tag in ["en", "ru"] {
            let texts = catalog(tag);
            let keys = PLAIN_KEYS.iter().copied().chain(PLACEHOLDER_KEYS.iter().map(|(key, _)| *key));
            for key in keys {
                let text = texts[format!("cleaning.tools.{}.{key}", desc.id)].as_str().expect("a text");
                assert!(!text.replace("flux2-vae.safetensors", "").to_lowercase().contains("flux"), "{tag}: {}.{key}: {text}", desc.id);
            }
        }
    }
}

/// The part and the folder texts spell the package's own files; the GGUF hover names the vision
/// file (FLUX.3's sentence about a text-only encoder would be false here).
#[test]
fn the_package_texts_name_the_packages_own_files() {
    for Model { desc, vae_path, dit_path, .. } in models() {
        for tag in ["en", "ru"] {
            let texts = catalog(tag);
            let text = |key: &str| texts[format!("cleaning.tools.{}.{key}", desc.id)].as_str().expect("a text").to_string();
            for key in ["part_autoencoder", "model_root_placeholder", "package_folder_hint"] {
                assert!(text(key).contains(vae_path), "{tag}: {key}");
            }
            assert!(text("model_root_placeholder").contains("text_encoder"));
            assert!(text("package_folder_hint").contains(dit_path(EditDitFormat::Bf16)), "{tag}");
            assert!(text("text_encoder_format_gguf_hint").contains("mmproj"), "{tag}");
        }
    }
}

/// What each model's hints teach, in both languages, and the terms each licence line states.
#[test]
fn the_hints_teach_each_models_prompt_and_the_licence_is_non_commercial() {
    let en = catalog("en");
    let ru = catalog("ru");
    let text = |catalog: &Value, key: &str| catalog[key].as_str().expect("a text").to_string();
    assert!(text(&en, "cleaning.tools.fibo2_edit.prompt_hint").contains("finally shows, without saying where it is"));
    assert!(text(&ru, "cleaning.tools.fibo2_edit.prompt_hint").contains("в итоге видно в закрашенной области"));
    for key in ["cleaning.tools.fibo2_edit.prompt_hint", "cleaning.tools.fibo2_edit.prompt_tooltip", "cleaning.tools.fibo2_edit.mask_hint"] {
        assert!(!text(&en, key).contains("masked"), "{key}");
    }
    assert!(!FIBO2_EDIT.default_prompt.to_lowercase().contains("mask"));
    assert!(text(&en, "cleaning.tools.fibo2_edit.mask_hint").contains("finally shows"));
    assert!(text(&ru, "cleaning.tools.fibo2_edit.mask_hint").contains("в итоге"));
    assert!(QWEN_IMAGE21.default_prompt.contains("inside the red rectangle"));
    for key in ["cleaning.tools.qwen_image21.prompt_hint", "cleaning.tools.qwen_image21.prompt_tooltip", "cleaning.tools.qwen_image21.mask_hint"] {
        assert!(text(&en, key).contains("red rectangle around the painted area"), "{key}");
        assert!(text(&ru, key).contains("красный прямоугольник вокруг закрашенной области"), "{key}");
    }
    for Model { desc, licence_url, .. } in models() {
        let licence = desc.licence.as_ref().expect("a licence note");
        assert_eq!(licence.url, licence_url);
        assert!(text(&en, &format!("cleaning.tools.{}.licence_line", desc.id)).contains("non-commercial"));
        assert!(text(&ru, &format!("cleaning.tools.{}.licence_line", desc.id)).contains("некоммерческое"));
    }
}

/// The text a frame painted, one entry per galley.
fn painted_texts(engine: &mut ReferenceEditEngine, ctx: &egui::Context) -> Vec<String> {
    fn collect(shape: &egui::Shape, texts: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => texts.push(text.galley.text().to_string()),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, texts)),
            _ => {}
        }
    }
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| assert_eq!(engine.draw_parameters(ui, ParametersCtx::NO_MARKS), ParametersRequest::default()));
    let mut texts = Vec::new();
    for clipped in &output.shapes {
        collect(&clipped.shape, &mut texts);
    }
    std::mem::take(&mut output.shapes);
    output.drop_without_applying_deltas();
    texts
}

/// The licence line and its link are painted while «Установка модели» is folded, in both source
/// modes; FLUX.3 draws none. Neither model draws the references block.
#[test]
fn the_licence_line_is_visible_with_the_section_folded_in_both_modes() {
    let _locale = english();
    for Model { desc, .. } in models() {
        let mut engine = ReferenceEditEngine::at_rest(desc);
        let ctx = egui::Context::default();
        for mode in RefEditSourceMode::all() {
            engine.settings.source_mode = mode.wire().to_string();
            painted_texts(&mut engine, &ctx);
            let texts = painted_texts(&mut engine, &ctx);
            let line = (desc.licence.as_ref().expect("a note").line)();
            assert!(texts.iter().any(|text| text == line), "{}: {mode:?}: {texts:?}", desc.id);
            assert!(texts.iter().any(|text| text == t!("cleaning.tools.reference_edit.licence_text_link")), "{mode:?}");
            assert!(!texts.iter().any(|text| text == t!("cleaning.tools.reference_edit.download_destination_label")), "{mode:?}: the section is folded");
        }
    }
    let mut flux3 = ReferenceEditEngine::at_rest(&FLUX3);
    let ctx = egui::Context::default();
    painted_texts(&mut flux3, &ctx);
    assert!(!painted_texts(&mut flux3, &ctx).iter().any(|text| text == t!("cleaning.tools.reference_edit.licence_text_link")));
}

/// A document of any age reads this model's own defaults: no fp8r from FLUX.3's document shape, an
/// fp8r in the file falls back on the wire and stays stored.
#[test]
fn a_document_reads_the_models_own_defaults() {
    for Model { desc, .. } in models() {
        let defaults = RefEditSettings::defaults_for(desc);
        assert!(!serde_json::to_string(&defaults).expect("serializes").contains("fp8r"));
        assert_eq!(settings_from_json(&json!({}), desc).expect("loads"), defaults);
        assert_eq!(defaults.normalized(desc), defaults, "the defaults are already normal");
        let foreign = settings_from_json(&json!({ "format": "fp8r", "steps": 30 }), desc).expect("loads");
        assert_eq!(foreign.format, "fp8r", "the stored text is kept");
        assert_eq!(foreign.normalized(desc).format, desc.default_dit.wire);
        assert_eq!(foreign.normalized(desc).steps, desc.steps.default);
    }
}

/// A run answer in the backend's documented shape parses: bf16 native, a GGUF id through `gguf`, the
/// AE dtype either way; a stale fp8 path or another step count is refused.
#[test]
fn the_run_answers_of_the_protocol_parse() {
    for Model { desc, .. } in models() {
        let answer = |format: &str, compute_path: &str, ae_dtype: &str| {
            json!({
                "image_len": 1, "seed": 1, "steps": desc.steps.default, "width": 128, "height": 128, "text_tokens": 1,
                "applied": { "format": format, "fp8_compute": null, "compute_path": compute_path, "encoder_mode": "vl", "ae_dtype": ae_dtype },
                "vram_step": "auto", "ram_step": "auto", "vram_step_effective": "half", "ram_step_effective": "run",
                "degraded": false, "degrade_reason": null
            })
        };
        for (format, path, dtype) in [("bf16", "native", "float32"), ("q4_k_m", "gguf", "float32"), ("q8_0", "gguf", "bfloat16")] {
            assert!(parse_ref_edit_answer_fields(desc, &answer(format, path, dtype), [128, 128]).is_ok(), "{format}");
        }
        let mut text_only = answer("q4_k_m", "gguf", "float32");
        text_only["applied"]["encoder_mode"] = json!("text");
        assert!(parse_ref_edit_answer_fields(desc, &text_only, [128, 128]).is_ok(), "{}: a run with no image in the encoder answers `text`", desc.id);
        let mut flux3_mode = answer("q4_k_m", "gguf", "float32");
        flux3_mode["applied"]["encoder_mode"] = json!("vl_refs");
        assert_eq!(parse_ref_edit_answer_fields(desc, &flux3_mode, [128, 128]).err(), Some("encoder_mode"), "{}", desc.id);
        assert_eq!(parse_ref_edit_answer_fields(desc, &answer("fp8r", "native", "float32"), [128, 128]).err(), Some("format"));
        assert_eq!(parse_ref_edit_answer_fields(desc, &answer("q8_0", "native", "float32"), [128, 128]).err(), Some("compute_path"));
        let mut other_steps = answer("bf16", "native", "float32");
        other_steps["steps"] = json!(desc.steps.default + 1);
        assert_eq!(parse_ref_edit_answer_fields(desc, &other_steps, [128, 128]).err(), Some("steps"));
    }
}

/// The marks follow the reference capability, the picker asks Torch, the forecast names the adapter
/// and the fixed step count with the region first.
#[test]
fn the_engine_contract_follows_the_descriptor() {
    let fibo = ReferenceEditEngine::at_rest(&FIBO2_EDIT);
    assert_eq!(fibo.marks_support(), MarksSupport::OVERLAY_ONLY);
    let qwen = ReferenceEditEngine::at_rest(&QWEN_IMAGE21);
    assert_eq!(qwen.marks_support(), MarksSupport::new(MarksMode::SeparateReference).with(MarksMode::OverlayOnRegion));
    for Model { desc, .. } in models() {
        let engine = ReferenceEditEngine::at_rest(desc);
        assert_eq!(engine.ai_requirement(), Some(AiRequirement::Torch));
        assert!(engine.requires_torch());
        assert_eq!(engine.constraints().multiple, desc.frame.multiple);
        let question = ReferenceEditEngine::profiles_request(desc, &engine.settings, &engine.references, false, [512, 256]);
        assert_eq!(question.model, desc.id);
        assert_eq!(question.steps, Some(desc.steps.default));
        assert_eq!(question.format.as_deref(), Some("q4_k_m"));
        assert_eq!(question.references, vec![[512, 256]]);
    }
}

/// `.status` calls answered by [`fake_status`] since the test began.
static STATUS_CALLS: AtomicUsize = AtomicUsize::new(0);

/// A finished `.status` of the protocol's shape: every format present, nothing cached, nothing
/// resident (the fields the two models answer as constants included).
fn fake_status(desc: &EngineDescriptor, params: Value) -> Result<RefEditStatus, String> {
    STATUS_CALLS.fetch_add(1, Ordering::SeqCst);
    let dit: Map<String, Value> = (desc.dit_formats)().iter().map(|format| (format.wire.to_string(), json!({ "available": true, "reason": null, "dit_bytes": 1 }))).collect();
    let encoders: Map<String, Value> = (desc.encoder_formats)().iter().map(|format| (format.wire.to_string(), json!({ "available": true, "reason": null, "bytes": 1 }))).collect();
    let header = json!({
        "available": true, "reason": null, "formats": dit, "ae_present": true, "text_encoder_formats": encoders, "text_encoder_present": true,
        "prompt_cached": false, "prompt_cache_entry": null, "loaded": false, "ready": false, "device": "cuda:0", "model_key": null, "variant": null,
        "fp8_compute": null, "compute_path": null, "vram_step": "auto", "ram_step": "auto", "degraded": false, "last_error": null, "dit_device": null, "encoder_resident": null,
    });
    Ok(RefEditStatus { prompt_cache_asked_about: params.get("prompt").and_then(Value::as_str).map(str::to_string), ..parse_ref_edit_status(&header) })
}

/// One frame the host's order: `poll`, then the panel. Returns the delay egui would repaint after.
fn host_frame(engine: &mut ReferenceEditEngine, ctx: &egui::Context) -> Duration {
    let output = ctx.run_ui(egui::RawInput::default(), |ui| {
        assert!(matches!(engine.poll(ui.ctx()), EnginePoll::Idle));
        assert_eq!(engine.draw_parameters(ui, ParametersCtx::NO_MARKS), ParametersRequest::default());
    });
    let delay = output.viewport_output.get(&egui::ViewportId::ROOT).expect("the root viewport").repaint_delay;
    output.drop_without_applying_deltas();
    delay
}

/// With a live backend an engine asks `.status` once and, the answer in, stays quiet: no second
/// request, nothing re-armed, no repaint request of its own, the model reads ready. A descriptor's
/// `None` capabilities must not leave a flag up that a frame would act on.
#[test]
fn a_finished_status_answer_ends_the_questions_and_the_repaints() {
    let _locale = english();
    for Model { desc, .. } in models() {
        STATUS_CALLS.store(0, Ordering::SeqCst);
        let mut engine = ReferenceEditEngine::at_rest(desc);
        engine.status_fetch = fake_status;
        engine.settings_loaded = true;
        engine.set_backend_available(true);
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while engine.status.is_none() {
            assert!(Instant::now() < deadline, "{}: the answer never landed", desc.id);
            host_frame(&mut engine, &ctx);
            std::thread::yield_now();
        }
        // The first frames may animate the panel's own widgets; a loop would never settle.
        for _ in 0..60 {
            host_frame(&mut engine, &ctx);
        }
        for _ in 0..5 {
            assert_eq!(host_frame(&mut engine, &ctx), Duration::MAX, "{}: something keeps repainting", desc.id);
        }
        assert_eq!(STATUS_CALLS.load(Ordering::SeqCst), 1, "{}: one question", desc.id);
        assert!(!engine.status_wanted && engine.status_rx.is_none());
        assert_eq!(engine.status_error, None);
        assert_eq!(engine.model_readiness(), RefEditModelReadiness::Ready);
        assert_eq!(engine.prompt_cache_state(), Some(false));
        assert!(!engine.dirty, "nothing to save");
    }
}
