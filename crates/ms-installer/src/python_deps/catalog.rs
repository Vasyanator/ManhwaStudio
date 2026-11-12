/*
File: crates/ms-installer/src/python_deps/catalog.rs

Purpose:
THE Python package list of the app and the rules that read it without looking at an
environment.

Main responsibilities:
- own `BASE_DEPENDENCIES` (every install) and `TORCH_DEPENDENCIES` (full installs, after the
  Torch stage); PyTorch itself is in neither (`torch/`);
- answer which specs an install type requires (`required_dependency_specs`);
- decide whether a spec's environment marker applies to this platform
  (`dependency_marker_matches_current_platform`, the two `platform_system` markers only).

Notes:
Pure data and pure functions: no I/O, no logging. The gitignored dev files
`requirements/base.txt` / `requirements/torch.txt` mirror the two lists spec for spec, guarded
by `tests::requirements_files_mirror_installer_lists`.
*/

use ms_config as config;

// THE Python package list of the app (installer, repair, update continuation and the
// `--check-venv` readiness check all read it): the base group for every install and the
// torch-dependent extras for full installs, PyTorch itself excluded (`torch/`). The dev files
// `requirements/base.txt` / `requirements/torch.txt` (gitignored) mirror these two lists spec for
// spec; `tests::requirements_files_mirror_installer_lists` fails on drift.
//
// A version specifier is a REQUIREMENT on existing environments too: a package installed at a
// version outside it counts as missing (`missing_specs_for_readiness`) and is reinstalled at the
// spec. Every spec must parse with `pip_spec::Requirement` (guarded by a test) and use only the
// markers `dependency_marker_matches_current_platform` understands.
pub(crate) const BASE_DEPENDENCIES: &[&str] = &[
    "cloakbrowser",
    "deep-translator",
    "jaconv",
    "numpy",
    "onnxruntime; platform_system != \"Windows\"",
    "onnxruntime-directml; platform_system == \"Windows\"",
    // The headless build, not `opencv-python`: surya-ocr pins `opencv-python-headless`,
    // easyocr and reline require it, and the backend never opens an OpenCV window. Two
    // distributions of the `cv2` module in one environment overwrite each other's files.
    "opencv-python-headless",
    "Pillow",
    "playwright",
    "pyclipper",
    "requests",
    "selenium",
    // Capped to the line the backend is tested on: remote-code and FLUX.3 klein text-encoder
    // code depend on its internal API (a fresh resolve of 5.x breaks `flux3_klein/text_encoder.py`).
    // 4.57 also caps huggingface-hub below 1.0 itself, so the hub needs no pin of its own.
    "transformers>=4.57.1,<4.58",
    // Backs the loopback-WebSocket fallback transport used when AF_UNIX is
    // unavailable (Windows). Kept unconditional: wsproto is a tiny pure-Python
    // package, so installing it everywhere avoids a Windows-only branch that would
    // otherwise have to stay in sync with the runtime transport selection.
    "wsproto",
];
pub(crate) const TORCH_DEPENDENCIES: &[&str] = &[
    // Empty-weights (meta-device) model construction of FLUX.2 / FLUX.3 klein
    // (`flux2_klein/large_model.py`, `flux3_klein/text_encoder.py`).
    "accelerate",
    // >=0.39 for Flux2KleinInpaintPipeline (added in 0.38); 0.40 is avoided on purpose because
    // it requires huggingface-hub>=1.23, which forces transformers 5.x.
    "diffusers>=0.39,<0.40",
    "easydict",
    // easyocr / surya-ocr are pinned to the versions whose weight layout the app-managed model
    // catalog mirrors (easyocr `config.py` file names + md5, Surya manifest checkpoints); a
    // version change needs the catalog (`ms_sysprobe::ai_models`) changed together.
    "easyocr==1.7.2",
    "einops",
    // GGUF checkpoint loading of FLUX Fill and the FLUX.2 / FLUX.3 klein GGUF weights
    // (`GGUFQuantizationConfig`, `gguf.quants`; diffusers imports it lazily). >=0.17 for the
    // QWEN3 tensor-name map the klein text-encoder GGUF path reads (tested with 0.17.1).
    "gguf>=0.17",
    "kornia",
    "manga-ocr",
    "omegaconf",
    "packaging",
    "pandas",
    // PaddleOCR-VL's tokenizer config sets `add_prefix_space`, which makes transformers 4.57
    // rebuild the fast tokenizer from `tokenizer.model`; that conversion needs both packages
    // (`ocr/paddle_vl.py`), and no other dependency installs them unconditionally.
    "protobuf",
    "pytorch-lightning",
    "PyYAML",
    "reline",
    // `skimage.feature.canny`: the edge prior of ZITS inpainting (`inpaint/zits/`).
    "scikit-image",
    // Paired with `protobuf` above: PaddleOCR-VL tokenizer conversion.
    "sentencepiece",
    "shapely",
    "surya-ocr==0.17.1",
    "tqdm",
];

