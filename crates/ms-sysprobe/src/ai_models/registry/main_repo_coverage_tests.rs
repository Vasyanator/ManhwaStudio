/*
File: crates/ms-sysprobe/src/ai_models/registry/main_repo_coverage_tests.rs

Purpose:
Coverage tests of the model tree against its two sources of truth, the pinned catalog
(`all_specs()`) and the main-repository file tables: every spec id in exactly one leaf, every
repository path in exactly one entry, unique ids, resolving dependencies, and the FLUX bundles'
runtimes and dependencies against the catalog's own bundle lookups, and the placement of
the rows the display relies on. Also the embedded size
listing `main_repo_manifest.json`.

Notes:
- Pure data: no filesystem, no network.
*/

use std::collections::{BTreeMap, BTreeSet};

use ms_config::{EditDitFormat, EditEncoderFormat, Flux1FillQuant, Flux2EncoderSource, Flux2Variant, Flux2WeightAxis, Flux2WeightFormat, Flux3DitFormat, Flux3EncoderFormat, ImageEditRuntime};

use super::*;
use crate::ai_models::external_catalog::{Flux2TransformerLayout, all_specs, fibo2_edit_package_specs, flux1_fill_gguf_spec, flux2_klein_package_specs_for, flux3_klein_package_specs_for, qwen_image21_package_specs, zits_bundle};
use crate::ai_models::{MAIN_REPO_MANIFEST, parse_main_repo_manifest};

/// Every pinned spec the tree references, one per leaf.
fn pinned_leaves() -> Vec<(&'static LeafEntry, &'static ExternalModelSpec)> {
    all_leaves()
        .filter_map(|leaf| match leaf.artifact {
            Artifact::Pinned(spec) => Some((leaf, spec)),
            Artifact::MainRepo(_) | Artifact::Reline | Artifact::Waifu2x => None,
        })
        .collect()
}

/// Adds `entry` and everything it requires to `entries`, keyed by id; one id must mean one entry.
fn collect_entry(entry: &'static MainRepoEntry, entries: &mut BTreeMap<&'static str, &'static MainRepoEntry>) {
    if let Some(known) = entries.insert(entry.id, entry) {
        assert_eq!(known, entry, "two entries named {}", entry.id);
    }
    entry.requires.iter().for_each(|required| collect_entry(required, entries));
}

/// Every main-repository entry the tree reaches, through leaves and `requires`.
fn main_repo_entries() -> Vec<&'static MainRepoEntry> {
    let mut entries = BTreeMap::new();
    for leaf in all_leaves() {
        match leaf.artifact {
            Artifact::MainRepo(entry) => {
                assert_eq!(leaf.id, entry.id);
                collect_entry(entry, &mut entries);
            }
            Artifact::Pinned(_) | Artifact::Reline | Artifact::Waifu2x => {}
        }
    }
    entries.into_values().collect()
}

#[test]
fn every_catalog_spec_is_in_exactly_one_leaf() {
    let mut in_tree = pinned_leaves().iter().map(|(_, spec)| spec.id).collect::<Vec<_>>();
    let mut in_catalog = all_specs().iter().map(|spec| spec.id).collect::<Vec<_>>();
    in_tree.sort_unstable();
    in_catalog.sort_unstable();
    assert_eq!(in_tree, in_catalog);
    for (leaf, spec) in pinned_leaves() {
        assert_eq!(leaf.id, spec.id);
        assert!(all_specs().into_iter().any(|listed| std::ptr::eq(listed, spec)), "{} is a copy of the catalog's spec", spec.id);
    }
}

#[test]
fn ids_are_unique() {
    let leaves = all_leaves().map(|leaf| leaf.id).collect::<Vec<_>>();
    assert_eq!(leaves.iter().collect::<BTreeSet<_>>().len(), leaves.len());
    let models = all_models().iter().map(|model| model.id).collect::<Vec<_>>();
    assert_eq!(models.iter().collect::<BTreeSet<_>>().len(), models.len());
    for model in all_models() {
        let parts = model.parts.iter().map(|part| part.id).collect::<Vec<_>>();
        assert_eq!(parts.iter().collect::<BTreeSet<_>>().len(), parts.len(), "{}", model.id);
    }
}

