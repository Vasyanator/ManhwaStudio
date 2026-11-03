/*
File: crates/ms-sysprobe/src/ai_models/external_catalog/edit_package_tests.rs

Purpose:
Catalog tests of the two reference-edit packages, Fibo 2.0 Edit Turbo and Qwen Image 2.1 Turbo, run
over one table so both are held to the same rules: validation, sources, per-spec totals, format
lookups, bundles, roles, the agreement of relative paths with `ms_config` and the spec files, the
on-disk layout `dev-docs/fibo_qwen_image/download_test_files.sh` writes, and the seed of Fibo's
files from a FLUX.3 klein install.

Notes:
- Sparse files in self-removing temp dirs: the probes under test are stat-only.
*/

use std::path::{Path, PathBuf};

use ms_config::{EditDitFormat, EditEncoderFormat};

use super::*;
use crate::ai_models::external::{unmarked_files_present, validate_spec};
use crate::ai_models::seed::reusable_bytes;

/// One package under test.
struct Package {
    /// Spec id prefix.
    key: &'static str,
    /// Package root relative to `side_models`.
    dir: &'static str,
    /// `ms_config`'s view of the root.
    config_dir: fn() -> PathBuf,
    /// The catalog list.
    specs: &'static [&'static ExternalModelSpec],
    /// The VAE, encoder base and vision specs.
    fixed: [&'static ExternalModelSpec; 3],
    /// The vision file relative to the package root.
    vision_path: &'static str,
    /// The lookups under test.
    dit_spec: fn(EditDitFormat) -> &'static ExternalModelSpec,
    encoder_spec: fn(EditEncoderFormat) -> &'static ExternalModelSpec,
    bundle: fn(EditDitFormat, EditEncoderFormat) -> Vec<&'static ExternalModelSpec>,
    dit_path: fn(EditDitFormat) -> &'static str,
    encoder_path: fn(EditEncoderFormat) -> &'static str,
    role: fn(&str) -> Option<EditSpecRole>,
}

/// Both packages.
fn packages() -> [Package; 2] {
    [
        Package {
            key: "fibo2_edit",
            dir: fibo2_edit::FIBO2_EDIT_DIR,
            config_dir: ms_config::fibo2_edit_dir,
            specs: &fibo2_edit::FIBO2_EDIT_SPECS,
            fixed: [&FIBO2_EDIT_VAE, &FIBO2_EDIT_ENCODER_BASE, &FIBO2_EDIT_VISION],
            vision_path: FIBO2_EDIT_VISION_PATH,
            dit_spec: fibo2_edit_dit_spec,
            encoder_spec: fibo2_edit_encoder_spec,
            bundle: fibo2_edit_package_specs,
            dit_path: fibo2_edit_dit_relative_path,
            encoder_path: fibo2_edit_encoder_relative_path,
            role: fibo2_edit_spec_role,
        },
        Package {
            key: "qwen_image21",
            dir: qwen_image21::QWEN_IMAGE21_DIR,
            config_dir: ms_config::qwen_image21_dir,
            specs: &qwen_image21::QWEN_IMAGE21_SPECS,
            fixed: [&QWEN_IMAGE21_VAE, &QWEN_IMAGE21_ENCODER_BASE, &QWEN_IMAGE21_VISION],
            vision_path: QWEN_IMAGE21_VISION_PATH,
            dit_spec: qwen_image21_dit_spec,
            encoder_spec: qwen_image21_encoder_spec,
            bundle: qwen_image21_package_specs,
            dit_path: qwen_image21_dit_relative_path,
            encoder_path: qwen_image21_encoder_relative_path,
            role: qwen_image21_spec_role,
        },
    ]
}

