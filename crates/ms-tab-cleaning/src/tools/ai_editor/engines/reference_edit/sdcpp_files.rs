/*
File: cleaning/tools/ai_editor/engines/reference_edit/sdcpp_files.rs

Purpose:
Which files Stable-Diffusion.cpp loads for the selection of a model with that route: the diffusion
model, the autoencoder and the text encoder under the package root, for the DiT format sd.cpp runs
(`RefEditSettings::run_dit_format`) and the selected encoder format; and the worker-side check
that those files exist and fit together before a run is offered.

Main responsibilities:
- map the selection onto `ms_sdcpp::ModelFiles` (`ref_edit_sdcpp_model_files`, pure): the package
  root is `effective_root()` in BOTH source modes (download = the catalog's directory, manual =
  the user's package folder with the same layout), the paths are the catalog's
  (the descriptor's `SdcppCaps::paths`); no root / a relative root are refused locally;
- validate the mapped files on a WORKER (`resolve_ref_edit_sdcpp_files`: `validate_model_files`
  reads the headers, so a missing file, a diffusers layout or a text encoder of the wrong size —
  which would abort sd.cpp mid-run — is refused before launch);
- the answer the files worker hands the engine (`RefEditSdcppFilesAnswer`, keyed by the selection
  it describes) and the state the panel and the run gate read (`RefEditSdcppFilesState`).

Key structures:
- `RefEditSdcppFilesError`, `RefEditSdcppFilesKey`, `RefEditSdcppFilesAnswer`, `RefEditSdcppFilesState`

Key functions:
- `ref_edit_sdcpp_model_files()`, `resolve_ref_edit_sdcpp_files()`, `ref_edit_sdcpp_files_key()`

Notes:
Never called per frame for the disk half: the engine runs `resolve_ref_edit_sdcpp_files` on its
files worker when the key changes (or on «Обновить» / a catalog job's end). The texts are
`ms_sdcpp::ModelFilesError`'s localized `Display` and the engine's own root lines.
*/

use super::*;
use ms_sdcpp::{ComponentRole, ModelFiles, ModelFilesError};

/// Why the selection has no usable sd.cpp model files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RefEditSdcppFilesError {
    /// Manual mode without a package folder.
    NoRoot,
    /// The package folder is not an absolute path.
    RootNotAbsolute,
    /// The files under the root are missing or unusable (`validate_model_files`'s answer, or a
    /// format the catalog maps to no sd.cpp file).
    Files(ModelFilesError),
}

impl RefEditSdcppFilesError {
    /// The localized refusal a run gate shows.
    pub(super) fn message(&self) -> String {
        match self {
            Self::NoRoot => t!("cleaning.tools.reference_edit.model_root_required_error").to_string(),
            Self::RootNotAbsolute => t!("cleaning.tools.reference_edit.model_root_not_absolute_error").to_string(),
            Self::Files(err) => tf!("cleaning.tools.reference_edit.sdcpp_files_error", err = err),
        }
    }
}

/// What a files answer describes: the package root, the DiT format sd.cpp runs and the encoder
/// format. An answer counts only while it equals the current selection's key.
pub(super) type RefEditSdcppFilesKey = (String, FormatChoice, FormatChoice);

/// The key of `settings`' sd.cpp selection (cheap: no disk access).
#[must_use]
pub(super) fn ref_edit_sdcpp_files_key(desc: &EngineDescriptor, settings: &RefEditSettings) -> RefEditSdcppFilesKey {
    (settings.effective_root(desc), ref_edit_closest_offered(desc, settings.dit_format(desc), ImageEditRuntime::SdCpp), settings.encoder_format(desc))
}

/// One answer of the files worker.
#[derive(Debug, Clone)]
pub(super) struct RefEditSdcppFilesAnswer {
    /// The selection the answer describes.
    pub(super) key: RefEditSdcppFilesKey,
    /// The validated files (paths as sd.cpp opens them), or why there are none.
    pub(super) files: Result<ModelFiles, RefEditSdcppFilesError>,
    /// The device saved in Settings › AI backend › Stable-Diffusion.cpp (the readiness line
    /// reports a saved device the last probe did not find).
    pub(super) device: ms_config::SdCppDeviceChoice,
}

/// What the panel and the run gate know about the sd.cpp files of the CURRENT selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RefEditSdcppFilesState {
    /// No answer about this selection yet (asked, or about to be).
    Checking,
    /// The files are there and fit together.
    Ready,
    /// They are not usable; the reason.
    Refused(RefEditSdcppFilesError),
}

