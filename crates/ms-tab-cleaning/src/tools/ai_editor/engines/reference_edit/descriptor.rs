/*
File: cleaning/tools/ai_editor/engines/reference_edit/descriptor.rs

Purpose:
What makes one picker entry of the reference-edit engine different from another: a
`EngineDescriptor` is a static table of facts and small functions, one per model
(`models/`), and `ReferenceEditEngine` holds a `&'static` to it. The engine, the settings, the
wire, the decisions and the panel read ONLY this table for anything model-specific, so a new
model is a descriptor and no branch in the engine.

Key structures:
- `FormatChoice`: one weight format as the engine sees it (wire id + GGUF quant token). The
  engine compares these and never a model's own vocabulary enum.
- `StepPolicy`, `EngineMethods`, `PromptLibraryCaps`, `SdcppCaps`, `ExpertCaps`,
  `EncoderImageCaps`, `LicenceNote`, `SettingsText`, `EngineTexts`
- `EngineDescriptor`: identity, paths, wire methods, frame, limits, formats, the catalog bundle,
  the capabilities and the texts that name a model.

Notes:
A capability is `None` / `false` where the model lacks it, and the engine then neither draws,
polls nor sends that part: `sdcpp: None` forces PyTorch (no switch, `AiRequirement::Torch`),
`prompt_library: None` never asks a `.prompt_cache.*` method and waives nothing, a fixed
`StepPolicy` draws no slider and sends no `steps`, `expert` hides its controls, `encoder_images:
None` draws and sends no «через энкодер» switch. Settings keys a
capability turns off stay in the file and are never read or sent.

`t!` takes a literal, so every model text is a non-capturing closure in the static.
*/

use super::*;
use ms_sdcpp::ModelFamily;
use ms_sysprobe::ai_models::external_catalog::SdCppComponentPaths;

/// One weight format of a component (the DiT or the text encoder).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct FormatChoice {
    /// The frozen id persisted in the settings file and sent on the wire.
    pub(super) wire: &'static str,
    /// The GGUF quant token (`Q8_0`), `None` for a format that is not a GGUF file.
    pub(super) quant: Option<&'static str>,
}

impl FormatChoice {
    /// Whether the component is one GGUF file.
    #[must_use]
    pub(super) fn is_gguf(self) -> bool {
        self.quant.is_some()
    }
}

/// How many flow-map steps a run takes. `min == max` is a FIXED count: no slider, no `steps` on
/// the wire.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct StepPolicy {
    pub(super) min: u32,
    pub(super) max: u32,
    pub(super) default: u32,
}

impl StepPolicy {
    /// Whether the user chooses the count.
    #[must_use]
    pub(super) fn is_range(self) -> bool {
        self.min != self.max
    }
}

/// The backend methods every model of this engine has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct EngineMethods {
    /// The streaming region edit.
    pub(super) run: &'static str,
    pub(super) status: &'static str,
    pub(super) unload: &'static str,
}

/// The prompt library of a model: its `.prompt_cache.*` family and its entry ranking.
#[derive(Debug)]
pub(super) struct PromptLibraryCaps {
    pub(super) methods: PromptCacheMethods,
    /// The `prompt_library` id every call names.
    pub(super) id: &'static str,
    /// The encoder format ids, most precise first (`prompt_cache_precision_order`).
    pub(super) order: fn() -> &'static [&'static str],
    /// An id's place in that order: lower is more precise.
    pub(super) rank: fn(&str) -> usize,
}

/// The Stable-Diffusion.cpp runtime of a model.
#[derive(Debug)]
pub(super) struct SdcppCaps {
    /// The DiT formats sd.cpp can run, best first (a subset of `dit_formats`).
    pub(super) dit_formats: fn() -> &'static [FormatChoice],
    /// The files sd.cpp loads under a package root; `None` for a pair it cannot run.
    pub(super) paths: fn(&Path, FormatChoice, FormatChoice) -> Option<SdCppComponentPaths>,
    pub(super) family: ModelFamily,
}

/// Which «Для экспертов» controls the model has. All `false`: the section is not drawn.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct ExpertCaps {
    /// The fp8 matmul path (drawn while the DiT format is [`REF_EDIT_FP8_FORMAT`]).
    pub(super) fp8_compute: bool,
    /// «Автоэнкодер в bfloat16».
    pub(super) ae_dtype: bool,
    /// «Ограничить референсы».
    pub(super) reference_cap: bool,
}

impl ExpertCaps {
    /// Whether the section has anything to draw.
    #[must_use]
    pub(super) fn any(self) -> bool {
        self.fp8_compute || self.ae_dtype || self.reference_cap
    }
}