#[test]
fn leaf_finds_by_id_only() {
    assert_eq!(leaf("aot").map(|found| found.artifact), Some(Artifact::MainRepo(&AOT)));
    assert!(leaf("baberu_ocr").is_some());
    assert!(leaf("lama_v2_config").is_none(), "the shared config is not a choice of its own");
    assert!(leaf("no_such_leaf").is_none());
}

#[test]
fn every_dependency_resolves_to_another_leaf() {
    for entry in all_leaves() {
        for dependency in entry.depends_on {
            assert!(*dependency != entry.id, "{} depends on itself", entry.id);
            assert!(leaf(dependency).is_some(), "{} depends on unknown {dependency}", entry.id);
        }
    }
}

#[test]
fn every_leaf_names_distinct_runtimes() {
    for leaf in all_leaves() {
        assert!(!leaf.runtimes.is_empty(), "{}", leaf.id);
        let distinct = leaf.runtimes.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(distinct.len(), leaf.runtimes.len(), "{}", leaf.id);
    }
}

#[test]
fn every_main_repo_file_appears_exactly_once() {
    let entries = main_repo_entries();
    // 11 Paddle languages + detector + 2 MangaOCR + CTD + AOT + 4 LaMa-v2 + config + MPE.
    assert_eq!(entries.len(), 22);
    let files = entries.iter().flat_map(|entry| entry.files).collect::<Vec<_>>();
    let distinct = files.iter().collect::<BTreeSet<_>>();
    assert_eq!(distinct.len(), files.len());
}

#[test]
fn a_pinned_entry_is_one_file_without_requires() {
    for entry in main_repo_entries().into_iter().filter(|entry| entry.pin.is_some()) {
        assert_eq!(entry.files.len(), 1, "{}", entry.id);
        assert!(entry.requires.is_empty(), "{}", entry.id);
    }
    assert_eq!(LAMA_MPE.pin, Some(FilePin { size: LAMA_MPE_SIZE, sha256: LAMA_MPE_SHA256 }));
}

#[test]
fn requires_come_first_in_download_order() {
    assert_eq!(LAMA_BEST.files_with_requires(), ["Torch/LaMa/config.yaml", "Torch/LaMa/models/best.ckpt"]);
    assert_eq!(
        PADDLE_LANGUAGES[0].entry.files_with_requires(),
        [
            "ONNX/PaddleOCR/detection/v5/config.json",
            "ONNX/PaddleOCR/detection/v5/det.onnx",
            "ONNX/PaddleOCR/languages/english/config.json",
            "ONNX/PaddleOCR/languages/english/dict.txt",
            "ONNX/PaddleOCR/languages/english/rec.onnx",
        ]
    );
}

#[test]
fn paddle_language_paths_are_files_of_their_entry() {
    for language in &PADDLE_LANGUAGES {
        assert!(language.entry.files.contains(&language.rec), "{}", language.key);
        assert!(language.entry.files.contains(&language.dict), "{}", language.key);
        assert!(language.rec.contains(&format!("/{}/", language.dir_name)), "{}", language.key);
    }
}

