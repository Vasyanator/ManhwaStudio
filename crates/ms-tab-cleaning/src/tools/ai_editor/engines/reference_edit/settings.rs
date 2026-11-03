/*
File: cleaning/tools/ai_editor/engines/reference_edit/settings.rs

Purpose:
Everything the reference-edit engine persists (the descriptor's `settings_path`), the wire
vocabularies those values are spelled in, the ONE builder of the wire `params` object, and the
settings-file load/save over the shared `settings_file` rules (a damaged file is moved aside,
never overwritten; a failed write is retried with backoff).

Main responsibilities:
- own `RefEditSettings`, its per-descriptor defaults (`defaults_for`) and `normalized()` (the
  only value put on the wire);
- answer which package root a call names (`effective_root`, the ONE answer for both source
  modes), which weight formats are selected (`dit_format` / `encoder_format`, over the
  descriptor's tables) and which step pair is persisted (`step_choice` / `set_step_choice`);
- build the `params` of a run, a `.status`, a forecast and a `.prompt_cache.*` call
  (`to_params`: the keys every model shares, every offered format candidate with its absolute
  path under the root, the prompt-library id and the precision order of a model that has one,
  and the descriptor's `extra_params`); the «Постобработка» settings (`postprocess`,
  the shared `ms_region_postprocess::PostprocessSettings`) and the «Нет» stash
  (`uncached_prompt`) are persisted here but never sent;
- own the «через энкодер» switches (`region_to_encoder`, `references_to_encoder`): their
  per-model defaults, the migration of FLUX.3's legacy `vl_refs` key (`settings_from_json`), the
  rule whether the selected encoder can see images at all (`encoder_images_allowed`) and whether a
  call sends no image to the encoder (`text_mode_in_effect`: the prompt cache serves that mode
  only);
- answer which local runtime runs the edit (`runtime`: PyTorch or Stable-Diffusion.cpp) and which
  DiT format that runtime loads (`run_dit_format`: on sd.cpp a stored fp8r / nvfp4 falls back to
  the closest offered format, `ref_edit_closest_offered`, while the stored choice is kept); the
  per-engine sd.cpp options (`sdcpp`) are persisted here and never sent to the backend;
- load and save the settings file on worker threads (`load_ref_edit_settings`,
  `save_ref_edit_settings`).

Key structures:
- `RefEditSettings`, `RefEditSourceMode`, `RefEditFp8Compute`, `RefEditSettingsLoad`

Key functions:
- `RefEditSettings::{defaults_for, normalized, effective_root, dit_format, encoder_format,
  encoder_images_allowed, text_mode_in_effect, to_params, step_choice, set_step_choice, runtime,
  run_dit_format}`,
  `package_path()`, `ref_edit_closest_offered()`
- `settings_from_json()`, `load_ref_edit_settings()`, `load_ref_edit_settings_from()`, `save_ref_edit_settings()`

Notes:
The wire keys are exactly the backend's accepted set (`FIELDS` in the model's `wire.py`), which
refuses any other key by name; a test pins the set. The struct does not use
`deny_unknown_fields`, so a document written by a newer build loads with the fields this one
knows. Every method that depends on the model takes the `&'static EngineDescriptor`: the document
is the same struct for every model, and keys a capability turned off stay in the file, unread.
`Default` is `defaults_for(&FLUX3)`, what `#[serde(default)]` needs; a document is read through
`settings_from_json`, which overlays it on the descriptor's own defaults.
*/

use super::*;

/// Where the model package comes from.
///
/// MODES, never mixed: in `Download` the root is DERIVED (the descriptor's `package_dir`) and the
/// manual field is never read or written, so a hand-picked package survives a download and
/// flipping back restores it exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefEditSourceMode {
    /// The app's model catalog downloads the package into the models directory.
    Download,
    /// The user points at a package folder of his own.
    Manual,
}

impl RefEditSourceMode {
    /// Stable token persisted in the settings file.
    pub(super) fn wire(self) -> &'static str {
        match self {
            Self::Download => "download",
            Self::Manual => "manual",
        }
    }

    /// Reads a persisted token; anything unrecognized (an absent field included) is the
    /// default, `Download`. Unlike FLUX.2 klein there is no older document whose hand-entered
    /// paths an absent field would have to protect.
    pub(super) fn from_wire(value: &str) -> Self {
        match value.trim() {
            "manual" => Self::Manual,
            _ => Self::Download,
        }
    }

    /// The localized caption of this mode's toggle button.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Download => t!("cleaning.tools.reference_edit.source_mode_download"),
            Self::Manual => t!("cleaning.tools.reference_edit.source_mode_manual"),
        }
    }

    /// The hover explaining what this mode does.
    pub(super) fn hint(self, desc: &EngineDescriptor) -> &'static str {
        match self {
            Self::Download => t!("cleaning.tools.reference_edit.source_mode_download_hint"),
            Self::Manual => (desc.texts.manual_hint)(),
        }
    }

    /// Both modes in switch order.
    pub(super) fn all() -> [Self; 2] {
        [Self::Download, Self::Manual]
    }
}

/// The one DiT format the fp8 matmul path belongs to (a wire id).
pub(super) const REF_EDIT_FP8_FORMAT: &str = "fp8r";

/// The fp8r matmul path (`Fp8Compute`): meaningful for [`REF_EDIT_FP8_FORMAT`] only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefEditFp8Compute {
    /// The backend probes the card and picks.
    Auto,
    /// Row-wise `_scaled_mm` (fast, needs hardware fp8); refused before load where it cannot run.
    ScaledMm,
    /// Dequantize to bf16 per forward (works everywhere, slower).
    Dequant,
}

impl RefEditFp8Compute {
    /// Wire / persisted token.
    pub(super) fn wire(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ScaledMm => "scaled_mm",
            Self::Dequant => "dequant",
        }
    }

    /// Reads a token; anything unknown is `Auto`.
    pub(super) fn from_wire(value: &str) -> Self {
        match value.trim() {
            "scaled_mm" => Self::ScaledMm,
            "dequant" => Self::Dequant,
            _ => Self::Auto,
        }
    }

    /// The localized picker caption.
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Auto => t!("cleaning.tools.flux3_klein.fp8_compute_auto"),
            Self::ScaledMm => t!("cleaning.tools.flux3_klein.fp8_compute_scaled_mm"),
            Self::Dequant => t!("cleaning.tools.flux3_klein.fp8_compute_dequant"),
        }
    }

    /// Every path, in picker order.
    pub(super) fn all() -> [Self; 3] {
        [Self::Auto, Self::ScaledMm, Self::Dequant]
    }
}

/// The «Ограничить референсы» choices: the longest-side budget of every reference as a square
/// side in pixels (`reference_max_pixels = side²`), `0` = no cap. Any other persisted value
/// normalizes to `0`.
pub(super) const REF_EDIT_REFERENCE_CAP_SIDES: [u32; 4] = [0, 512, 768, 1024];

/// Everything the engine persists to the descriptor's `settings_path`.
///
/// `#[serde(default)]` so a document written by another build keeps loading; the wire value is
/// always `normalized()`, never this struct as edited. Which fields a model reads is the
/// descriptor's business: one it has no capability for stays in the file, unread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct RefEditSettings {
    /// `RefEditSourceMode::wire()`.
    pub(super) source_mode: String,
    /// The package folder of MANUAL mode (`model.safetensors` / `variants/<format>/`,
    /// `ae.safetensors`, `text_encoder/`, and a GGUF file at its catalog path under it,
    /// `transformer_gguf/` / `text_encoder_gguf/`). Never read or written in download mode.
    pub(super) model_root: String,
    /// `FormatChoice::wire`: the DiT the run loads AND the one the catalog bundle fetches.
    /// The native ids are the ones every earlier build persisted.
    pub(super) format: String,
    /// `FormatChoice::wire`: the text encoder the run loads and the bundle fetches. Absent in a
    /// document of an earlier build: reads as the descriptor's default (FLUX.3: `bf16`, the
    /// shards it described). A GGUF encoder of a model without a vision file (FLUX.3) reads text
    /// only: both «через энкодер» switches are sent off while one is selected.
    pub(super) text_encoder_format: String,
    /// The prompt, sent as typed (trimmed). Never legitimately empty: the default fills a new
    /// and a blank document.
    pub(super) prompt: String,
    /// The «Нет» stash of the prompt library: the last prompt no preset holds, kept verbatim
    /// (`track_uncached`) so «Нет» can bring it back. Persisted, NEVER sent; absent in a
    /// document of an earlier build (reads as empty).
    pub(super) uncached_prompt: String,
    /// Flow-map steps, inside the descriptor's `StepPolicy`.
    pub(super) steps: u32,
    /// A pinned seed, `None` = a fresh random one per run (the backend draws it and echoes it).
    pub(super) seed: Option<u64>,
    /// «Вариантов за запуск»: how many variants one «Обработать» runs, one after another. A
    /// document of an earlier build reads as one. Never on the wire.
    pub(super) variant_count: u32,
    /// «Пускать редактируемую область через энкодер» (wire `region_to_encoder`): the encoder's
    /// vision part also sees the region (image #0); it reaches the VAE either way. Absent from a
    /// document: the descriptor's `EncoderImageCaps::default_on`, or `true` when the document
    /// carries FLUX.3's legacy `"vl_refs": true` (`settings_from_json`). Read only for a model
    /// with `encoder_images`; sent off while `encoder_images_allowed` is false, the stored
    /// choice kept.
    pub(super) region_to_encoder: bool,
    /// «Пускать остальные референсы через энкодер» (wire `references_to_encoder`): the same for
    /// every other image, the user's references and the marks reference. Same default and
    /// migration; read and sent only for a model with `max_extra_references > 0`.
    pub(super) references_to_encoder: bool,
    /// «Автоэнкодер в bfloat16»: `ae_dtype = bfloat16`; off = `float32`, the reference.
    pub(super) ae_bf16: bool,
    /// `RefEditFp8Compute::wire()`; sent as chosen only for the fp8r format.
    pub(super) fp8_compute: String,
    /// One of [`REF_EDIT_REFERENCE_CAP_SIDES`]; `0` = no cap.
    pub(super) reference_max_side: u32,
    /// «Постобработка» — feather and colour match — that the HOST applies to the raw run answer
    /// (`AiEngine::postprocess_settings`); never on the wire. Flattened, so its four keys
    /// (`mask_feather_px`, `color_match`, `color_match_local_pct`, `color_match_scale_px`) stay
    /// top-level in the file exactly as before they moved into the shared struct; an absent
    /// key reads as the crate's default.
    #[serde(flatten)]
    pub(super) postprocess: PostprocessSettings,
    /// «Видеопамять»: the `VramStep` wire id; an unknown id reads as «Авто».
    pub(super) vram_step: String,
    /// «Оперативная память»: the `RamStep` wire id; an unknown id reads as «Авто».
    pub(super) ram_step: String,
    /// «Энкодер на CPU»: the text encoder runs on the CPU from RAM at every VRAM step. Default
    /// `encoder_on_cpu_default`, also for a document without the field. Sent in every `params`.
    pub(super) encoder_on_cpu: bool,
    /// `ImageEditRuntime::wire()`: the local runtime that runs the edit. Absent in a document of
    /// an earlier build (or unknown): reads as `pytorch`, the only runtime there was. Never sent
    /// to the backend.
    pub(super) runtime: String,
    /// The Stable-Diffusion.cpp options (encoder on the CPU, weights in RAM, VRAM budget, VAE
    /// tiling, flash attention), read only on that runtime; an absent object reads as the shared
    /// defaults. Never sent to the backend.
    pub(super) sdcpp: SdCppRunOptions,
}