/// The two «через энкодер» switches under the prompt: whether the text encoder's vision part
/// also sees the edited region (wire `region_to_encoder`) and the other references — the user's
/// and the marks reference — (wire `references_to_encoder`, only for a model with
/// `max_extra_references > 0`). Every image reaches the VAE either way.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct EncoderImageCaps {
    /// Both switches of a fresh settings file (and of a document without the keys): the way the
    /// model was trained (Fibo, Qwen: on) or its reference behaviour (FLUX.3: off).
    pub(super) default_on: bool,
}

/// A licence the user must see: a small line and a link, always visible at the head of the install
/// section (`draw_licence_note`). `None` for a model whose terms the download block already covers.
pub(super) struct LicenceNote {
    /// The sentence stating the terms; it names non-commercial use where that is the rule.
    pub(super) line: fn() -> &'static str,
    /// The licence text, opened in the default browser.
    pub(super) url: &'static str,
}

/// Which settings-file sentence [`EngineTexts::settings_error`] builds (each names the model).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum SettingsText {
    /// A write failed and is retried; the detail is the error.
    SaveFailed,
    /// The file is unusable and could not be moved aside; the detail is the error.
    SaveBlocked,
    /// The file was damaged and moved aside; the detail is the new path.
    MovedAside,
    /// The document could not be serialized; the detail is the error.
    SerializeFailed,
    /// The file could not be written; the detail is the error.
    WriteFailed,
}

/// The texts that name a model or teach its behaviour; neutral texts stay `t!` in the code.
pub(super) struct EngineTexts {
    pub(super) title: fn() -> &'static str,
    pub(super) dialog_title: fn() -> &'static str,
    pub(super) package_hint: fn() -> &'static str,
    pub(super) download_hint: fn() -> &'static str,
    pub(super) prompt_tooltip: fn() -> &'static str,
    pub(super) prompt_hint: fn() -> &'static str,
    pub(super) steps_hint: fn() -> &'static str,
    pub(super) manual_hint: fn() -> &'static str,
    pub(super) unload_hint: fn() -> &'static str,
    pub(super) mask_hint: fn() -> &'static str,
    pub(super) bf16_encoder_hint: fn() -> &'static str,
    pub(super) gguf_encoder_hint: fn() -> &'static str,
    /// The autoencoder's name in the missing-parts list; it spells the package's own file.
    pub(super) autoencoder_part: fn() -> &'static str,
    /// The hint of the empty manual folder field; it spells the package's own layout.
    pub(super) model_root_placeholder: fn() -> &'static str,
    /// One settings-file sentence with its detail.
    pub(super) settings_error: fn(SettingsText, &dyn std::fmt::Display) -> String,
    /// The manual-mode refusal naming the missing parts (`components`).
    pub(super) components_missing: fn(&str) -> String,
}