impl RefEditSdcppFilesState {
    /// The state `answer` gives the selection `current`: an answer about another selection is
    /// no answer.
    #[must_use]
    pub(super) fn of(answer: Option<&RefEditSdcppFilesAnswer>, current: &RefEditSdcppFilesKey) -> Self {
        match answer.filter(|answer| answer.key == *current).map(|answer| &answer.files) {
            None => Self::Checking,
            Some(Ok(_)) => Self::Ready,
            Some(Err(err)) => Self::Refused(err.clone()),
        }
    }
}

/// Maps `settings` onto the files sd.cpp loads (pure path joining, no disk access): the catalog
/// paths under `effective_root()` for the DiT format sd.cpp runs (a stored fp8r / nvfp4 maps to
/// its closest offered format) and the selected encoder (bf16 = the shard index JSON, GGUF = the
/// file).
///
/// # Errors
/// [`RefEditSdcppFilesError::NoRoot`] / [`RefEditSdcppFilesError::RootNotAbsolute`] for a missing or
/// relative package folder; `Files(UnsupportedLayout)` if the catalog maps the format to no sd.cpp
/// file (cannot happen for a format `SdcppCaps::dit_formats` lists, nor on a path of a model
/// without the route, whose runtime never is sd.cpp; logged).
pub(super) fn ref_edit_sdcpp_model_files(desc: &EngineDescriptor, settings: &RefEditSettings) -> Result<ModelFiles, RefEditSdcppFilesError> {
    let (root, dit, encoder) = ref_edit_sdcpp_files_key(desc, settings);
    if root.is_empty() {
        return Err(RefEditSdcppFilesError::NoRoot);
    }
    let root = PathBuf::from(root);
    if !root.is_absolute() {
        return Err(RefEditSdcppFilesError::RootNotAbsolute);
    }
    let Some((sdcpp, paths)) = desc.sdcpp.and_then(|sdcpp| (sdcpp.paths)(&root, dit, encoder).map(|paths| (sdcpp, paths))) else {
        ms_log::runtime_log::log_error(format!("[cleaning] {} the catalog maps the DiT format {} to no sd.cpp file", desc.log_label, dit.wire));
        return Err(RefEditSdcppFilesError::Files(ModelFilesError::UnsupportedLayout { role: ComponentRole::Diffusion, path: root }));
    };
    let components = [(ComponentRole::Diffusion, paths.diffusion), (ComponentRole::Vae, paths.vae), (ComponentRole::Llm, paths.llm)].into_iter().collect();
    Ok(ModelFiles { family: sdcpp.family, components })
}