/// The ids of a bundle.
fn bundle_ids(bundle: &[&'static ExternalModelSpec]) -> BTreeSet<&'static str> {
    bundle.iter().map(|spec| spec.id).collect()
}

/// Asserts every spec of `bundle` declares `runtime` and, for the PyTorch bundle, that the
/// bundle holds every dependency of its leaves. The sd.cpp bundles deliberately leave out
/// configs only the backend reads, so their leaves' dependencies are not all in them.
fn assert_bundle_agrees(runtime: ImageEditRuntime, bundle: &[&'static ExternalModelSpec]) {
    let needed = match runtime {
        ImageEditRuntime::PyTorch => ModelRuntime::PythonBackend,
        ImageEditRuntime::SdCpp => ModelRuntime::SdCpp,
    };
    let ids = bundle_ids(bundle);
    for spec in bundle {
        let leaf = leaf(spec.id).expect("every spec is a leaf");
        assert!(leaf.runtimes.contains(&needed), "{} is in a {needed:?} bundle", spec.id);
        if runtime == ImageEditRuntime::PyTorch {
            assert!(leaf.depends_on.iter().all(|dependency| ids.contains(dependency)), "{} needs what its bundle lacks", spec.id);
        }
    }
}

#[test]
fn flux2_bundles_agree_with_the_leaves() {
    for runtime in ImageEditRuntime::ALL {
        for variant in Flux2Variant::all() {
            for &source in Flux2EncoderSource::offered_for(variant) {
                for &transformer in Flux2WeightFormat::offered_for(variant, Flux2WeightAxis::Transformer, source) {
                    for &encoder in Flux2WeightFormat::offered_for(variant, Flux2WeightAxis::TextEncoder, source) {
                        for layout in [Flux2TransformerLayout::Primary, Flux2TransformerLayout::LegacyDiffusers] {
                            assert_bundle_agrees(runtime, &flux2_klein_package_specs_for(runtime, variant, transformer, layout, source, encoder));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn flux3_bundles_agree_with_the_leaves() {
    for runtime in ImageEditRuntime::ALL {
        for &dit in Flux3DitFormat::offered_on(runtime) {
            for &encoder in Flux3EncoderFormat::all() {
                assert_bundle_agrees(runtime, &flux3_klein_package_specs_for(runtime, dit, encoder));
            }
        }
    }
}

#[test]
fn fibo2_edit_bundles_agree_with_the_leaves() {
    for &dit in EditDitFormat::all() {
        for &encoder in EditEncoderFormat::all() {
            assert_bundle_agrees(ImageEditRuntime::PyTorch, &fibo2_edit_package_specs(dit, encoder));
        }
    }
}

#[test]
fn qwen_image21_bundles_agree_with_the_leaves() {
    for &dit in EditDitFormat::all() {
        for &encoder in EditEncoderFormat::all() {
            assert_bundle_agrees(ImageEditRuntime::PyTorch, &qwen_image21_package_specs(dit, encoder));
        }
    }
}

/// The 4B object-removal LoRA is its own titled part of the 4B row, read by both runtimes and
/// needing the 4B base; the 9B row has no LoRA (it fits the 4B transformer only).
#[test]
fn the_4b_object_remove_lora_is_its_own_part_of_the_4b_row() {
    let part = |model_id: &str| all_models().iter().find(|model| model.id == model_id).and_then(|model| model.parts.iter().find(|part| part.id == "object_remove_lora"));
    let lora = part("flux2_klein_4b").expect("the 4B row lists the LoRA");
    assert_eq!(lora.name_key, Some("settings.models.part.object_remove_lora"));
    assert_eq!(lora.leaves.iter().map(|leaf| leaf.id).collect::<Vec<_>>(), ["flux2_klein_4b_object_remove_lora"]);
    let leaf = &lora.leaves[0];
    assert_eq!(leaf.artifact, Artifact::Pinned(&catalog::FLUX2_KLEIN_4B_OBJECT_REMOVE_LORA));
    assert_eq!(leaf.runtimes, [ModelRuntime::PythonBackend, ModelRuntime::SdCpp].as_slice());
    assert_eq!(leaf.depends_on, ["flux2_klein_4b_base"].as_slice());
    assert_eq!(leaf.show, Show::Always);
    assert!(part("flux2_klein_9b").is_none());
}

/// A GGUF encoder is only the text half, so a delete of the vision file warns about it; the bf16
/// shards hold their own tower.
#[test]
fn only_a_gguf_encoder_depends_on_the_vision_file() {
    for (encoder, vision) in [("fibo2_edit_encoder", "fibo2_edit_vision"), ("qwen_image21_encoder", "qwen_image21_vision")] {
        assert!(leaf(&format!("{encoder}_bf16")).is_some_and(|found| !found.depends_on.contains(&vision)));
        for quant in ["q8_0", "q4_k_m"] {
            assert!(leaf(&format!("{encoder}_gguf_{quant}")).is_some_and(|found| found.depends_on.contains(&vision)), "{encoder} {quant}");
        }
    }
}

/// The licence of a non-commercial model is on its row, and the note of the files Fibo shares.
#[test]
fn the_edit_models_carry_their_licence_notes() {
    let notes = |id: &str| all_models().iter().find(|model| model.id == id).map(|model| model.model_deps);
    assert_eq!(notes("fibo2_edit"), Some(["settings.models.note.fibo_licence", "settings.models.note.fibo_shares_files"].as_slice()));
    assert_eq!(notes("qwen_image21"), Some(["settings.models.note.qwen_licence"].as_slice()));
}

#[test]
fn the_shipped_manifest_lists_only_registry_files() {
    let manifest = parse_main_repo_manifest(MAIN_REPO_MANIFEST).expect("main_repo_manifest.json parses");
    let files = main_repo_entries().into_iter().flat_map(|entry| entry.files).copied().collect::<BTreeSet<_>>();
    assert!(manifest.keys().all(|path| files.contains(path.as_str())), "a listed path is no registry file");
    assert!(files.iter().all(|path| manifest.contains_key(*path)), "a registry file is not listed");
}

/// The rows the catalog adds at runtime or per quant sit where the display expects them.
#[test]
fn flux1_fill_watermark_and_manga_torch_rows() {
    for &quant in Flux1FillQuant::all() {
        let spec = flux1_fill_gguf_spec(quant);
        assert_eq!(leaf(spec.id).map(|found| found.depends_on), Some(["flux1_fill_components"].as_slice()), "{}", spec.id);
    }
    let transformer = all_models().iter().find(|model| model.id == "flux1_fill").and_then(|model| model.parts.iter().find(|part| part.id == "transformer"));
    assert_eq!(transformer.map(|part| part.leaves.len()), Some(Flux1FillQuant::all().len()));
    assert_eq!(leaf("manga_base_torch").map(|found| found.runtimes), Some([ModelRuntime::PythonBackend].as_slice()));

    let watermark = all_models().iter().find(|model| model.id == "watermark_removal").expect("the runtime row is in the tree");
    assert_eq!(watermark.kind, ModelType::Other);
    let ids = watermark.parts.iter().flat_map(|part| part.leaves).map(|leaf| leaf.id).collect::<Vec<_>>();
    assert_eq!(ids, ["watermark_slbr_weights", "watermark_slbr_code", "watermark_wdnet_weights", "watermark_wdnet_code", "watermark_splitnet_weights", "watermark_splitnet_code"]);
    assert_eq!(leaf("watermark_wdnet_weights").map(|found| found.depends_on), Some(["watermark_wdnet_code"].as_slice()));
    let order = all_models().iter().map(|model| model.id).collect::<Vec<_>>();
    let detector = order.iter().position(|id| *id == "comic_text_detector");
    assert_eq!(order.iter().position(|id| *id == "watermark_removal"), detector.map(|index| index + 1));
}

/// ZITS and ZITS++ are two inpaint rows next to LaMa, read by the backend only; the ZITS
/// inpainter warns before one of its priors is deleted, and its leaves follow the catalog's bundle.
#[test]
fn zits_and_zits_pp_rows() {
    let row = |id: &str| all_models().iter().find(|model| model.id == id).unwrap_or_else(|| panic!("the {id} row"));
    let ids = |model: &ModelEntry| model.parts.iter().flat_map(|part| part.leaves).map(|leaf| leaf.id).collect::<Vec<_>>();
    let (zits, zits_pp) = (row("zits"), row("zits_pp"));
    assert_eq!((zits.kind, zits.name, zits_pp.kind, zits_pp.name), (ModelType::Inpaint, "ZITS", ModelType::Inpaint, "ZITS++"));
    assert_eq!(ids(zits), zits_bundle().map(|spec| spec.id));
    assert_eq!(ids(zits_pp), [catalog::ZITS_PP.id]);
    for leaf in zits.parts.iter().chain(zits_pp.parts).flat_map(|part| part.leaves) {
        assert_eq!(leaf.runtimes, [ModelRuntime::PythonBackend].as_slice(), "{}", leaf.id);
        assert_eq!(leaf.show, Show::Always, "{}", leaf.id);
    }
    assert_eq!(leaf("zits_ftr_hr").map(|found| found.depends_on), Some(["zits_lsm_hawp", "zits_tsr", "zits_ssu"].as_slice()));
    let order = all_models().iter().map(|model| model.id).collect::<Vec<_>>();
    let lama = order.iter().position(|id| *id == "lama");
    assert_eq!(order.iter().position(|id| *id == "zits"), lama.map(|index| index + 1));
    assert_eq!(order.iter().position(|id| *id == "zits_pp"), lama.map(|index| index + 2));
}
