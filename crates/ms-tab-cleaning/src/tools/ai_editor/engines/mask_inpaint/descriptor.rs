/*
File: cleaning/tools/ai_editor/engines/mask_inpaint/descriptor.rs

Purpose:
What makes one picker entry of the no-prompt mask-inpaint engine different from another: a
`MaskInpaintDescriptor` is a static table of facts and small functions, one per model
(`models/`), and `MaskInpaintEngine` holds a `&'static` to it. The engine, the settings, the wire
and the panel read ONLY this table for anything model-specific, so a new model is a descriptor
and no branch in the engine.

Key structures:
- `IntParam`: one integer parameter (wire and persisted key, range, default, texts).
- `ModelSource` (+ `CatalogFile`): where the model's weights come from and how a run makes sure
  they are there.
- `MaskInpaintDescriptor`: identity, texts, backend methods, frame, parameters, settings file,
  model source.

Notes:
`t!` takes a literal, so every model text is a non-capturing closure (a plain `fn`) in the static.
A parameter key is a wire field AND a persisted key: it is frozen once shipped.
*/

use super::*;

/// One integer parameter of a model, sent in the request header's `params` object and persisted
/// in the model's settings file under the same key.
#[derive(Debug)]
pub(super) struct IntParam {
    /// The wire and persisted key (`inpaint_size`). Frozen: renaming it orphans every user's
    /// stored value and breaks the backend handler.
    pub(super) key: &'static str,
    /// The slider caption, localized.
    pub(super) label: fn() -> &'static str,
    /// The slider's hover text, localized.
    pub(super) hint: fn() -> &'static str,
    /// Smallest offered value; the backend's own clamp, mirrored.
    pub(super) min: u32,
    /// Largest offered value; the backend's own clamp, mirrored.
    pub(super) max: u32,
    /// The value of a fresh settings file, and of a stored value that is not an integer.
    pub(super) default: u32,
}

impl IntParam {
    /// `value` inside `min..=max`.
    #[must_use]
    pub(super) fn clamp(&self, value: u32) -> u32 {
        value.clamp(self.min, self.max)
    }
}

/// One weight file a catalog model's backend method reads, under the role name the backend
/// expects in the request's `model_files` object.
#[derive(Debug)]
pub(super) struct CatalogFile {
    /// The backend's role name (`ftr`, `lsm_hawp`, …): a wire key, exactly the backend
    /// service's `MODEL_ROLES`.
    pub(super) role: &'static str,
    /// The pinned catalog spec that downloads the file.
    pub(super) spec: &'static ExternalModelSpec,
    /// The file's path inside the spec's directory: one of `spec.files` (pinned by a test).
    pub(super) file: &'static str,
}

/// Where a model's weights come from, and how a run makes sure they are on disk.
#[derive(Debug)]
pub(super) enum ModelSource {
    /// A main-repository checkpoint ensured on the run's worker before the backend call. It may
    /// download (ARCHITECTURE §9: main-repo models still download on first use); the download is
    /// reported through the run's `EnsureCtx` and stopped when the run is dropped. `ensure` takes
    /// the models root (`ms_config::models_dir()`) and answers the checkpoint path.
    MainRepoOnRun {
        ensure: fn(&Path, &mut EnsureCtx<'_>) -> Result<PathBuf, ModelEnsureError>,
    },
    /// Pinned catalog files (`ms_sysprobe::ai_models::external_catalog`), downloaded ONLY from
    /// the download block of the model's panel (ARCHITECTURE §9: a pinned catalog model is never
    /// fetched implicitly). A run resolves them on its worker and refuses, naming that block's
    /// button, while any is missing; the request then names every file by role
    /// (`HEADER_MODEL_FILES`). Roles are distinct (pinned by a test).
    Catalog { files: &'static [CatalogFile] },
}

impl ModelSource {
    /// The catalog specs the download block manages: the distinct specs of `files`, in `files`
    /// order. Empty for a main-repository source, which has no block.
    #[must_use]
    pub(super) fn catalog_bundle(&self) -> Vec<&'static ExternalModelSpec> {
        match self {
            Self::MainRepoOnRun { .. } => Vec::new(),
            Self::Catalog { files } => {
                let mut bundle: Vec<&'static ExternalModelSpec> = Vec::with_capacity(files.len());
                for file in *files {
                    if !bundle.iter().any(|spec| spec.id == file.spec.id) {
                        bundle.push(file.spec);
                    }
                }
                bundle
            }
        }
    }
}

/// Everything model-specific about one picker entry of the mask-inpaint engine.
#[derive(Debug)]
pub(in crate::tools::ai_editor::engines) struct MaskInpaintDescriptor {
    /// The stable engine id: a widget-id stem and a log token, never shown (`"aot"`).
    pub(super) id: &'static str,
    /// `cleaning_<id>`, spelled out so the salts read as literals (pinned by tests). Every
    /// widget salt of the panel derives from it ([`Self::salt`]).
    pub(super) salt_stem: &'static str,
    /// The model's name in log lines (a log token, never shown to the user).
    pub(super) log_label: &'static str,
    /// The picker caption, which also names the model inside the panel's sentences (`{model}`).
    pub(super) title: fn() -> &'static str,
    /// The plain request/response region-inpaint method.
    pub(super) run_method: &'static str,
    /// The method that drops the model from the backend.
    pub(super) unload_method: &'static str,
    /// Per-call timeout of both methods (model warmup plus one pass on first use).
    pub(super) call_timeout: Duration,
    /// The integer parameters, in panel order. Keys must be distinct (pinned by a test).
    pub(super) params: &'static [IntParam],
    /// The size rule of the frame, re-checked on the run path.
    pub(super) frame: FrameConstraints,
    /// Preview tint of the single mask layer. Opaque: `MaskStack` scales the alpha itself.
    pub(super) mask_tint: Color32,
    /// The settings file of this entry. Called on a worker only (it may stat the disk).
    pub(super) settings_path: fn() -> PathBuf,
    /// The writer `SettingsSaver` calls: `save_mask_inpaint_settings` with this descriptor. A
    /// field because the saver takes a plain `fn`, which cannot capture the descriptor.
    pub(super) save_settings: fn(&MaskInpaintSettings) -> Result<(), String>,
    /// Where the weights come from, and what a run does about them first.
    pub(super) source: ModelSource,
    /// An always-visible line under the mask note (e.g. what the model was trained on); `None`
    /// draws nothing.
    pub(super) note: Option<fn() -> &'static str>,
}

impl MaskInpaintDescriptor {
    /// The widget salt `<salt_stem>_<suffix>`: bytes equal to a literal, so a user's fold state
    /// is keyed per entry.
    #[must_use]
    pub(super) fn salt(&self, suffix: &str) -> String {
        format!("{}_{suffix}", self.salt_stem)
    }
}