/// Maps `settings` ([`ref_edit_sdcpp_model_files`]) and validates the files for sd.cpp
/// (`ms_sdcpp::validate_model_files`: presence, layout, family, encoder architecture and width).
///
/// # Errors
/// The mapping's refusal, or the first [`ModelFilesError`] (logged with the selection).
///
/// # Threading
/// Blocking file I/O (header reads): worker threads only.
pub(super) fn resolve_ref_edit_sdcpp_files(desc: &EngineDescriptor, settings: &RefEditSettings) -> Result<ModelFiles, RefEditSdcppFilesError> {
    let files = ref_edit_sdcpp_model_files(desc, settings)?;
    ms_sdcpp::validate_model_files(&files).map_err(|err| {
        ms_log::runtime_log::log_warn(format!(
            "[cleaning] {} sd.cpp files refused: {err:?} (DiT {}, encoder {}, source {})",
            desc.log_label,
            settings.run_dit_format(desc).wire,
            settings.encoder_format(desc).wire,
            settings.source_mode().wire()
        ));
        RefEditSdcppFilesError::Files(err)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_sdcpp::ModelFamily;

    /// A fictional absolute root under the temp dir (never created).
    fn fictional_root(tag: &str) -> String {
        std::env::temp_dir().join(format!("ms_flux3_sdcpp_files_{tag}_{}", std::process::id())).to_string_lossy().to_string()
    }

    fn path_of(files: &ModelFiles, role: ComponentRole) -> PathBuf {
        files.components.get(&role).cloned().expect("every role is mapped")
    }

    /// Download and manual mode map the same catalog layout under their root: the DiT format
    /// sd.cpp runs (fp8r falls back to the Q8_0 GGUF), the AE, and the encoder (shard index for
    /// bf16, the GGUF file otherwise).
    #[test]
    fn the_selection_maps_onto_the_catalog_files_under_the_root() {
        let manual_root = fictional_root("manual");
        let download = RefEditSettings { runtime: "sdcpp".to_string(), ..RefEditSettings::default() };
        let manual = RefEditSettings { source_mode: "manual".to_string(), model_root: manual_root.clone(), ..download.clone() };
        for (settings, root) in [(download, config::flux3_klein_dir().to_string_lossy().to_string()), (manual, manual_root)] {
            let files = ref_edit_sdcpp_model_files(&FLUX3, &settings).expect("an absolute root maps");
            assert_eq!(files.family, ModelFamily::Flux3Klein);
            assert_eq!(path_of(&files, ComponentRole::Diffusion), PathBuf::from(package_path(&root, flux3_klein_dit_relative_path(Flux3DitFormat::Q80))), "fp8r runs as Q8_0");
            assert_eq!(path_of(&files, ComponentRole::Vae), PathBuf::from(package_path(&root, "ae.safetensors")));
            assert_eq!(path_of(&files, ComponentRole::Llm), PathBuf::from(package_path(&root, "text_encoder/model.safetensors.index.json")));
            for path in files.components.values() {
                assert!(path.starts_with(&root), "{}", path.display());
            }
        }
        let gguf = RefEditSettings {
            runtime: "sdcpp".to_string(),
            format: "bf16".to_string(),
            text_encoder_format: "q4_k_m".to_string(),
            source_mode: "manual".to_string(),
            model_root: fictional_root("gguf"),
            ..RefEditSettings::default()
        };
        let files = ref_edit_sdcpp_model_files(&FLUX3, &gguf).expect("maps");
        assert_eq!(path_of(&files, ComponentRole::Diffusion), PathBuf::from(package_path(&gguf.model_root, "model.safetensors")), "bf16 is the root file");
        assert_eq!(path_of(&files, ComponentRole::Llm), PathBuf::from(package_path(&gguf.model_root, flux3_klein_encoder_relative_path(Flux3EncoderFormat::Q4KM))));
    }

    /// No folder and a relative folder are refused locally, with the root lines.
    #[test]
    fn a_missing_or_relative_root_is_refused_without_the_disk() {
        let none = RefEditSettings { source_mode: "manual".to_string(), ..RefEditSettings::default() };
        assert_eq!(ref_edit_sdcpp_model_files(&FLUX3, &none), Err(RefEditSdcppFilesError::NoRoot));
        let relative = RefEditSettings { model_root: "models/flux3".to_string(), ..none };
        assert_eq!(ref_edit_sdcpp_model_files(&FLUX3, &relative), Err(RefEditSdcppFilesError::RootNotAbsolute));
        assert_eq!(resolve_ref_edit_sdcpp_files(&FLUX3, &relative), Err(RefEditSdcppFilesError::RootNotAbsolute));
    }

    /// Absent files are refused by the validation (nothing is created on disk), naming the role.
    #[test]
    fn absent_files_are_refused_before_a_run() {
        let settings = RefEditSettings { source_mode: "manual".to_string(), model_root: fictional_root("absent"), ..RefEditSettings::default() };
        match resolve_ref_edit_sdcpp_files(&FLUX3, &settings) {
            Err(RefEditSdcppFilesError::Files(ModelFilesError::Missing { role, .. })) => assert_eq!(role, ComponentRole::Diffusion),
            other => panic!("expected a missing DiT, got {other:?}"),
        }
    }

    /// An answer counts only for the selection it describes.
    #[test]
    fn a_files_answer_counts_only_for_its_selection() {
        let settings = RefEditSettings { source_mode: "manual".to_string(), model_root: fictional_root("state"), ..RefEditSettings::default() };
        let key = ref_edit_sdcpp_files_key(&FLUX3, &settings);
        let files = ref_edit_sdcpp_model_files(&FLUX3, &settings).expect("maps");
        let answer = RefEditSdcppFilesAnswer { key: key.clone(), files: Ok(files), device: ms_config::SdCppDeviceChoice::Auto };
        assert_eq!(RefEditSdcppFilesState::of(Some(&answer), &key), RefEditSdcppFilesState::Ready);
        assert_eq!(RefEditSdcppFilesState::of(None, &key), RefEditSdcppFilesState::Checking);
        let other = ref_edit_sdcpp_files_key(&FLUX3, &RefEditSettings { text_encoder_format: "q8_0".to_string(), ..settings });
        assert_eq!(RefEditSdcppFilesState::of(Some(&answer), &other), RefEditSdcppFilesState::Checking, "another encoder");
        let refused = RefEditSdcppFilesAnswer { files: Err(RefEditSdcppFilesError::NoRoot), ..answer };
        assert_eq!(RefEditSdcppFilesState::of(Some(&refused), &key), RefEditSdcppFilesState::Refused(RefEditSdcppFilesError::NoRoot));
    }
}