/// Returns the full dependency spec list a working environment must provide for
/// `install_type`.
///
/// `Base` requires the base group; `Full` additionally requires the torch-dependent
/// extras. `None` (no recorded install type) is treated like `Base`: callers that
/// need a user decision must detect the missing install type themselves — this
/// function never guesses a *smaller* requirement than reality.
///
/// PyTorch itself is NOT in this list: its requirement is a version and flavour rule against
/// the recorded choice, which a version specifier alone cannot express. Callers checking a `Full`
/// environment must also consult [`crate::torch::installed_torch_is_current`].
///
/// The returned specs are raw dependency strings (they may carry version pins and
/// environment markers); filter them with [`super::missing_specs_for_readiness`].
#[must_use]
pub fn required_dependency_specs(
    install_type: config::AiInstallType,
) -> Vec<&'static str> {
    let mut required = BASE_DEPENDENCIES.to_vec();
    match install_type {
        config::AiInstallType::None | config::AiInstallType::Base => {}
        config::AiInstallType::Full => required.extend(TORCH_DEPENDENCIES.iter().copied()),
    }
    required
}

/// Whether `dep`'s PEP 508 environment marker applies to the platform this binary
/// runs on.
///
/// Supported markers — the only ones used by [`BASE_DEPENDENCIES`] and
/// [`TORCH_DEPENDENCIES`] — are exactly `platform_system == "Windows"` and
/// `platform_system != "Windows"`. A dependency with NO marker, or with any marker
/// this function does not recognize, is reported as applying to the current platform.
///
/// That fail-open direction is deliberate: an unrecognized marker can only lead to a
/// package being considered required where it is not (an unnecessary install or an
/// unnecessary repair offer), never to a package being skipped and an environment
/// wrongly called ready. A full PEP 508 evaluator is out of scope here — the two
/// markers above are the whole contract of the embedded dependency lists.
///
/// Adding a dependency with a different marker REQUIRES extending this function.
pub(super) fn dependency_marker_matches_current_platform(dep: &str) -> bool {
    let Some((_, marker)) = dep.split_once(';') else {
        return true;
    };
    let marker = marker.trim();
    match marker {
        "platform_system != \"Windows\"" => !cfg!(target_os = "windows"),
        "platform_system == \"Windows\"" => cfg!(target_os = "windows"),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::{BASE_DEPENDENCIES, TORCH_DEPENDENCIES, required_dependency_specs};
    use crate::pip_spec::{Pep440Version, Requirement};
    use ms_config::AiInstallType;

    #[test]
    fn required_specs_grow_with_the_install_type() {
        let base = required_dependency_specs(AiInstallType::Base);
        let full = required_dependency_specs(AiInstallType::Full);
        let none = required_dependency_specs(AiInstallType::None);

        // `None` carries no smaller requirement than `Base`: an unknown install type
        // is a UI decision, not a licence to require less.
        assert_eq!(none, base, "None must require the same set as Base");
        assert_eq!(
            base.len(),
            BASE_DEPENDENCIES.len(),
            "Base must require exactly the base group"
        );
        assert_eq!(
            full.len(),
            BASE_DEPENDENCIES.len() + TORCH_DEPENDENCIES.len(),
            "Full must add exactly the torch extras"
        );
        // torch has a version AND flavour requirement, which a plain spec cannot
        // express, so it lives in `installed_torch_is_current` instead of this list.
        assert!(
            !full.contains(&"torch"),
            "torch must not be a plain dependency spec"
        );
        for dep in &base {
            assert!(full.contains(dep), "Full must be a superset of Base ({dep})");
        }
    }

    /// S-099: the FLUX.2 / FLUX.3 klein GGUF path needs `gguf`'s QWEN3 tensor-name map, so an
    /// older `gguf` in an existing environment must count as out of spec (and be upgraded).
    #[test]
    fn gguf_has_the_qwen3_tensor_map_floor() {
        let spec = TORCH_DEPENDENCIES.iter().copied().find(|dep| dep.starts_with("gguf")).expect("gguf is a torch extra");
        let requirement = Requirement::parse(spec).expect("the gguf spec parses");
        let accepts = |version: &str| {
            requirement.specifier.is_satisfied_by(&Pep440Version::parse(version).expect("a valid test version"))
        };
        assert!(!accepts("0.16.3"), "a gguf without the QWEN3 map must be out of spec");
        assert!(accepts("0.17.0") && accepts("0.17.1"), "the tested line must satisfy the floor");
    }

    #[test]
    fn every_embedded_spec_parses() {
        for dep in BASE_DEPENDENCIES.iter().chain(TORCH_DEPENDENCIES) {
            assert!(Requirement::parse(dep).is_ok(), "embedded spec '{dep}' must parse");
        }
    }

    /// The gitignored dev files `requirements/base.txt` / `requirements/torch.txt` mirror the
    /// embedded lists spec for spec (comments, blank lines and `-r` includes aside). Skipped on a
    /// checkout without them (they are untracked, so a fresh clone has none).
    #[test]
    fn requirements_files_mirror_installer_lists() {
        let requirements_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../requirements");
        for (file_name, embedded) in [("base.txt", BASE_DEPENDENCIES), ("torch.txt", TORCH_DEPENDENCIES)] {
            let path = requirements_dir.join(file_name);
            let text = match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    eprintln!("skipping requirements mirror check: {} is absent", path.display());
                    continue;
                }
                Err(err) => panic!("cannot read {}: {err}", path.display()),
            };
            let listed: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with("-r "))
                .collect();
            assert_eq!(listed, embedded.to_vec(), "{} must list exactly the installer's specs, in order", path.display());
        }
    }
}