fn ids(specs: &[&'static ExternalModelSpec]) -> Vec<&'static str> {
    specs.iter().map(|spec| spec.id).collect()
}

/// Creates `path` as a sparse file of `size` bytes, with its parents.
fn create_sparse(path: &Path, size: u64) {
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    std::fs::create_dir_all(&parent).unwrap_or_else(|error| panic!("create {}: {error}", parent.display()));
    let handle = std::fs::File::create(path).unwrap_or_else(|error| panic!("create {}: {error}", path.display()));
    handle.set_len(size).unwrap_or_else(|error| panic!("set_len {}: {error}", path.display()));
}

/// Creates every file of `spec` under `root` at its exact pinned size.
fn create_sparse_files(root: &Path, spec: &ExternalModelSpec) {
    let dir = spec.local_dir(root);
    for file in spec.files {
        create_sparse(&join_relative(&dir, file.path), file.size);
    }
}

#[test]
fn every_spec_is_in_all_specs_valid_shared_and_ungated() {
    let all = all_specs();
    for package in packages() {
        let in_all: Vec<&str> = all.iter().map(|spec| spec.id).filter(|id| id.starts_with(package.key)).collect();
        assert_eq!(in_all, ids(package.specs));
        for spec in package.specs {
            assert!(validate_spec(spec).is_ok(), "{}", spec.id);
            assert_eq!(spec.layout, DirLayout::Shared, "{}", spec.id);
            assert!(spec.dir == package.dir || spec.dir.starts_with(&format!("{}/", package.dir)), "{}", spec.id);
            let ExternalSource::HuggingFace { revision, gated, .. } = spec.source else {
                panic!("{} is not a Hugging Face spec", spec.id);
            };
            assert_eq!(revision.len(), 40, "{}", spec.id);
            assert!(!gated, "{}", spec.id);
            assert!(spec.files.iter().all(|file| !file.path.contains("int8")), "{}: a format the backend cannot read", spec.id);
        }
    }
}

#[test]
fn totals_match_the_pinned_tables() {
    let expected: [(&ExternalModelSpec, u64); 22] = [
            (&FIBO2_EDIT_VAE, 336_211_292),
            (&FIBO2_EDIT_ENCODER_BASE, 11_499_994),
            (&FIBO2_EDIT_DIT_BF16, 16_452_934_194),
            (&FIBO2_EDIT_DIT_GGUF_Q8_0, 9_354_461_696),
            (&FIBO2_EDIT_DIT_GGUF_Q6_K, 7_519_023_616),
            (&FIBO2_EDIT_DIT_GGUF_Q5_K_M, 7_026_725_376),
            (&FIBO2_EDIT_DIT_GGUF_Q4_K_M, 6_234_374_656),
            (&FIBO2_EDIT_ENCODER_BF16, 8_875_784_086),
            (&FIBO2_EDIT_ENCODER_GGUF_Q8_0, 4_280_406_144),
            (&FIBO2_EDIT_ENCODER_GGUF_Q4_K_M, 2_497_281_664),
            (&FIBO2_EDIT_VISION, 839_326_368),
            (&QWEN_IMAGE21_VAE, 675_510_828),
            (&QWEN_IMAGE21_ENCODER_BASE, 11_499_960),
            (&QWEN_IMAGE21_DIT_BF16, 14_230_280_616),
            (&QWEN_IMAGE21_DIT_GGUF_Q8_0, 7_640_860_480),
            (&QWEN_IMAGE21_DIT_GGUF_Q6_K, 6_271_551_296),
            (&QWEN_IMAGE21_DIT_GGUF_Q5_K_M, 5_390_223_168),
            (&QWEN_IMAGE21_DIT_GGUF_Q4_K_M, 4_199_565_120),
            (&QWEN_IMAGE21_ENCODER_BF16, 17_534_407_271),
            (&QWEN_IMAGE21_ENCODER_GGUF_Q8_0, 8_709_519_456),
            (&QWEN_IMAGE21_ENCODER_GGUF_Q4_K_M, 5_027_784_800),
            (&QWEN_IMAGE21_VISION, 1_162_569_280),
    ];
    for (spec, total) in expected {
        assert_eq!(spec.total_bytes(), total, "{}", spec.id);
    }
}

/// Every format resolves to its own spec, named after it; only the three fixed specs stay.
#[test]
fn every_format_resolves_to_its_own_spec() {
    for package in packages() {
        let mut resolved: Vec<&str> = package.fixed.iter().map(|spec| spec.id).collect();
        for &format in EditDitFormat::all() {
            let spec = (package.dit_spec)(format);
            let kind = if format.is_gguf() { "gguf_" } else { "" };
            assert_eq!(spec.id, format!("{}_dit_{kind}{}", package.key, format.wire()));
            if let Some(quant) = format.quant_token() {
                assert!(spec.files.len() == 1 && spec.files[0].path.ends_with(&format!("-{quant}.gguf")), "{}", spec.id);
            }
            resolved.push(spec.id);
        }
        for &format in EditEncoderFormat::all() {
            let spec = (package.encoder_spec)(format);
            let kind = if format.is_gguf() { "gguf_" } else { "" };
            assert_eq!(spec.id, format!("{}_encoder_{kind}{}", package.key, format.wire()));
            if let Some(quant) = format.quant_token() {
                assert!(spec.files.len() == 1 && spec.files[0].path.ends_with(&format!("-{quant}.gguf")), "{}", spec.id);
            }
            resolved.push(spec.id);
        }
        let mut expected = ids(package.specs);
        expected.sort_unstable();
        resolved.sort_unstable();
        assert_eq!(resolved, expected);
    }
}

#[test]
fn roles_round_trip_for_every_spec() {
    for package in packages() {
        let [vae, base, vision] = package.fixed;
        for spec in package.specs {
            let back = match (package.role)(spec.id) {
                Some(EditSpecRole::Vae) => Some(vae),
                Some(EditSpecRole::EncoderBase) => Some(base),
                Some(EditSpecRole::Vision) => Some(vision),
                Some(EditSpecRole::Dit(format)) => Some((package.dit_spec)(format)),
                Some(EditSpecRole::Encoder(format)) => Some((package.encoder_spec)(format)),
                None => None,
            };
            assert_eq!(back.map(|back| back.id), Some(spec.id));
        }
        assert_eq!((package.role)("flux3_klein_base"), None);
        assert_eq!((package.role)(""), None);
    }
    assert_eq!(fibo2_edit_spec_role(QWEN_IMAGE21_VAE.id), None);
    assert_eq!(qwen_image21_spec_role(FIBO2_EDIT_VAE.id), None);
}

/// VAE, base, DiT, encoder; the vision file goes with a GGUF encoder and only with one.
#[test]
fn bundles_are_vae_base_dit_encoder_and_vision_for_a_gguf_encoder() {
    for package in packages() {
        let [vae, base, vision] = package.fixed;
        for &dit in EditDitFormat::all() {
            for &encoder in EditEncoderFormat::all() {
                let mut expected = vec![vae.id, base.id, (package.dit_spec)(dit).id, (package.encoder_spec)(encoder).id];
                if encoder.is_gguf() {
                    expected.push(vision.id);
                }
                assert_eq!(ids(&(package.bundle)(dit, encoder)), expected);
            }
        }
    }
}

/// The package-relative paths agree with the catalog files: joined onto the `ms_config` root they
/// name the spec's file (DiT, GGUF encoder, vision) or the folder of the spec (bf16 encoder).
#[test]
fn relative_paths_agree_with_the_config_dir_and_the_spec_files() {
    let side = ms_config::side_models_dir();
    for package in packages() {
        let root = (package.config_dir)();
        assert_eq!(root.strip_prefix(&side).ok(), Some(Path::new(package.dir)));
        let file_of = |spec: &ExternalModelSpec, wanted: &Path| spec.files.iter().any(|file| join_relative(&spec.local_dir(&side), file.path) == wanted);
        for &format in EditDitFormat::all() {
            let path = join_relative(&root, (package.dit_path)(format));
            let spec = (package.dit_spec)(format);
            assert!(file_of(spec, &path), "{}: {}", spec.id, path.display());
            assert!(path.extension().is_some_and(|ext| ext == if format.is_gguf() { "gguf" } else { "safetensors" }), "{}", path.display());
        }
        for &format in EditEncoderFormat::all() {
            let path = join_relative(&root, (package.encoder_path)(format));
            let spec = (package.encoder_spec)(format);
            if format.is_gguf() {
                assert!(file_of(spec, &path), "{}: {}", spec.id, path.display());
            } else {
                assert_eq!(path, root.join("text_encoder"));
                assert!(spec.files.iter().all(|file| join_relative(&spec.local_dir(&side), file.path).starts_with(&path)), "{}", spec.id);
            }
        }
        let [_, base, vision] = package.fixed;
        assert!(file_of(vision, &join_relative(&root, package.vision_path)), "{}", vision.id);
        // A GGUF encoder reads its configs and tokenizer from the bf16 folder.
        let encoder_dir = join_relative(&root, (package.encoder_path)(EditEncoderFormat::Bf16));
        for name in ["config.json", "tokenizer.json", "tokenizer_config.json", "preprocessor_config.json", "chat_template.json"] {
            assert!(file_of(base, &encoder_dir.join(name)), "{name}");
        }
    }
}

/// The exact paths `download_test_files.sh` writes, relative to `side_models`, are catalog files:
/// a test install is adopted, never downloaded again.
#[test]
fn the_download_script_layout_is_the_catalog_layout() {
    let side = Path::new("side");
    let catalog: Vec<PathBuf> = all_specs().iter().flat_map(|spec| spec.files.iter().map(|file| join_relative(&spec.local_dir(side), file.path))).collect();
    for path in [
        "Fibo-2.0-Edit-Turbo/vae/flux2-vae.safetensors",
        "Fibo-2.0-Edit-Turbo/text_encoder/config.json",
        "Fibo-2.0-Edit-Turbo/text_encoder/video_preprocessor_config.json",
        "Fibo-2.0-Edit-Turbo/text_encoder/model.safetensors.index.json",
        "Fibo-2.0-Edit-Turbo/text_encoder/model-00002-of-00002.safetensors",
        "Fibo-2.0-Edit-Turbo/text_encoder_gguf/Qwen3VL-4B-Instruct-Q4_K_M.gguf",
        "Fibo-2.0-Edit-Turbo/text_encoder_gguf/Qwen3VL-4B-Instruct-Q8_0.gguf",
        "Fibo-2.0-Edit-Turbo/text_encoder_gguf/mmproj-BF16.gguf",
        "Fibo-2.0-Edit-Turbo/transformer_gguf/turbo/fibo2_edit_turbo-Q4_K_M.gguf",
        "Fibo-2.0-Edit-Turbo/transformer_gguf/turbo/fibo2_edit_turbo-Q8_0.gguf",
        "Fibo-2.0-Edit-Turbo/diffusion_models/fibo2_edit_turbo_bf16.safetensors",
        "Qwen-Image-2.1-Turbo/vae/config.json",
        "Qwen-Image-2.1-Turbo/vae/diffusion_pytorch_model.safetensors",
        "Qwen-Image-2.1-Turbo/text_encoder/config.json",
        "Qwen-Image-2.1-Turbo/text_encoder/video_preprocessor_config.json",
        "Qwen-Image-2.1-Turbo/text_encoder/model.safetensors.index.json",
        "Qwen-Image-2.1-Turbo/text_encoder/model-00004-of-00004.safetensors",
        "Qwen-Image-2.1-Turbo/text_encoder_gguf/Qwen3VL-8B-Instruct-Q4_K_M.gguf",
        "Qwen-Image-2.1-Turbo/text_encoder_gguf/Qwen3VL-8B-Instruct-Q8_0.gguf",
        "Qwen-Image-2.1-Turbo/text_encoder_gguf/mmproj-BF16.gguf",
        "Qwen-Image-2.1-Turbo/transformer_gguf/qwen-image-2.1-turbo-Q4_K_M.gguf",
        "Qwen-Image-2.1-Turbo/transformer_gguf/qwen-image-2.1-turbo-Q8_0.gguf",
        "Qwen-Image-2.1-Turbo/diffusion_models/qwen_image_2.1_turbo_bf16.safetensors",
    ] {
        assert!(catalog.contains(&join_relative(side, path)), "{path}");
    }
}

/// A tree shaped like that install, with the `.cache` a command-line download leaves, reads as
/// present and unmarked for every spec: the adoption candidate.
#[test]
fn an_unmarked_install_is_adoptable_for_every_spec() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("temp dir: {error}"));
    let root = temp.path();
    for package in packages() {
        for spec in package.specs {
            assert!(!unmarked_files_present(root, spec), "{} on an empty root", spec.id);
            create_sparse_files(root, spec);
        }
        create_sparse(&join_relative(&join_relative(root, package.dir), ".cache/huggingface/download/x.metadata"), 12);
        for spec in package.specs {
            assert!(unmarked_files_present(root, spec), "{}", spec.id);
        }
    }
}