impl Default for RefEditSettings {
    /// FLUX.3's defaults: what `#[serde(default)]` needs. Any model's document is read through
    /// [`settings_from_json`], which starts from [`RefEditSettings::defaults_for`].
    fn default() -> Self {
        Self::defaults_for(&FLUX3)
    }
}

impl RefEditSettings {
    /// A fresh document of the model `desc`.
    #[must_use]
    pub(super) fn defaults_for(desc: &EngineDescriptor) -> Self {
        Self {
            // Download: a fresh install has no package anywhere, and the download block is the
            // shortest way to one.
            source_mode: RefEditSourceMode::Download.wire().to_string(),
            model_root: String::new(),
            format: desc.default_dit.wire.to_string(),
            text_encoder_format: desc.default_encoder.wire.to_string(),
            prompt: desc.default_prompt.to_string(),
            uncached_prompt: String::new(),
            steps: desc.steps.default,
            seed: None,
            variant_count: DEFAULT_VARIANT_COUNT,
            region_to_encoder: desc.encoder_images.is_some_and(|caps| caps.default_on),
            references_to_encoder: desc.encoder_images.is_some_and(|caps| caps.default_on),
            ae_bf16: false,
            fp8_compute: RefEditFp8Compute::Auto.wire().to_string(),
            reference_max_side: 0,
            postprocess: PostprocessSettings::default(),
            vram_step: VramStep::Auto.wire().to_string(),
            ram_step: RamStep::Auto.wire().to_string(),
            encoder_on_cpu: desc.encoder_on_cpu_default,
            runtime: ImageEditRuntime::default().wire().to_string(),
            sdcpp: SdCppRunOptions::default(),
        }
    }

    /// A `normalized()` copy for variant `index` of a sequence: a pinned seed moves by the index,
    /// wrapping inside `0..=seed_max` (the runtime's domain); a random seed stays random.
    #[must_use]
    pub(super) fn for_variant(&self, desc: &EngineDescriptor, index: u32, seed_max: u64) -> Self {
        let mut settings = self.normalized(desc);
        settings.seed = settings.seed.map(|seed| pinned_variant_seed(seed, index, seed_max));
        settings
    }

    /// A copy with every field forced into its supported range: unknown tokens fall back to
    /// their defaults, numbers are clamped, text is trimmed, both «через энкодер» switches are
    /// off while the selected encoder cannot see images (`encoder_images_allowed`). The ONLY
    /// value put on the wire;
    /// never written back into the stored settings, so a stored choice the model's rule hides
    /// comes back with the selection that allows it.
    #[must_use]
    pub(super) fn normalized(&self, desc: &EngineDescriptor) -> Self {
        let choice = self.step_choice();
        let images_allowed = self.encoder_images_allowed(desc);
        Self {
            source_mode: self.source_mode().wire().to_string(),
            model_root: self.model_root.trim().to_string(),
            format: self.dit_format(desc).wire.to_string(),
            text_encoder_format: self.encoder_format(desc).wire.to_string(),
            prompt: self.prompt.trim().to_string(),
            // Verbatim: the stash is compared with the typed text, never sent.
            uncached_prompt: self.uncached_prompt.clone(),
            steps: self.steps.clamp(desc.steps.min, desc.steps.max),
            seed: self.seed,
            variant_count: normalize_variant_count(self.variant_count),
            region_to_encoder: images_allowed && self.region_to_encoder,
            references_to_encoder: images_allowed && self.references_to_encoder,
            ae_bf16: self.ae_bf16,
            fp8_compute: RefEditFp8Compute::from_wire(&self.fp8_compute).wire().to_string(),
            reference_max_side: if REF_EDIT_REFERENCE_CAP_SIDES.contains(&self.reference_max_side) { self.reference_max_side } else { 0 },
            postprocess: self.postprocess.normalized(),
            vram_step: choice.vram.wire().to_string(),
            ram_step: choice.ram.wire().to_string(),
            encoder_on_cpu: self.encoder_on_cpu,
            runtime: self.runtime(desc).wire().to_string(),
            sdcpp: self.sdcpp.normalized(),
        }
    }

    /// The local runtime the edit runs on; an unknown or absent id reads as PyTorch, and a model
    /// without the sd.cpp route is PyTorch whatever the file says.
    pub(super) fn runtime(&self, desc: &EngineDescriptor) -> ImageEditRuntime {
        if desc.sdcpp.is_none() {
            return ImageEditRuntime::PyTorch;
        }
        ImageEditRuntime::from_wire(&self.runtime).unwrap_or_default()
    }

    /// The DiT format a run on the SELECTED runtime loads: the stored one on PyTorch; on
    /// Stable-Diffusion.cpp the closest format it offers (`ref_edit_closest_offered`), so a stored
    /// fp8r / nvfp4 is kept for PyTorch while sd.cpp runs a format it has kernels for.
    pub(super) fn run_dit_format(&self, desc: &EngineDescriptor) -> FormatChoice {
        ref_edit_closest_offered(desc, self.dit_format(desc), self.runtime(desc))
    }

    /// The active source mode.
    pub(super) fn source_mode(&self) -> RefEditSourceMode {
        RefEditSourceMode::from_wire(&self.source_mode)
    }

    /// The selected DiT weight format; an unknown token reads as the descriptor's default.
    pub(super) fn dit_format(&self, desc: &EngineDescriptor) -> FormatChoice {
        desc.dit_choice(&self.format).unwrap_or(desc.default_dit)
    }

    /// The selected text-encoder weight format; an unknown or absent token reads as the
    /// descriptor's default.
    pub(super) fn encoder_format(&self, desc: &EngineDescriptor) -> FormatChoice {
        desc.encoder_choice(&self.text_encoder_format).unwrap_or(desc.default_encoder)
    }

    /// Whether the selected encoder can be shown images at all: the model has the «через
    /// энкодер» switches, and the encoder is not a GGUF file without a vision file (FLUX.3's GGUF
    /// encoder reads text only and the backend refuses an image for it by name). The ONE owner of
    /// that rule: [`Self::normalized`] sends both switches off and the panel closes them when it
    /// is false.
    #[must_use]
    pub(super) fn encoder_images_allowed(&self, desc: &EngineDescriptor) -> bool {
        desc.encoder_images.is_some() && (!self.encoder_format(desc).is_gguf() || desc.encoder_vision_path.is_some())
    }

    /// Whether a call sends NO image to the encoder — what [`Self::normalized`] puts on the wire:
    /// both switches off (the references one counts only for a model that takes references), a
    /// model without them, or an encoder that cannot see images. The prompt cache serves this
    /// mode only; with an image in the encoder every new region encodes again, so nothing goes to
    /// the library. Conservative about the references switch: the marks may travel as a reference
    /// only at run time, so the switch counts while it is on (the backend turns it off when no
    /// reference travels).
    #[must_use]
    pub(super) fn text_mode_in_effect(&self, desc: &EngineDescriptor) -> bool {
        let references = self.references_to_encoder && desc.max_extra_references > 0;
        !(self.encoder_images_allowed(desc) && (self.region_to_encoder || references))
    }

    /// The persisted step pair, an unknown id reading as «Авто».
    pub(super) fn step_choice(&self) -> StepChoice {
        StepChoice {
            vram: VramStep::from_wire(self.vram_step.trim()).unwrap_or(VramStep::Auto),
            ram: RamStep::from_wire(self.ram_step.trim()).unwrap_or(RamStep::Auto),
        }
    }

    /// Stores `choice`; returns `true` when anything changed (a save is owed).
    pub(super) fn set_step_choice(&mut self, choice: StepChoice) -> bool {
        let changed = self.vram_step != choice.vram.wire() || self.ram_step != choice.ram.wire();
        self.vram_step = choice.vram.wire().to_string();
        self.ram_step = choice.ram.wire().to_string();
        changed
    }

    /// THE package root a call names (`params.source_root`), after the source mode.
    ///
    /// Download: the derived `package_dir`, which is where the catalog bundle puts the files (its
    /// `Shared` dirs mirror it, pinned by a catalog test); Manual: the user's trimmed folder
    /// (empty until he picks one).
    #[must_use]
    pub(super) fn effective_root(&self, desc: &EngineDescriptor) -> String {
        match self.source_mode() {
            RefEditSourceMode::Download => (desc.package_dir)().to_string_lossy().to_string(),
            RefEditSourceMode::Manual => self.model_root.trim().to_string(),
        }
    }