/// Everything model-specific about one picker entry. See the file header.
pub(in crate::tools::ai_editor::engines) struct EngineDescriptor {
    /// The stable engine id: a widget-id stem and a log token, never shown.
    pub(super) id: &'static str,
    /// `cleaning_<id>`, spelled out because the shared «Постобработка» section keeps its id as a
    /// `&'static str`. Every widget salt of the panel derives from it ([`Self::salt`]).
    pub(super) salt_stem: &'static str,
    /// The engine's name in log lines (a log token, never shown to the user).
    pub(super) log_label: &'static str,
    /// The adapter name of the forecast (`large_models.profiles` `model`). A wire identifier.
    pub(super) large_model: &'static str,
    /// The Hugging Face repository the download block names with its licence page.
    pub(super) repo: &'static str,
    /// The settings file of this entry.
    pub(super) settings_path: fn() -> PathBuf,
    /// The writer `SettingsSaver` calls: `save_ref_edit_settings` with this descriptor. A field
    /// because the saver takes a plain `fn`, which cannot capture the descriptor.
    pub(super) save_settings: fn(&RefEditSettings) -> Result<(), String>,
    /// Where the catalog puts the package (the download-mode root).
    pub(super) package_dir: fn() -> PathBuf,
    pub(super) methods: EngineMethods,
    /// The size rule, equal to the backend's `validate_region_size`.
    pub(super) frame: FrameConstraints,
    pub(super) steps: StepPolicy,
    /// User references a run may carry beside the region (the marks reference counts as one).
    pub(super) max_extra_references: usize,
    /// Whether the marks may travel as a separate reference while the list has room.
    pub(super) marks_reference: bool,
    /// The prompt a fresh settings file starts from and the one substituted for a blank one. A
    /// literal: a stored and transmitted value is never localized.
    pub(super) default_prompt: &'static str,
    /// Preview tint of the single mask layer. Opaque: `MaskStack` scales the alpha itself.
    pub(super) mask_tint: Color32,
    pub(super) mask_label_key: &'static str,
    /// «Энкодер на CPU» of a fresh settings file.
    pub(super) encoder_on_cpu_default: bool,
    pub(super) default_dit: FormatChoice,
    pub(super) default_encoder: FormatChoice,
    /// Every DiT format, best first: the rows, the wire candidates, the persisted vocabulary.
    pub(super) dit_formats: fn() -> &'static [FormatChoice],
    /// Every text-encoder format, best first.
    pub(super) encoder_formats: fn() -> &'static [FormatChoice],
    pub(super) dit_label: fn(FormatChoice) -> String,
    pub(super) dit_hint: fn(FormatChoice) -> &'static str,
    pub(super) encoder_label: fn(FormatChoice) -> String,
    /// Download size of a DiT format's catalog spec, bytes.
    pub(super) dit_bytes: fn(FormatChoice) -> u64,
    /// Download size of an encoder format in the catalog, bytes: everything choosing it fetches
    /// beyond the shared parts (Fibo, Qwen: a GGUF file with its vision file).
    pub(super) encoder_bytes: fn(FormatChoice) -> u64,
    /// The catalog specs of a selection, in download order.
    pub(super) bundle: fn(ImageEditRuntime, FormatChoice, FormatChoice) -> Vec<&'static ExternalModelSpec>,
    /// A DiT candidate's `/`-separated path under the root, `None` for a format the backend
    /// locates itself under `source_root` (the id then travels without a path).
    pub(super) dit_path: fn(FormatChoice) -> Option<&'static str>,
    /// A GGUF encoder candidate's `/`-separated path under the root.
    pub(super) encoder_path: fn(FormatChoice) -> &'static str,
    /// The vision file every GGUF encoder candidate carries as `vision_path`, under the root.
    /// `None`: a GGUF encoder of this model reads text only, so no image goes to the encoder
    /// while one is selected (`RefEditSettings::encoder_images_allowed`).
    pub(super) encoder_vision_path: Option<&'static str>,
    /// The «через энкодер» switches; `None`: not drawn, not sent, the encoder reads text only.
    pub(super) encoder_images: Option<EncoderImageCaps>,
    /// The `applied.encoder_mode` values a run answer may report.
    pub(super) answer_encoder_modes: &'static [&'static str],
    /// Adds the model's own keys to `to_params`; the [`FormatChoice`] is the selected DiT.
    pub(super) extra_params: fn(&RefEditSettings, FormatChoice, &mut Map<String, Value>),
    pub(super) prompt_library: Option<&'static PromptLibraryCaps>,
    pub(super) sdcpp: Option<&'static SdcppCaps>,
    pub(super) expert: ExpertCaps,
    pub(super) licence: Option<LicenceNote>,
    pub(super) texts: EngineTexts,
}

impl EngineDescriptor {
    /// The widget salt `<salt_stem>_<suffix>`: bytes equal to a literal, so a user's fold state
    /// and text cursors are keyed per entry.
    #[must_use]
    pub(super) fn salt(&self, suffix: &str) -> String {
        format!("{}_{suffix}", self.salt_stem)
    }

    /// The DiT format with the persisted or received id (surrounding whitespace ignored,
    /// otherwise exact); `None` for an id outside the model's vocabulary.
    #[must_use]
    pub(super) fn dit_choice(&self, wire: &str) -> Option<FormatChoice> {
        let wire = wire.trim();
        (self.dit_formats)().iter().copied().find(|format| format.wire == wire)
    }

    /// The text-encoder format with the id, same rule as [`Self::dit_choice`].
    #[must_use]
    pub(super) fn encoder_choice(&self, wire: &str) -> Option<FormatChoice> {
        let wire = wire.trim();
        (self.encoder_formats)().iter().copied().find(|format| format.wire == wire)
    }

    /// The DiT formats `runtime` can run, best first; empty for a runtime the model lacks.
    #[must_use]
    pub(super) fn dit_offered(&self, runtime: ImageEditRuntime) -> &'static [FormatChoice] {
        match runtime {
            ImageEditRuntime::PyTorch => (self.dit_formats)(),
            ImageEditRuntime::SdCpp => self.sdcpp.map_or(&[], |sdcpp| (sdcpp.dit_formats)()),
        }
    }
}