/// Seed proof: with FLUX.3's `ae.safetensors` on disk a download of Fibo's VAE transfers nothing.
#[test]
fn the_fibo_vae_is_reusable_from_a_flux3_install() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("temp dir: {error}"));
    let root = temp.path();
    let catalog = all_specs();
    assert_eq!(reusable_bytes(root, &FIBO2_EDIT_VAE, &catalog), 0, "nothing on disk yet");
    let [ae] = FIBO2_EDIT_VAE.files else { panic!("the VAE is one file") };
    create_sparse(&root.join("FLUX.3-image-klein").join("ae.safetensors"), ae.size);
    assert_eq!(reusable_bytes(root, &FIBO2_EDIT_VAE, &catalog), ae.size);
    assert_eq!(FIBO2_EDIT_VAE.total_bytes(), ae.size);
}

/// Everything but Fibo's own DiT and vision file holds the bytes of a FLUX.3 catalog file, so an
/// existing install prices and fetches only those. A change on either side shows here.
#[test]
fn fibo_shares_its_vae_and_encoder_with_flux3() {
    let flux3: Vec<&ExternalFile> = all_specs().into_iter().filter(|spec| spec.id.starts_with("flux3_klein_")).flat_map(|spec| spec.files).collect();
    for spec in [&FIBO2_EDIT_VAE, &FIBO2_EDIT_ENCODER_BASE, &FIBO2_EDIT_ENCODER_BF16, &FIBO2_EDIT_ENCODER_GGUF_Q8_0, &FIBO2_EDIT_ENCODER_GGUF_Q4_K_M] {
        for file in spec.files {
            assert!(flux3.iter().any(|twin| twin.size == file.size && twin.sha256 == file.sha256), "{}: {}", spec.id, file.path);
        }
    }
    assert_eq!(FIBO2_EDIT_ENCODER_GGUF_Q8_0.source, FLUX3_KLEIN_TEXT_ENCODER_GGUF_Q8_0.source, "one repository, one commit");
    let vision = FIBO2_EDIT_VISION.files[0];
    assert!(!flux3.iter().any(|twin| twin.sha256 == vision.sha256), "FLUX.3 reads no mmproj");
}