    /// Whether [`Self::effective_root`] may be sent to the backend: a non-empty ABSOLUTE path on
    /// this OS. The backend refuses a relative candidate path for the whole call (`wire._absolute`),
    /// so a relative or half-typed manual folder is decided locally instead
    /// (`RefEditModelReadiness::RootNotAbsolute`) and no `.status` / forecast / run is asked.
    #[must_use]
    pub(super) fn has_usable_root(&self, desc: &EngineDescriptor) -> bool {
        std::path::Path::new(&self.effective_root(desc)).is_absolute()
    }

    /// `reference_max_pixels` on the wire: `None` without a cap.
    #[must_use]
    pub(super) fn reference_max_pixels(&self) -> Option<u64> {
        (self.reference_max_side > 0).then(|| u64::from(self.reference_max_side) * u64::from(self.reference_max_side))
    }

    /// The `params` object of a run (`whole_region` from `mask_for_run`) and — with
    /// `whole_region = false`, since no mask exists there — of a `.status` and a forecast.
    ///
    /// `self` must already be `normalized()`. Exactly the backend's accepted keys travel (the
    /// post-process settings are the host's and never do; the backend refuses them): the keys
    /// every model shares, `steps` when the [`StepPolicy`] is a range, the prompt library's two
    /// keys when the model has one, and the descriptor's `extra_params`.
    ///
    /// The format candidates (protocol 24, plan D7): `dit_formats` lists EVERY DiT format in
    /// quality order, with the absolute path of `dit_path` under the root when the descriptor
    /// gives one (FLUX.3: a GGUF file; a native id is located by the backend under `source_root`);
    /// `text_encoder_formats` lists every GGUF encoder the same way, with `vision_path` when the
    /// descriptor has one (`bf16` is the root's `text_encoder/` and needs no entry). Sent in both
    /// source modes, whether the files exist or not: `.status` answers per-format presence from
    /// them. With an empty root (manual mode before a folder is picked) the paths are not
    /// absolute and the backend refuses them, so the engine asks nothing in that state.
    ///
    /// The prompt library (protocol 24, the FLUX.2 klein shapes of protocol 23): every call of a
    /// model that has one names its one library (`prompt_library`) and the precision order its
    /// entries are preferred in (the encoder format ids); the backend serves a cached prompt in
    /// TEXT mode only.
    ///
    /// The «через энкодер» switches (protocol 28): `region_to_encoder` for a model with
    /// `encoder_images`, `references_to_encoder` too when it takes extra references; the
    /// backend's default for an absent key equals the descriptor's.
    #[must_use]
    pub(super) fn to_params(&self, desc: &EngineDescriptor, whole_region: bool) -> Value {
        let format = self.dit_format(desc);
        let root = self.effective_root(desc);
        let dit_formats: Vec<Value> = (desc.dit_formats)()
            .iter()
            .map(|candidate| match (desc.dit_path)(*candidate) {
                Some(relative) => json!({ "id": candidate.wire, "path": package_path(&root, relative) }),
                None => json!({ "id": candidate.wire }),
            })
            .collect();
        let text_encoder_formats: Vec<Value> = (desc.encoder_formats)()
            .iter()
            .filter(|candidate| candidate.is_gguf())
            .map(|candidate| {
                let mut entry = Map::new();
                entry.insert("id".to_string(), json!(candidate.wire));
                entry.insert("path".to_string(), json!(package_path(&root, (desc.encoder_path)(*candidate))));
                if let Some(vision) = desc.encoder_vision_path {
                    entry.insert("vision_path".to_string(), json!(package_path(&root, vision)));
                }
                Value::Object(entry)
            })
            .collect();
        let mut params = Map::new();
        params.insert("source_root".to_string(), json!(root));
        params.insert("format".to_string(), json!(format.wire));
        params.insert("dit_formats".to_string(), Value::Array(dit_formats));
        params.insert("text_encoder_format".to_string(), json!(self.encoder_format(desc).wire));
        params.insert("text_encoder_formats".to_string(), Value::Array(text_encoder_formats));
        params.insert("prompt".to_string(), json!(self.prompt));
        params.insert("seed".to_string(), json!(self.seed));
        params.insert("vram_step".to_string(), json!(self.vram_step));
        params.insert("ram_step".to_string(), json!(self.ram_step));
        params.insert("encoder_on_cpu".to_string(), json!(self.encoder_on_cpu));
        params.insert("whole_region".to_string(), json!(whole_region));
        if desc.steps.is_range() {
            params.insert("steps".to_string(), json!(self.steps));
        }
        if desc.encoder_images.is_some() {
            params.insert(REGION_TO_ENCODER_KEY.to_string(), json!(self.region_to_encoder));
            if desc.max_extra_references > 0 {
                params.insert(REFERENCES_TO_ENCODER_KEY.to_string(), json!(self.references_to_encoder));
            }
        }
        if let Some(library) = desc.prompt_library {
            params.insert("prompt_library".to_string(), json!(library.id));
            params.insert("prompt_cache_precision_order".to_string(), json!((library.order)()));
        }
        (desc.extra_params)(self, format, &mut params);
        Value::Object(params)
    }
}

/// The format `runtime` offers (`EngineDescriptor::dit_offered`) that best keeps `stored`:
/// `stored` when it is offered, else the first offered format after it in `dit_formats` (quality)
/// order (FLUX.3: fp8r -> GGUF Q8_0, nvfp4 -> GGUF Q4_K_M), else the best offered one; `stored`
/// itself when the runtime offers nothing (a model without it). The rule of
/// `ms_config::Flux2WeightFormat::closest_offered`.
#[must_use]
pub(super) fn ref_edit_closest_offered(desc: &EngineDescriptor, stored: FormatChoice, runtime: ImageEditRuntime) -> FormatChoice {
    let offered = desc.dit_offered(runtime);
    if offered.contains(&stored) {
        return stored;
    }
    (desc.dit_formats)().iter().copied().skip_while(|format| *format != stored).find(|format| offered.contains(format)).or_else(|| offered.first().copied()).unwrap_or(stored)
}

/// `relative` (a catalog path, `/`-separated) joined onto the package `root` component by
/// component, so the result uses the platform's separator, as a string for the wire.
#[must_use]
pub(super) fn package_path(root: &str, relative: &str) -> String {
    relative.split('/').fold(PathBuf::from(root), |path, component| path.join(component)).to_string_lossy().to_string()
}

/// The outcome of the settings load the engine applies on the GUI thread.
#[derive(Debug, Clone)]
pub(super) struct RefEditSettingsLoad {
    pub(super) settings: RefEditSettings,
    pub(super) problem: Option<SettingsProblem>,
}

impl RefEditSettingsLoad {
    /// Whether the engine must not write the settings file this session.
    pub(super) fn save_blocked(&self) -> bool {
        matches!(self.problem, Some(SettingsProblem::SaveBlocked(_)))
    }
}

/// Reads the settings file of `desc`. Runs on a worker thread.
pub(super) fn load_ref_edit_settings(desc: &EngineDescriptor) -> RefEditSettingsLoad {
    load_ref_edit_settings_from(desc, &(desc.settings_path)(), unix_now_secs())
}

/// Reads the settings file at `path` under the shared rules (`read_settings_file`): missing ->
/// defaults; damaged -> moved aside to `<stem>.malformed-<unix_secs>[-<n>].json` and defaults;
/// unreadable or unmovable -> defaults with saving BLOCKED. The problem is reported for the
/// panel either way.
pub(super) fn load_ref_edit_settings_from(desc: &EngineDescriptor, path: &Path, unix_secs: u64) -> RefEditSettingsLoad {
    let read = read_settings_file(path, unix_secs, desc.log_label, |value| settings_from_json(value, desc));
    RefEditSettingsLoad { settings: read.document.unwrap_or_else(|| RefEditSettings::defaults_for(desc)), problem: read.problem }
}

/// FLUX.3's retired «Референсы и в текстовый энкодер» key (every image in the encoder when true),
/// read only by the migration in [`settings_from_json`].
const LEGACY_VL_REFS_KEY: &str = "vl_refs";
/// The persisted (and wire) name of [`RefEditSettings::region_to_encoder`].
const REGION_TO_ENCODER_KEY: &str = "region_to_encoder";
/// The persisted (and wire) name of [`RefEditSettings::references_to_encoder`].
const REFERENCES_TO_ENCODER_KEY: &str = "references_to_encoder";

/// Deserializes a settings document of the model `desc`: its object keys are overlaid on
/// [`RefEditSettings::defaults_for`], so an absent field reads as THIS model's default, an unknown
/// key is dropped and a wrong type fails, exactly as `#[serde(default)]` does over one `Default`.
/// A blank prompt is replaced by the default one (an empty prompt only blocks the run).
///
/// Migration of FLUX.3's retired expert switch: a document with `"vl_refs": true` (every image in
/// the encoder) and neither «через энкодер» key reads both as on; an explicit new key wins, and
/// `false` or a non-boolean legacy value reads the model's defaults. `vl_refs` itself is dropped
/// like any unknown key and never written again.
///
/// # Errors
/// A `serde_json` error when the value is not a JSON object or a field has the wrong type:
/// the loader then moves the file aside instead of overwriting it.
pub(super) fn settings_from_json(value: &Value, desc: &EngineDescriptor) -> Result<RefEditSettings, serde_json::Error> {
    // serde also builds a struct from a JSON ARRAY (field by position), which would read a
    // document of another shape as settings; only an object is one.
    let Some(document) = value.as_object() else {
        return Err(<serde_json::Error as serde::de::Error>::custom("the settings document is not a JSON object"));
    };
    let mut overlaid = serde_json::to_value(RefEditSettings::defaults_for(desc))?;
    if let Some(fields) = overlaid.as_object_mut() {
        // Before the document: its own new keys, written after, override the migrated values.
        if document.get(LEGACY_VL_REFS_KEY) == Some(&Value::Bool(true)) {
            fields.insert(REGION_TO_ENCODER_KEY.to_string(), Value::Bool(true));
            fields.insert(REFERENCES_TO_ENCODER_KEY.to_string(), Value::Bool(true));
        }
        fields.extend(document.iter().map(|(key, field)| (key.clone(), field.clone())));
    }
    let mut settings: RefEditSettings = serde_json::from_value(overlaid)?;
    if settings.prompt.trim().is_empty() {
        settings.prompt = desc.default_prompt.to_string();
    }
    Ok(settings)
}

/// Writes `settings` to the settings file of `desc` (worker thread); reached through the
/// descriptor's `save_settings`.
///
/// # Errors
/// A user-facing message when the directory cannot be created, the settings cannot be
/// serialized, or the write fails.
///
/// A test build of this crate writes NOTHING and answers `Ok(())`: the path is the user's real
/// data directory, and the shared saver's teardown flush can reach this function from any test
/// that leaves a loaded, dirty engine behind. `Ok` rather than an error because the saver reads
/// `Ok` as "nothing is owed any more"; an error would show a failure and retry with backoff
/// for a write that must never happen. `cfg!(test)` alone is enough here (no runtime latch as
/// in `ms-tab-typing`'s `persistence_suppressed_by_tests`): this function is private to
/// `ms-tab-cleaning`, the engines are built only by this crate's `engines/mod.rs`, and every
/// test that reaches them is one of this crate's own. Tests of real writing use an injected
/// writer or `write_settings_json` on a temp path.
pub(super) fn save_ref_edit_settings(desc: &EngineDescriptor, settings: &RefEditSettings) -> Result<(), String> {
    if cfg!(test) {
        ms_log::runtime_log::log_info(format!("[cleaning] {} settings not written: a test build never writes the user's settings file", desc.log_label));
        return Ok(());
    }
    write_settings_json(&(desc.settings_path)(), settings).map_err(|err| match err {
        SettingsWriteError::CreateDir(err) => tf!("cleaning.settings_io.create_dir_error", err = err),
        SettingsWriteError::Serialize(err) => (desc.texts.settings_error)(SettingsText::SerializeFailed, &err),
        SettingsWriteError::Write(err) => (desc.texts.settings_error)(SettingsText::WriteFailed, &err),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test build never writes the user's real settings file (the saver's teardown flush
    /// can reach the product writer from any test): it answers `Ok` and leaves the file alone.
    #[test]
    fn a_test_build_never_writes_the_settings_file() {
        let path = config::flux3_klein_settings_path();
        let before = std::fs::metadata(&path).and_then(|meta| meta.modified()).ok();
        assert!(save_ref_edit_settings(&FLUX3, &RefEditSettings::default()).is_ok());
        assert_eq!(std::fs::metadata(&path).and_then(|meta| meta.modified()).ok(), before);
    }

    /// The defaults are the package's: fp8r, 16 steps, no guidance, a random seed, the
    /// encoder on the CPU, «Авто» on both axes, the reference AE and encoder mode.
    #[test]
    fn the_defaults_match_the_package_and_the_binding_decisions() {
        let settings = RefEditSettings::default();
        assert_eq!(settings.dit_format(&FLUX3), flux3_dit(Flux3DitFormat::Fp8r));
        assert_eq!(settings.encoder_format(&FLUX3), flux3_encoder(Flux3EncoderFormat::Bf16));
        assert_eq!(settings.steps, 16);
        assert_eq!(settings.seed, None);
        assert!(settings.encoder_on_cpu);
        assert!(!settings.region_to_encoder && !settings.references_to_encoder && !settings.ae_bf16, "FLUX.3's reference behaviour: no image in the encoder");
        assert_eq!(settings.step_choice(), StepChoice { vram: VramStep::Auto, ram: RamStep::Auto });
        assert_eq!(settings.source_mode(), RefEditSourceMode::Download);
        assert_eq!(settings.postprocess, PostprocessSettings::default(), "the crate owns the post-process defaults");
        assert!(!settings.prompt.trim().is_empty());
        assert_eq!(settings.normalized(&FLUX3), settings, "the defaults are already normal");
    }

    /// An empty or foreign document loads with the defaults for every absent field — the
    /// encoder flag included — and a blank prompt is replaced; unknown keys are dropped.
    #[test]
    fn a_partial_document_loads_with_defaults_and_unknown_keys_are_dropped() {
        let loaded = settings_from_json(&json!({ "steps": 8, "prompt": "  ", "some_future_key": 1 }), &FLUX3).expect("loads");
        assert_eq!(loaded.steps, 8);
        assert!(loaded.encoder_on_cpu, "a document without the flag keeps the encoder on the CPU");
        assert_eq!(loaded.postprocess, PostprocessSettings::default(), "a document without the post-process keys reads their defaults");
        assert_eq!(loaded.prompt, FLUX3.default_prompt);
        assert_eq!(loaded.format, "fp8r");
        assert_eq!(loaded.encoder_format(&FLUX3), flux3_encoder(Flux3EncoderFormat::Bf16), "a document without the encoder format describes the shards");
        assert!(settings_from_json(&json!(["not", "an", "object"]), &FLUX3).is_err());
        assert!(settings_from_json(&json!({ "steps": "many" }), &FLUX3).is_err(), "a wrong type is a damaged file");
    }

    /// `normalized()` clamps every range and maps every unknown token to its default.
    #[test]
    fn normalized_clamps_every_range() {
        let wild = RefEditSettings {
            source_mode: "elsewhere".to_string(),
            model_root: "  /m/flux3  ".to_string(),
            format: "int2".to_string(),
            text_encoder_format: "q2_k".to_string(),
            prompt: "  edit  ".to_string(),
            steps: 500,
            fp8_compute: "magic".to_string(),
            reference_max_side: 333,
            postprocess: PostprocessSettings { mask_feather_px: 99, color_match: false, color_match_local_pct: 101, color_match_scale_px: 97 },
            vram_step: "warp".to_string(),
            ram_step: "".to_string(),
            ..RefEditSettings::default()
        }
        .normalized(&FLUX3);
        assert_eq!(wild.source_mode, "download");
        assert_eq!(wild.model_root, "/m/flux3");
        assert_eq!(wild.format, "fp8r");
        assert_eq!(wild.text_encoder_format, "bf16");
        assert_eq!(wild.prompt, "edit");
        assert_eq!(wild.steps, FLUX3.steps.max);
        assert_eq!(wild.fp8_compute, "auto");
        assert_eq!(wild.reference_max_side, 0);
        // The ranges are the crate's; `normalized()` delegates to it.
        assert_eq!(
            wild.postprocess,
            PostprocessSettings { mask_feather_px: ms_region_postprocess::FEATHER_MAX_PX, color_match: false, color_match_local_pct: ms_region_postprocess::LOCAL_PCT_MAX, color_match_scale_px: ms_region_postprocess::SCALE_MAX_PX }
        );
        assert_eq!((wild.vram_step.as_str(), wild.ram_step.as_str()), ("auto", "auto"));
        assert_eq!(RefEditSettings { steps: 0, ..RefEditSettings::default() }.normalized(&FLUX3).steps, FLUX3.steps.min);
    }

    /// The params carry EXACTLY the backend's accepted keys (`FIELDS` in
    /// `modules/ai_backend/inpaint/flux3_klein/wire.py`, which refuses any other by name) with
    /// the types it checks: an extra key would turn every call into a refusal.
    #[test]
    fn the_params_carry_exactly_the_backend_fields() {
        const BACKEND_FIELDS: [&str; 19] = [
            "source_root", "format", "dit_formats", "text_encoder_format", "text_encoder_formats", "region_to_encoder", "references_to_encoder", "ae_dtype", "fp8_compute",
            "reference_max_pixels", "prompt", "steps", "seed", "vram_step", "ram_step", "encoder_on_cpu", "whole_region",
            "prompt_library", "prompt_cache_precision_order",
        ];
        let params = RefEditSettings::default().normalized(&FLUX3).to_params(&FLUX3, false);
        let mut keys: Vec<&str> = params.as_object().expect("an object").keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut expected = BACKEND_FIELDS.to_vec();
        expected.sort_unstable();
        assert_eq!(keys, expected);
        assert_eq!(params["encoder_on_cpu"], json!(true));
        assert_eq!(params["format"], json!("fp8r"));
        assert_eq!(params["text_encoder_format"], json!("bf16"));
        assert_eq!((params["region_to_encoder"].clone(), params["references_to_encoder"].clone()), (json!(false), json!(false)));
        assert_eq!(params["ae_dtype"], json!("float32"));
        assert_eq!(params["seed"], Value::Null, "no pinned seed: the backend draws one");
        assert_eq!(params["reference_max_pixels"], Value::Null);
        assert_eq!(params["whole_region"], json!(false));
        assert_eq!(params["steps"], json!(16));
        assert_eq!(params["prompt_library"], json!("flux3_klein"));
        assert_eq!(params["prompt_cache_precision_order"], json!(["bf16", "q8_0", "q4_k_m"]));
    }

    /// The «Нет» stash is persisted verbatim and never sent; a document of an earlier build
    /// (no field) loads with an empty stash.
    #[test]
    fn the_uncached_prompt_is_persisted_and_never_sent() {
        let settings = RefEditSettings { uncached_prompt: "  my own text \n".to_string(), ..RefEditSettings::default() };
        let text = serde_json::to_string(&settings).expect("serializes");
        let back = settings_from_json(&serde_json::from_str(&text).expect("json"), &FLUX3).expect("loads");
        assert_eq!(back.uncached_prompt, "  my own text \n", "kept verbatim");
        assert_eq!(settings.normalized(&FLUX3).uncached_prompt, settings.uncached_prompt, "normalizing never touches the stash");
        let params = settings.normalized(&FLUX3).to_params(&FLUX3, false);
        assert!(params.get("uncached_prompt").is_none(), "the stash never travels");
        let old = settings_from_json(&json!({ "prompt": "edit", "steps": 8 }), &FLUX3).expect("loads");
        assert!(old.uncached_prompt.is_empty());
    }

    /// TEXT mode (no image in the encoder) is what the wire carries, for every switch pair, both
    /// encoder kinds and every model: either switch on sends an image unless the encoder cannot
    /// see one (FLUX.3's GGUF), and the references switch counts only for a model that takes
    /// references (Fibo: the region alone decides).
    #[test]
    fn the_text_mode_in_effect_follows_the_sent_switches() {
        for desc in [&FLUX3, &FIBO2_EDIT, &QWEN_IMAGE21] {
            for encoder in ["bf16", "q4_k_m"] {
                for (region, references) in [(false, false), (true, false), (false, true), (true, true)] {
                    let settings = RefEditSettings { text_encoder_format: encoder.to_string(), region_to_encoder: region, references_to_encoder: references, ..RefEditSettings::defaults_for(desc) };
                    let params = settings.normalized(desc).to_params(desc, false);
                    let sent_image = [&params["region_to_encoder"], &params["references_to_encoder"]].iter().any(|value| **value == json!(true));
                    assert_eq!(settings.text_mode_in_effect(desc), !sent_image, "{} {encoder} {region} {references}", desc.id);
                    let expected = !(settings.encoder_images_allowed(desc) && (region || (references && desc.max_extra_references > 0)));
                    assert_eq!(settings.text_mode_in_effect(desc), expected, "{} {encoder} {region} {references}", desc.id);
                }
            }
        }
        let gguf = RefEditSettings { text_encoder_format: "q4_k_m".to_string(), region_to_encoder: true, ..RefEditSettings::default() };
        assert!(gguf.text_mode_in_effect(&FLUX3), "FLUX.3's GGUF encoder reads text only");
        let fibo = RefEditSettings { text_encoder_format: "q4_k_m".to_string(), region_to_encoder: true, ..RefEditSettings::defaults_for(&FIBO2_EDIT) };
        assert!(!fibo.text_mode_in_effect(&FIBO2_EDIT), "Fibo's GGUF encoder has its vision file");
    }

    /// The defaults per descriptor: FLUX.3 both off (its reference behaviour), Fibo and Qwen both
    /// on (how they were trained); a document without the keys reads them, and the allowed rule
    /// is the descriptor's.
    #[test]
    fn the_encoder_switches_default_per_model() {
        for (desc, on) in [(&FLUX3, false), (&FIBO2_EDIT, true), (&QWEN_IMAGE21, true)] {
            let defaults = RefEditSettings::defaults_for(desc);
            assert_eq!((defaults.region_to_encoder, defaults.references_to_encoder), (on, on), "{}", desc.id);
            let loaded = settings_from_json(&json!({ "prompt": "edit" }), desc).expect("loads");
            assert_eq!((loaded.region_to_encoder, loaded.references_to_encoder), (on, on), "{}: absent keys read the default", desc.id);
            assert!(defaults.encoder_images_allowed(desc), "{}: the default bf16 encoder sees images", desc.id);
            let gguf = RefEditSettings { text_encoder_format: "q8_0".to_string(), ..defaults };
            assert_eq!(gguf.encoder_images_allowed(desc), desc.encoder_vision_path.is_some(), "{}", desc.id);
        }
        assert!(FLUX3.encoder_vision_path.is_none() && FIBO2_EDIT.encoder_vision_path.is_some() && QWEN_IMAGE21.encoder_vision_path.is_some());
    }

    /// FLUX.3's retired expert switch: `"vl_refs": true` with neither new key turns both on;
    /// `false`, a non-boolean and an absent legacy key read the model's defaults; an explicit new
    /// key wins over the legacy one; a save never writes `vl_refs` again. The same rule reads a
    /// Fibo / Qwen file, whose `"vl_refs": false` keeps their on-by-default switches on.
    #[test]
    fn the_legacy_vl_refs_key_migrates_to_both_switches() {
        let both = |settings: &RefEditSettings| (settings.region_to_encoder, settings.references_to_encoder);
        let on = settings_from_json(&json!({ "vl_refs": true }), &FLUX3).expect("loads");
        assert_eq!(both(&on), (true, true));
        assert_eq!(both(&settings_from_json(&json!({ "vl_refs": false }), &FLUX3).expect("loads")), (false, false));
        assert_eq!(both(&settings_from_json(&json!({ "vl_refs": "yes" }), &FLUX3).expect("loads")), (false, false), "a non-boolean legacy value is dropped, never a damaged file");
        assert_eq!(both(&settings_from_json(&json!({}), &FLUX3).expect("loads")), (false, false));
        assert_eq!(both(&settings_from_json(&json!({ "vl_refs": true, "region_to_encoder": false }), &FLUX3).expect("loads")), (false, true), "an explicit new key wins");
        assert_eq!(both(&settings_from_json(&json!({ "vl_refs": true, "references_to_encoder": false }), &FLUX3).expect("loads")), (true, false), "an explicit new key wins");
        assert_eq!(both(&settings_from_json(&json!({ "vl_refs": false, "region_to_encoder": true }), &FLUX3).expect("loads")), (true, false));
        let saved = serde_json::to_value(&on).expect("serializes");
        assert!(saved.get("vl_refs").is_none(), "the legacy key is never written");
        assert_eq!((saved["region_to_encoder"].clone(), saved["references_to_encoder"].clone()), (json!(true), json!(true)));
        for desc in [&FIBO2_EDIT, &QWEN_IMAGE21] {
            assert_eq!(both(&settings_from_json(&json!({ "vl_refs": false }), desc).expect("loads")), (true, true), "{}: the old file's false never turns the region off", desc.id);
        }
    }

    /// The switch keys of `to_params` per model: FLUX.3 and Qwen send both, Fibo the region one
    /// only (no other reference), a model without the capability none; no `encoder_mode` ever.
    #[test]
    fn the_encoder_switch_keys_follow_the_descriptor() {
        for (desc, region, references) in [(&FLUX3, true, true), (&FIBO2_EDIT, true, false), (&QWEN_IMAGE21, true, true)] {
            let params = RefEditSettings::defaults_for(desc).normalized(desc).to_params(desc, false);
            assert_eq!(params.get("region_to_encoder").is_some(), region, "{}", desc.id);
            assert_eq!(params.get("references_to_encoder").is_some(), references, "{}", desc.id);
            assert!(params.get("encoder_mode").is_none(), "{}", desc.id);
        }
    }

    /// Each expert switch reaches its wire value; the seed travels as a number when pinned.
    #[test]
    fn the_expert_switches_and_the_seed_reach_the_wire() {
        let settings = RefEditSettings {
            format: "fp8r".to_string(),
            region_to_encoder: true,
            references_to_encoder: true,
            ae_bf16: true,
            fp8_compute: "dequant".to_string(),
            reference_max_side: 768,
            seed: Some(u64::MAX),
            encoder_on_cpu: false,
            ..RefEditSettings::default()
        }
        .normalized(&FLUX3);
        let params = settings.to_params(&FLUX3, true);
        assert_eq!((params["region_to_encoder"].clone(), params["references_to_encoder"].clone()), (json!(true), json!(true)));
        assert_eq!(params["ae_dtype"], json!("bfloat16"));
        assert_eq!(params["fp8_compute"], json!("dequant"));
        assert_eq!(params["reference_max_pixels"], json!(768 * 768));
        assert_eq!(params["seed"], json!(u64::MAX), "the whole 0..2^64-1 range travels");
        assert_eq!(params["encoder_on_cpu"], json!(false));
        assert_eq!(params["whole_region"], json!(true));
        // The fp8 path is the fp8r format's alone: a pinned choice never reaches another format.
        let bf16 = RefEditSettings { format: "bf16".to_string(), fp8_compute: "scaled_mm".to_string(), ..RefEditSettings::default() };
        assert_eq!(bf16.normalized(&FLUX3).to_params(&FLUX3, false)["fp8_compute"], json!("auto"));
        assert_eq!(bf16.normalized(&FLUX3).fp8_compute, "scaled_mm", "the stored choice survives for when fp8r comes back");
    }

    /// The root follows the mode: derived in download mode (the manual field is never read),
    /// the user's own folder in manual mode.
    #[test]
    fn the_root_follows_the_source_mode() {
        let mut settings = RefEditSettings { model_root: "/home/u/flux.3-klein".to_string(), ..RefEditSettings::default() };
        assert_eq!(settings.effective_root(&FLUX3), config::flux3_klein_dir().to_string_lossy());
        settings.source_mode = RefEditSourceMode::Manual.wire().to_string();
        assert_eq!(settings.effective_root(&FLUX3), "/home/u/flux.3-klein");
        assert_eq!(settings.normalized(&FLUX3).to_params(&FLUX3, false)["source_root"], json!("/home/u/flux.3-klein"));
    }

    /// A pinned seed moves by the variant index and reaches the wire; a random one stays random.
    #[test]
    fn the_seed_of_a_variant_reaches_the_wire() {
        let pinned = RefEditSettings { seed: Some(42), ..RefEditSettings::default() };
        assert_eq!(pinned.for_variant(&FLUX3, 0, u64::MAX).to_params(&FLUX3, false)["seed"], json!(42));
        assert_eq!(pinned.for_variant(&FLUX3, 3, u64::MAX).to_params(&FLUX3, false)["seed"], json!(45));
        assert_eq!(RefEditSettings::default().for_variant(&FLUX3, 3, u64::MAX).to_params(&FLUX3, false)["seed"], Value::Null);
    }

    #[test]
    fn a_pinned_seed_moves_by_the_variant_index() {
        let pinned = RefEditSettings { seed: Some(u64::MAX), ..RefEditSettings::default() };
        assert_eq!(pinned.for_variant(&FLUX3, 1, u64::MAX).seed, Some(0), "the whole u64 range wraps");
    }

    #[test]
    fn the_sdcpp_seed_stays_in_range_across_variants() {
        let pinned = RefEditSettings { seed: Some(REF_EDIT_SDCPP_SEED_MAX), ..RefEditSettings::default() };
        for index in 0..8 {
            assert!(pinned.for_variant(&FLUX3, index, REF_EDIT_SDCPP_SEED_MAX).seed.is_some_and(|seed| seed <= REF_EDIT_SDCPP_SEED_MAX), "variant {index}");
        }
    }

    #[test]
    fn an_old_document_reads_one_variant() {
        let loaded: RefEditSettings = serde_json::from_value(json!({ "prompt": "x" })).expect("a partial document loads");
        assert_eq!(loaded.variant_count, 1);
    }

    #[test]
    fn normalized_clamps_the_count() {
        let settings = |variant_count| RefEditSettings { variant_count, ..RefEditSettings::default() };
        assert_eq!(settings(0).normalized(&FLUX3).variant_count, 1);
        assert_eq!(settings(99).normalized(&FLUX3).variant_count, 8);
    }

    /// A round trip through the file shape keeps every field, the optional seed included.
    #[test]
    fn the_document_round_trips() {
        let settings = RefEditSettings { seed: Some(42), region_to_encoder: true, reference_max_side: 512, postprocess: PostprocessSettings { mask_feather_px: 3, color_match: false, color_match_local_pct: 0, color_match_scale_px: 96 }, ..RefEditSettings::default() };
        let text = serde_json::to_string(&settings).expect("serializes");
        let back = settings_from_json(&serde_json::from_str(&text).expect("json"), &FLUX3).expect("loads");
        assert_eq!(back, settings);
    }

    /// A file written before the post-process settings moved into the shared struct (the four
    /// keys flat at the top level) loads its values, and a save writes exactly the same key set
    /// as that build did: the flattened struct changed the code, not the document.
    #[test]
    fn an_old_document_keeps_its_post_process_values_and_its_key_set() {
        let old = json!({
            "source_mode": "manual", "model_root": "/m/flux3", "format": "bf16", "prompt": "edit", "steps": 8, "seed": 7,
            "vl_refs": true, "ae_bf16": false, "fp8_compute": "auto", "reference_max_side": 768,
            "mask_feather_px": 5, "color_match": false, "color_match_local_pct": 30, "color_match_scale_px": 40,
            "vram_step": "auto", "ram_step": "auto", "encoder_on_cpu": false,
        });
        let loaded = settings_from_json(&old, &FLUX3).expect("loads");
        assert_eq!(loaded.postprocess, PostprocessSettings { mask_feather_px: 5, color_match: false, color_match_local_pct: 30, color_match_scale_px: 40 });
        assert_eq!((loaded.steps, loaded.reference_max_side, loaded.seed), (8, 768, Some(7)));
        assert_eq!(loaded.dit_format(&FLUX3), flux3_dit(Flux3DitFormat::Bf16), "a native format id of an earlier build is read unchanged");
        assert_eq!(loaded.encoder_format(&FLUX3), flux3_encoder(Flux3EncoderFormat::Bf16), "no encoder format: the shards it described");
        let mut saved = serde_json::to_value(&loaded).expect("serializes");
        // The keys this build adds; everything else is written back exactly as it was read.
        let added = saved.as_object_mut().expect("an object").remove("text_encoder_format");
        assert_eq!(added, Some(json!("bf16")));
        let stash = saved.as_object_mut().expect("an object").remove("uncached_prompt");
        assert_eq!(stash, Some(json!("")), "an earlier document has no «Нет» stash");
        let runtime = saved.as_object_mut().expect("an object").remove("runtime");
        assert_eq!(runtime, Some(json!("pytorch")), "an earlier document runs on PyTorch");
        let sdcpp = saved.as_object_mut().expect("an object").remove("sdcpp");
        assert_eq!(sdcpp, Some(serde_json::to_value(SdCppRunOptions::default()).expect("serializes")), "an earlier document has the default sd.cpp options");
        let count = saved.as_object_mut().expect("an object").remove("variant_count");
        assert_eq!(count, Some(json!(1)), "an earlier document runs one variant");
        // The retired `vl_refs: true` comes back as both «через энкодер» switches, never by name.
        let region = saved.as_object_mut().expect("an object").remove("region_to_encoder");
        let references = saved.as_object_mut().expect("an object").remove("references_to_encoder");
        assert_eq!((region, references), (Some(json!(true)), Some(json!(true))), "the legacy switch migrates");
        let mut old = old;
        assert_eq!(old.as_object_mut().expect("an object").remove("vl_refs"), Some(json!(true)));
        let mut saved_keys: Vec<&str> = saved.as_object().expect("an object").keys().map(String::as_str).collect();
        saved_keys.sort_unstable();
        let mut old_keys: Vec<&str> = old.as_object().expect("an object").keys().map(String::as_str).collect();
        old_keys.sort_unstable();
        assert_eq!(saved_keys, old_keys);
        assert_eq!(saved, old, "every value is written back where the old build read it");
    }

    /// One persisted field of a FLUX.3 document: its key, a stored value every field differs from
    /// the default with, the default, and a value of the wrong JSON type. All three as the pretty
    /// bytes a save writes.
    struct DocumentField {
        key: &'static str,
        stored: &'static str,
        default: &'static str,
        wrong: &'static str,
    }

    /// Every persisted field, in file order: the document of a FLUX.3 user, field by field.
    const DOCUMENT_FIELDS: [DocumentField; 23] = [
        DocumentField { key: "source_mode", stored: r#""manual""#, default: r#""download""#, wrong: "1" },
        DocumentField { key: "model_root", stored: r#""/home/u/flux3""#, default: r#""""#, wrong: "[]" },
        DocumentField { key: "format", stored: r#""nvfp4""#, default: r#""fp8r""#, wrong: "2" },
        DocumentField { key: "text_encoder_format", stored: r#""q8_0""#, default: r#""bf16""#, wrong: "true" },
        DocumentField { key: "prompt", stored: r#""edit""#, default: r#""Remove any text and sound effects, and restore the background underneath them""#, wrong: "3" },
        DocumentField { key: "uncached_prompt", stored: r#"" kept ""#, default: r#""""#, wrong: "{}" },
        DocumentField { key: "steps", stored: "8", default: "16", wrong: r#""many""# },
        DocumentField { key: "seed", stored: "7", default: "null", wrong: r#""x""# },
        DocumentField { key: "variant_count", stored: "3", default: "1", wrong: "-1" },
        DocumentField { key: "region_to_encoder", stored: "true", default: "false", wrong: r#""yes""# },
        DocumentField { key: "references_to_encoder", stored: "true", default: "false", wrong: "1" },
        DocumentField { key: "ae_bf16", stored: "true", default: "false", wrong: "1" },
        DocumentField { key: "fp8_compute", stored: r#""dequant""#, default: r#""auto""#, wrong: "0" },
        DocumentField { key: "reference_max_side", stored: "768", default: "0", wrong: "-5" },
        DocumentField { key: "mask_feather_px", stored: "5", default: "12", wrong: r#""a""# },
        DocumentField { key: "color_match", stored: "false", default: "true", wrong: "0" },
        DocumentField { key: "color_match_local_pct", stored: "30", default: "60", wrong: "[]" },
        DocumentField { key: "color_match_scale_px", stored: "40", default: "24", wrong: r#""a""# },
        DocumentField { key: "vram_step", stored: r#""half""#, default: r#""auto""#, wrong: "1" },
        DocumentField { key: "ram_step", stored: r#""run""#, default: r#""auto""#, wrong: "1" },
        DocumentField { key: "encoder_on_cpu", stored: "false", default: "true", wrong: "2" },
        DocumentField { key: "runtime", stored: r#""sdcpp""#, default: r#""pytorch""#, wrong: "0" },
        DocumentField {
            key: "sdcpp",
            stored: "{\n    \"text_encoder_on_cpu\": false,\n    \"weights_in_ram\": true,\n    \"vram_budget_gib\": 6.0,\n    \"vae_tiling\": true,\n    \"flash_attention\": \"auto\"\n  }",
            default: "{\n    \"text_encoder_on_cpu\": true,\n    \"weights_in_ram\": false,\n    \"vram_budget_gib\": null,\n    \"vae_tiling\": false,\n    \"flash_attention\": \"auto\"\n  }",
            wrong: "5",
        },
    ];

    /// The pretty document of `fields` (key and value text), the bytes `write_settings_json` writes.
    fn document_bytes<'a>(fields: impl Iterator<Item = (&'a str, &'a str)>) -> String {
        let rows: Vec<String> = fields.map(|(key, value)| format!("  \"{key}\": {value}")).collect();
        format!("{{\n{}\n}}", rows.join(",\n"))
    }

    /// The stored document with one field's value replaced.
    fn stored_with(key: &str, value: &str) -> String {
        document_bytes(DOCUMENT_FIELDS.iter().map(|field| (field.key, if field.key == key { value } else { field.stored })))
    }

    /// Reads a document as the loader does, and answers what the first save writes. The load must
    /// agree with `#[serde(default)]` over `Default` alone, FLUX.3's read before the descriptors
    /// (only a blank prompt differs, the loader's own step).
    fn first_save_of(text: &str) -> Result<String, serde_json::Error> {
        let value: Value = serde_json::from_str(text)?;
        let loaded = settings_from_json(&value, &FLUX3)?;
        let direct: RefEditSettings = serde_json::from_value(value)?;
        assert!(direct == loaded || direct.prompt.trim().is_empty(), "the overlay read another document than #[serde(default)]: {text}");
        serde_json::to_string_pretty(&loaded)
    }

    /// A FLUX.3 settings file of any age: every persisted field comes back byte for byte through a
    /// real save, a missing one writes its default, a wrong type refuses the document (the loader
    /// moves it aside), an unknown key is dropped, an unknown token stays in the file as typed.
    #[test]
    fn an_old_document_writes_these_exact_bytes_on_the_first_save() {
        let defaults = serde_json::to_value(RefEditSettings::default()).expect("serializes");
        let mut persisted: Vec<&str> = defaults.as_object().expect("an object").keys().map(String::as_str).collect();
        persisted.sort_by_key(|key| DOCUMENT_FIELDS.iter().position(|field| field.key == *key));
        assert_eq!(DOCUMENT_FIELDS.iter().map(|field| field.key).collect::<Vec<_>>(), persisted, "the table covers exactly the persisted fields");
        let stored = stored_with("", "");
        let loaded = settings_from_json(&serde_json::from_str(&stored).expect("json"), &FLUX3).expect("loads");
        let dir = std::env::temp_dir().join(format!("ms_ref_edit_first_save_{}", std::process::id()));
        let path = dir.join("flux3_klein_settings.json");
        write_settings_json(&path, &loaded).expect("writes");
        let written = std::fs::read_to_string(&path).expect("reads back");
        std::fs::remove_dir_all(&dir).expect("clean up");
        assert_eq!(written, stored, "a real save of the whole document");

        for field in &DOCUMENT_FIELDS {
            let missing = document_bytes(DOCUMENT_FIELDS.iter().filter(|other| other.key != field.key).map(|other| (other.key, other.stored)));
            assert_eq!(first_save_of(&missing).expect("loads"), stored_with(field.key, field.default), "missing {}", field.key);
            assert!(first_save_of(&stored_with(field.key, field.wrong)).is_err(), "wrong type of {}", field.key);
        }
        let future = stored.replacen('{', "{\n  \"some_future_key\": { \"nested\": 1 },", 1);
        assert_eq!(first_save_of(&future).expect("loads"), stored, "an unknown key is dropped");
        for (key, token) in [("source_mode", r#""elsewhere""#), ("format", r#""int2""#), ("text_encoder_format", r#""q2_k""#), ("fp8_compute", r#""magic""#), ("vram_step", r#""warp""#), ("ram_step", r#""warp""#), ("runtime", r#""onnx""#)] {
            assert_eq!(first_save_of(&stored_with(key, token)).expect("loads"), stored_with(key, token), "an unknown token of {key} stays stored");
        }
        assert_eq!(first_save_of(&stored_with("steps", "500")).expect("loads"), stored_with("steps", "500"), "a range is the wire's business, never the file's");
        assert_eq!(first_save_of(&stored_with("prompt", r#""   ""#)).expect("loads"), stored_with("prompt", DOCUMENT_FIELDS[4].default), "a blank prompt reads as the default");
        let partial_sdcpp = "{\n    \"vae_tiling\": true,\n    \"unknown_option\": 1\n  }";
        let expected_sdcpp = DOCUMENT_FIELDS[22].default.replace("\"vae_tiling\": false", "\"vae_tiling\": true");
        assert_eq!(first_save_of(&stored_with("sdcpp", partial_sdcpp)).expect("loads"), stored_with("sdcpp", &expected_sdcpp), "the sd.cpp object has its own defaults");
        assert_eq!(first_save_of("{}").expect("loads"), document_bytes(DOCUMENT_FIELDS.iter().map(|field| (field.key, field.default))), "an empty document is the defaults");
        assert!(first_save_of("[1, 2]").is_err(), "an array is no document");
    }

    /// Every DiT format travels as a candidate in quality order, a native one without a path, a
    /// GGUF one with the absolute path of its catalog file under the root; the encoder lists
    /// only its GGUF candidates. Both source modes, whatever is selected.
    #[test]
    fn every_format_candidate_travels_with_its_path_under_the_root() {
        let manual_root = std::env::temp_dir().join("ms_flux3_candidates_fictional_root").to_string_lossy().to_string();
        let download = RefEditSettings::default();
        let manual = RefEditSettings { source_mode: "manual".to_string(), model_root: manual_root.clone(), format: "q4_k_m".to_string(), ..RefEditSettings::default() };
        for (settings, root) in [(download, config::flux3_klein_dir().to_string_lossy().to_string()), (manual, manual_root)] {
            let params = settings.normalized(&FLUX3).to_params(&FLUX3, false);
            let dit = params["dit_formats"].as_array().expect("a list");
            let ids: Vec<&str> = dit.iter().map(|entry| entry["id"].as_str().expect("an id")).collect();
            let expected: Vec<&str> = Flux3DitFormat::all().iter().map(|format| format.wire()).collect();
            assert_eq!(ids, expected, "every DiT format, best first");
            for (entry, &format) in dit.iter().zip(Flux3DitFormat::all()) {
                if format.is_gguf() {
                    let path = entry["path"].as_str().expect("a GGUF candidate carries its path");
                    assert_eq!(path, package_path(&root, flux3_klein_dit_relative_path(format)));
                    assert!(Path::new(path).is_absolute(), "{path}");
                    assert!(Path::new(path).starts_with(&root), "{path}");
                } else {
                    assert!(entry.get("path").is_none(), "a native id has no path: {entry}");
                }
            }
            let encoders = params["text_encoder_formats"].as_array().expect("a list");
            let ids: Vec<&str> = encoders.iter().map(|entry| entry["id"].as_str().expect("an id")).collect();
            assert_eq!(ids, ["q8_0", "q4_k_m"], "the GGUF encoders only");
            for entry in encoders {
                let format = Flux3EncoderFormat::from_wire(entry["id"].as_str().expect("an id")).expect("a known id");
                assert_eq!(entry["path"].as_str(), Some(package_path(&root, flux3_klein_encoder_relative_path(format)).as_str()));
            }
            assert_eq!(params["source_root"], json!(root));
        }
    }

    /// FLUX.3's GGUF encoder has no vision file, so both switches are sent off while one is
    /// selected; the stored choices survive and return with the bf16 encoder. Fibo and Qwen GGUF
    /// encoders carry their vision file and keep the switches as stored.
    #[test]
    fn a_gguf_encoder_without_vision_sends_both_switches_off_and_keeps_the_stored_choice() {
        let gguf = RefEditSettings { region_to_encoder: true, references_to_encoder: true, text_encoder_format: "q8_0".to_string(), ..RefEditSettings::default() };
        let normalized = gguf.normalized(&FLUX3);
        assert!(!normalized.region_to_encoder && !normalized.references_to_encoder);
        let params = normalized.to_params(&FLUX3, false);
        assert_eq!((params["region_to_encoder"].clone(), params["references_to_encoder"].clone()), (json!(false), json!(false)));
        assert_eq!(params["text_encoder_format"], json!("q8_0"));
        assert!(gguf.region_to_encoder && gguf.references_to_encoder, "the stored choices are untouched");
        let bf16 = RefEditSettings { text_encoder_format: "bf16".to_string(), ..gguf };
        let params = bf16.normalized(&FLUX3).to_params(&FLUX3, false);
        assert_eq!((params["region_to_encoder"].clone(), params["references_to_encoder"].clone()), (json!(true), json!(true)));
        for desc in [&FIBO2_EDIT, &QWEN_IMAGE21] {
            let gguf = RefEditSettings { text_encoder_format: "q8_0".to_string(), ..RefEditSettings::defaults_for(desc) };
            assert!(gguf.normalized(desc).region_to_encoder, "{}: a GGUF encoder with its vision file keeps the switch", desc.id);
        }
    }

    /// The runtime: an earlier document (no field) and an unknown id read as PyTorch, `sdcpp`
    /// round-trips; the sd.cpp options persist with their own defaults; neither travels to the
    /// backend.
    #[test]
    fn the_runtime_and_the_sdcpp_options_persist_and_never_travel() {
        let old = settings_from_json(&json!({ "prompt": "edit" }), &FLUX3).expect("loads");
        assert_eq!(old.runtime(&FLUX3), ImageEditRuntime::PyTorch);
        assert_eq!(old.sdcpp, SdCppRunOptions::default());
        let unknown = settings_from_json(&json!({ "runtime": "onnx" }), &FLUX3).expect("loads");
        assert_eq!(unknown.runtime(&FLUX3), ImageEditRuntime::PyTorch);
        assert_eq!(unknown.normalized(&FLUX3).runtime, "pytorch");
        let sdcpp = RefEditSettings { runtime: "sdcpp".to_string(), sdcpp: SdCppRunOptions { vae_tiling: true, vram_budget_gib: Some(500.0), ..SdCppRunOptions::default() }, ..RefEditSettings::default() };
        let text = serde_json::to_string(&sdcpp).expect("serializes");
        let back = settings_from_json(&serde_json::from_str(&text).expect("json"), &FLUX3).expect("loads");
        assert_eq!(back, sdcpp);
        assert_eq!(back.runtime(&FLUX3), ImageEditRuntime::SdCpp);
        assert_eq!(back.normalized(&FLUX3).sdcpp.vram_budget_gib, Some(128.0), "the options normalize with the settings");
        let params = sdcpp.normalized(&FLUX3).to_params(&FLUX3, false);
        assert!(params.get("runtime").is_none() && params.get("sdcpp").is_none(), "the backend refuses unknown keys");
    }

    /// On sd.cpp a stored fp8r / nvfp4 falls back to the closest offered format (stepping down in
    /// quality order) while the stored choice is kept; on PyTorch every format runs as stored.
    #[test]
    fn a_format_sd_cpp_lacks_falls_back_to_the_closest_offered() {
        assert_eq!(ref_edit_closest_offered(&FLUX3, flux3_dit(Flux3DitFormat::Fp8r), ImageEditRuntime::SdCpp), flux3_dit(Flux3DitFormat::Q80));
        assert_eq!(ref_edit_closest_offered(&FLUX3, flux3_dit(Flux3DitFormat::Nvfp4), ImageEditRuntime::SdCpp), flux3_dit(Flux3DitFormat::Q4KM));
        for &format in Flux3DitFormat::offered_on(ImageEditRuntime::SdCpp) {
            assert_eq!(ref_edit_closest_offered(&FLUX3, flux3_dit(format), ImageEditRuntime::SdCpp), flux3_dit(format));
        }
        for &format in Flux3DitFormat::all() {
            assert_eq!(ref_edit_closest_offered(&FLUX3, flux3_dit(format), ImageEditRuntime::PyTorch), flux3_dit(format));
        }
        let stored = RefEditSettings { runtime: "sdcpp".to_string(), ..RefEditSettings::default() };
        assert_eq!(stored.dit_format(&FLUX3), flux3_dit(Flux3DitFormat::Fp8r), "the stored choice is kept");
        assert_eq!(stored.run_dit_format(&FLUX3), flux3_dit(Flux3DitFormat::Q80));
        assert_eq!(stored.normalized(&FLUX3).format, "fp8r", "normalizing never rewrites the stored format");
        assert_eq!(RefEditSettings::default().run_dit_format(&FLUX3), flux3_dit(Flux3DitFormat::Fp8r));
    }

    /// A damaged settings file is moved aside and the defaults load; the copy keeps its bytes.
    #[test]
    fn a_damaged_settings_file_is_moved_aside() {
        let dir = std::env::temp_dir().join(format!("ms_flux3_settings_{}_{}", std::process::id(), unix_now_secs()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("flux3_klein_settings.json");
        std::fs::write(&path, b"{ not json").expect("write");
        let load = load_ref_edit_settings_from(&FLUX3, &path, 1_700_000_000);
        assert_eq!(load.settings, RefEditSettings::default());
        let Some(SettingsProblem::MovedAside(aside)) = load.problem.clone() else {
            panic!("expected the file to be moved aside, got {:?}", load.problem);
        };
        assert!(!load.save_blocked());
        assert_eq!(std::fs::read(&aside).expect("aside copy"), b"{ not json");
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    /// The `dit_formats` every call carries, in quality order; `<ROOT>` and the `/` separators
    /// are resolved by [`expand_wire_golden`].
    const GOLDEN_DIT_FORMATS: &str = r#"[{"id":"bf16"},{"id":"fp8r"},{"id":"q8_0","path":"<ROOT>/transformer_gguf/flux-3-image-klein-Q8_0.gguf"},{"id":"q6_k","path":"<ROOT>/transformer_gguf/flux-3-image-klein-Q6_K.gguf"},{"id":"q5_k_m","path":"<ROOT>/transformer_gguf/flux-3-image-klein-Q5_K_M.gguf"},{"id":"nvfp4"},{"id":"q4_k_m","path":"<ROOT>/transformer_gguf/flux-3-image-klein-Q4_K_M.gguf"}]"#;

    /// The `text_encoder_formats` every call carries: the GGUF encoders only.
    const GOLDEN_ENCODER_FORMATS: &str = r#"[{"id":"q8_0","path":"<ROOT>/text_encoder_gguf/Qwen3VL-4B-Instruct-Q8_0.gguf"},{"id":"q4_k_m","path":"<ROOT>/text_encoder_gguf/Qwen3VL-4B-Instruct-Q4_K_M.gguf"}]"#;

    /// `text` as it stands inside a JSON string (a Windows root or separator is escaped).
    fn json_escaped(text: &str) -> String {
        Value::from(text).to_string().trim_matches('"').to_string()
    }

    /// A golden `params` text for the package `root`. The root and the path separator are the
    /// only machine facts in those bytes: the download root derives from the data directory and
    /// `package_path` joins with the platform's separator. On a unix machine the separator step
    /// changes nothing, so the rest of the golden compares byte for byte.
    fn expand_wire_golden(golden: &str, root: &str) -> String {
        golden
            .replace("<DIT_FORMATS>", GOLDEN_DIT_FORMATS)
            .replace("<ENCODER_FORMATS>", GOLDEN_ENCODER_FORMATS)
            .replace('/', &json_escaped(std::path::MAIN_SEPARATOR_STR))
            .replace("<ROOT>", &json_escaped(root))
    }

    /// The bytes of a fresh settings file, in the struct's field order with the post-process
    /// keys flattened at their place. A characterization golden: every later engine shares this
    /// struct, and FLUX.3's document must not move by a byte.
    #[test]
    fn the_default_document_bytes_are_pinned() {
        let text = serde_json::to_string(&RefEditSettings::default()).expect("serializes");
        assert_eq!(
            text,
            r#"{"source_mode":"download","model_root":"","format":"fp8r","text_encoder_format":"bf16","prompt":"Remove any text and sound effects, and restore the background underneath them","uncached_prompt":"","steps":16,"seed":null,"variant_count":1,"region_to_encoder":false,"references_to_encoder":false,"ae_bf16":false,"fp8_compute":"auto","reference_max_side":0,"mask_feather_px":12,"color_match":true,"color_match_local_pct":60,"color_match_scale_px":24,"vram_step":"auto","ram_step":"auto","encoder_on_cpu":true,"runtime":"pytorch","sdcpp":{"text_encoder_on_cpu":true,"weights_in_ram":false,"vram_budget_gib":null,"vae_tiling":false,"flash_attention":"auto"}}"#
        );
    }

    /// The `params` bytes of the selection classes (sorted keys: `preserve_order` is banned in
    /// this workspace): the defaults; a GGUF DiT with both «через энкодер» switches on; a GGUF
    /// encoder, where stored switches are sent off; a manual root under a fictional path with every expert value
    /// moved. Together they fix each key of `to_params`, the format candidates included.
    #[test]
    fn the_params_bytes_are_pinned_for_each_selection() {
        let download_root = config::flux3_klein_dir().to_string_lossy().to_string();
        let manual_root = "/home/u/flux3-package";
        let cases: [(&str, RefEditSettings, bool, &str, &str); 4] = [
            (
                "defaults",
                RefEditSettings::default(),
                false,
                &download_root,
                r#"{"ae_dtype":"float32","dit_formats":<DIT_FORMATS>,"encoder_on_cpu":true,"format":"fp8r","fp8_compute":"auto","prompt":"Remove any text and sound effects, and restore the background underneath them","prompt_cache_precision_order":["bf16","q8_0","q4_k_m"],"prompt_library":"flux3_klein","ram_step":"auto","reference_max_pixels":null,"references_to_encoder":false,"region_to_encoder":false,"seed":null,"source_root":"<ROOT>","steps":16,"text_encoder_format":"bf16","text_encoder_formats":<ENCODER_FORMATS>,"vram_step":"auto","whole_region":false}"#,
            ),
            (
                "GGUF DiT + both switches",
                RefEditSettings { format: "q4_k_m".to_string(), region_to_encoder: true, references_to_encoder: true, ..RefEditSettings::default() },
                false,
                &download_root,
                r#"{"ae_dtype":"float32","dit_formats":<DIT_FORMATS>,"encoder_on_cpu":true,"format":"q4_k_m","fp8_compute":"auto","prompt":"Remove any text and sound effects, and restore the background underneath them","prompt_cache_precision_order":["bf16","q8_0","q4_k_m"],"prompt_library":"flux3_klein","ram_step":"auto","reference_max_pixels":null,"references_to_encoder":true,"region_to_encoder":true,"seed":null,"source_root":"<ROOT>","steps":16,"text_encoder_format":"bf16","text_encoder_formats":<ENCODER_FORMATS>,"vram_step":"auto","whole_region":false}"#,
            ),
            (
                "GGUF encoder with stored switches",
                RefEditSettings { format: "q6_k".to_string(), text_encoder_format: "q8_0".to_string(), region_to_encoder: true, references_to_encoder: true, ..RefEditSettings::default() },
                false,
                &download_root,
                r#"{"ae_dtype":"float32","dit_formats":<DIT_FORMATS>,"encoder_on_cpu":true,"format":"q6_k","fp8_compute":"auto","prompt":"Remove any text and sound effects, and restore the background underneath them","prompt_cache_precision_order":["bf16","q8_0","q4_k_m"],"prompt_library":"flux3_klein","ram_step":"auto","reference_max_pixels":null,"references_to_encoder":false,"region_to_encoder":false,"seed":null,"source_root":"<ROOT>","steps":16,"text_encoder_format":"q8_0","text_encoder_formats":<ENCODER_FORMATS>,"vram_step":"auto","whole_region":false}"#,
            ),
            (
                "manual root, every expert value moved",
                RefEditSettings {
                    source_mode: "manual".to_string(),
                    model_root: format!("  {manual_root} "),
                    text_encoder_format: "q4_k_m".to_string(),
                    prompt: "  remove the sfx ".to_string(),
                    steps: 8,
                    seed: Some(42),
                    ae_bf16: true,
                    fp8_compute: "dequant".to_string(),
                    reference_max_side: 768,
                    vram_step: "half".to_string(),
                    ram_step: "run".to_string(),
                    encoder_on_cpu: false,
                    ..RefEditSettings::default()
                },
                true,
                manual_root,
                r#"{"ae_dtype":"bfloat16","dit_formats":<DIT_FORMATS>,"encoder_on_cpu":false,"format":"fp8r","fp8_compute":"dequant","prompt":"remove the sfx","prompt_cache_precision_order":["bf16","q8_0","q4_k_m"],"prompt_library":"flux3_klein","ram_step":"run","reference_max_pixels":589824,"references_to_encoder":false,"region_to_encoder":false,"seed":42,"source_root":"<ROOT>","steps":8,"text_encoder_format":"q4_k_m","text_encoder_formats":<ENCODER_FORMATS>,"vram_step":"half","whole_region":true}"#,
            ),
        ];
        for (name, settings, whole_region, root, golden) in cases {
            let text = serde_json::to_string(&settings.normalized(&FLUX3).to_params(&FLUX3, whole_region)).expect("serializes");
            assert_eq!(text, expand_wire_golden(golden, root), "{name}");
        }
    }

    /// The names FLUX.3 owns on disk and the limits its panel and wire speak.
    #[test]
    fn the_settings_file_the_package_folder_and_the_limits_are_pinned() {
        assert_eq!(config::flux3_klein_settings_path().file_name().and_then(|name| name.to_str()), Some("flux3_klein_settings.json"));
        assert_eq!(config::flux3_klein_dir().file_name().and_then(|name| name.to_str()), Some("FLUX.3-image-klein"));
        assert_eq!((FLUX3.steps.min, FLUX3.steps.max, FLUX3.steps.default), (1, 64, 16));
        assert_eq!(REF_EDIT_REFERENCE_CAP_SIDES, [0, 512, 768, 1024]);
    }
}
