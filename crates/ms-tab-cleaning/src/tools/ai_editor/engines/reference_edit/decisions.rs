/*
File: cleaning/tools/ai_editor/engines/reference_edit/decisions.rs

Purpose:
The PURE decisions the reference-edit panel renders: which readiness line to show, whether a run
may start, what the seed field means, how a backend stage is named, what a finished run says,
which catalog bundle the selection needs, how a weight-format row is captioned, and what the
shared prompt-cache gate knows about the typed text and the current encoder.
None of them touches a `Ui`, a channel or the disk, so each is asserted without a frame.

Key structures:
- `RefEditReadinessLine`, `RefEditLineTone`, `RefEditMemorySummary`, `RefEditSeedInput`

Key functions:
- `ref_edit_readiness_line()`, `ref_edit_run_block_reason()`, `parse_seed_input()`,
  `ref_edit_stage_label()`, `ref_edit_run_done_status()`
- the Stable-Diffusion.cpp runtime: `ref_edit_sdcpp_readiness_line()`, `ref_edit_torch_block_reason()`,
  `ref_edit_sdcpp_run_block_reason()`, `ref_edit_sdcpp_format_fallback_line()`, `REF_EDIT_SDCPP_SEED_MAX`
- `ref_edit_catalog_bundle()`; the gated-repository / bundle-state / job rules over it are the
  shared `../shared/catalog_download.rs`
- `ref_edit_encoder_format_hint()`, `ref_edit_dit_format_row()`, `ref_edit_encoder_format_row()`
- `ref_edit_cache_context()`, `ref_edit_encoder_caption()` (the prompt library's engine facts; the
  gates, the line and the jobs are `../shared/prompt_cache.rs`)

Notes:
The size rule is NOT here: validity is `region_edit_v2::geometry::check_size` over
the descriptor's `frame`, and the run path asks the shared `region_size_refusal`.
*/

use super::*;

/// The tone a one-line verdict is drawn in (`ms_theme::status` colours or plain small text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefEditLineTone {
    Ok,
    Warn,
    Neutral,
}

/// The memory forecast as the readiness line carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RefEditMemorySummary {
    /// The one-line forecast of the whole run (`large_model_resources::forecast_line`).
    pub(super) line: String,
    /// The backend's verdict; `false` turns the line amber.
    pub(super) fits: bool,
}

/// What the always-visible readiness line reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RefEditReadinessLine {
    /// Everything is there; `memory` is the forecast when one has landed.
    Ready { memory: Option<RefEditMemorySummary> },
    /// Parts are missing (the localized list); «Установить» is offered.
    Missing { components: String },
    /// `.status` names nothing missing (or has not answered), but the catalog bundle of the
    /// selection is known to be incomplete (download mode): «Установить» opens the block that
    /// fetches it.
    BundleMissing,
    /// Manual mode without a folder; «Установить» is offered (it opens the section).
    NoRoot,
    /// Manual mode with a folder that is not an absolute path; «Установить» is offered (it
    /// opens the section, where the folder is fixed).
    RootNotAbsolute,
    /// No answer yet: neutral, no button.
    Unknown,
    /// Stable-Diffusion.cpp: the files of the selection are being checked (neutral, no button).
    SdcppFilesChecking,
    /// Stable-Diffusion.cpp: the files are there and fit together.
    SdcppFilesReady,
    /// Stable-Diffusion.cpp: the files are missing or unusable (the localized reason);
    /// «Установить» is offered.
    SdcppFilesRefused(String),
}

impl RefEditReadinessLine {
    /// The colour of the line.
    pub(super) fn tone(&self) -> RefEditLineTone {
        match self {
            Self::Ready { memory: Some(summary) } if !summary.fits => RefEditLineTone::Warn,
            Self::Ready { .. } | Self::SdcppFilesReady => RefEditLineTone::Ok,
            Self::Missing { .. } | Self::BundleMissing | Self::NoRoot | Self::RootNotAbsolute | Self::SdcppFilesRefused(_) => RefEditLineTone::Warn,
            Self::Unknown | Self::SdcppFilesChecking => RefEditLineTone::Neutral,
        }
    }

    /// Whether «Установить» is offered beside the line.
    pub(super) fn offers_install(&self) -> bool {
        matches!(self, Self::Missing { .. } | Self::BundleMissing | Self::NoRoot | Self::RootNotAbsolute | Self::SdcppFilesRefused(_))
    }

    /// The localized text.
    pub(super) fn text(&self) -> String {
        match self {
            Self::Ready { memory: Some(summary) } => tf!("cleaning.tools.reference_edit.model_ready_memory_status", memory = summary.line),
            Self::Ready { memory: None } => t!("cleaning.tools.reference_edit.model_ready_status").to_string(),
            Self::Missing { components } => tf!("cleaning.tools.reference_edit.model_missing_status", components = components),
            Self::BundleMissing => t!("cleaning.tools.reference_edit.bundle_missing_status").to_string(),
            Self::NoRoot => t!("cleaning.tools.reference_edit.model_root_missing_status").to_string(),
            Self::RootNotAbsolute => t!("cleaning.tools.reference_edit.model_root_not_absolute_status").to_string(),
            Self::Unknown => t!("cleaning.tools.reference_edit.model_readiness_unknown_status").to_string(),
            Self::SdcppFilesChecking => t!("cleaning.tools.reference_edit.sdcpp_files_checking_status").to_string(),
            Self::SdcppFilesReady => t!("cleaning.tools.reference_edit.sdcpp_files_ready_status").to_string(),
            Self::SdcppFilesRefused(reason) => tf!("cleaning.tools.reference_edit.sdcpp_files_error", err = reason),
        }
    }
}

/// Turns the model verdict into the readiness line; `memory` counts only for `Ready`.
///
/// `bundle_missing` is whether the catalog bundle of the selection is known to be not fully
/// downloaded (`catalog_bundle_missing`; always `false` in manual mode). It turns a `Ready` or
/// `Unknown` verdict into [`RefEditReadinessLine::BundleMissing`]; a `Missing` verdict keeps its
/// own line (it names the parts). It never gates a run: that stays the `.status` verdict.
#[must_use]
pub(super) fn ref_edit_readiness_line(desc: &EngineDescriptor, readiness: &RefEditModelReadiness, bundle_missing: bool, memory: Option<RefEditMemorySummary>) -> RefEditReadinessLine {
    match readiness {
        RefEditModelReadiness::Ready | RefEditModelReadiness::Unknown if bundle_missing => RefEditReadinessLine::BundleMissing,
        RefEditModelReadiness::Ready => RefEditReadinessLine::Ready { memory },
        RefEditModelReadiness::Missing(missing) => RefEditReadinessLine::Missing { components: missing.names(desc) },
        RefEditModelReadiness::NoRoot => RefEditReadinessLine::NoRoot,
        RefEditModelReadiness::RootNotAbsolute => RefEditReadinessLine::RootNotAbsolute,
        RefEditModelReadiness::Unknown => RefEditReadinessLine::Unknown,
    }
}

/// The files line of the Stable-Diffusion.cpp runtime (the runtime's own readiness is the shared
/// line above it). `bundle_missing` (download mode, the catalog bundle known incomplete) takes a
/// checking, ready or file-refused state, so the line offers the block that fetches the files; a
/// root problem keeps its own line.
#[must_use]
pub(super) fn ref_edit_sdcpp_readiness_line(files: &RefEditSdcppFilesState, bundle_missing: bool) -> RefEditReadinessLine {
    match files {
        RefEditSdcppFilesState::Refused(RefEditSdcppFilesError::NoRoot) => RefEditReadinessLine::NoRoot,
        RefEditSdcppFilesState::Refused(RefEditSdcppFilesError::RootNotAbsolute) => RefEditReadinessLine::RootNotAbsolute,
        RefEditSdcppFilesState::Checking | RefEditSdcppFilesState::Ready | RefEditSdcppFilesState::Refused(RefEditSdcppFilesError::Files(_)) if bundle_missing => RefEditReadinessLine::BundleMissing,
        RefEditSdcppFilesState::Checking => RefEditReadinessLine::SdcppFilesChecking,
        RefEditSdcppFilesState::Ready => RefEditReadinessLine::SdcppFilesReady,
        RefEditSdcppFilesState::Refused(RefEditSdcppFilesError::Files(err)) => RefEditReadinessLine::SdcppFilesRefused(err.to_string()),
    }
}

/// The largest seed a Stable-Diffusion.cpp run takes: its seed is a signed 64-bit integer whose
/// negative values mean "random".
pub(super) const REF_EDIT_SDCPP_SEED_MAX: u64 = i64::MAX.unsigned_abs();

/// The engine's half of the PyTorch requirement: PyTorch selected while Torch is missing names
/// the way out (switch to Stable-Diffusion.cpp) — but only where the sd.cpp route is available
/// (`sdcpp_available`: the shared `sdcpp_route_available`, platform and `--no-ai` included);
/// elsewhere `None`, and the host's generic «needs PyTorch» refusal applies.
#[must_use]
pub(super) fn ref_edit_torch_block_reason(runtime: ImageEditRuntime, torch_available: bool, sdcpp_available: bool) -> Option<String> {
    match runtime {
        ImageEditRuntime::PyTorch if !torch_available && sdcpp_available => Some(t!("cleaning.tools.sdcpp.torch_missing_hint").to_string()),
        ImageEditRuntime::PyTorch | ImageEditRuntime::SdCpp => None,
    }
}

/// The first reason a run on Stable-Diffusion.cpp cannot start, or `None`.
///
/// In order: the runtime itself (`runtime_block`, the shared readiness's
/// `SdCppReadiness::run_block_reason`), the files (still being checked — a run needs the
/// validated paths —, or refused with their reason), an empty prompt, an invalid seed field and a
/// pinned seed above [`REF_EDIT_SDCPP_SEED_MAX`].
#[must_use]
pub(super) fn ref_edit_sdcpp_run_block_reason(settings: &RefEditSettings, runtime_block: Option<String>, files: &RefEditSdcppFilesState, seed: RefEditSeedInput) -> Option<String> {
    if runtime_block.is_some() {
        return runtime_block;
    }
    match files {
        RefEditSdcppFilesState::Checking => return Some(t!("cleaning.tools.reference_edit.sdcpp_files_checking_status").to_string()),
        RefEditSdcppFilesState::Refused(err) => return Some(err.message()),
        RefEditSdcppFilesState::Ready => {}
    }
    if settings.prompt.trim().is_empty() {
        return Some(t!("cleaning.tools.reference_edit.prompt_required_error").to_string());
    }
    match seed {
        RefEditSeedInput::Invalid => Some(t!("cleaning.tools.reference_edit.seed_invalid_error").to_string()),
        RefEditSeedInput::Pinned(value) if value > REF_EDIT_SDCPP_SEED_MAX => Some(tf!("cleaning.tools.reference_edit.sdcpp_seed_range_error", max = REF_EDIT_SDCPP_SEED_MAX)),
        RefEditSeedInput::Pinned(_) | RefEditSeedInput::Random => None,
    }
}

/// The one line under the DiT picker on Stable-Diffusion.cpp when the stored format is one it
/// cannot run (FLUX.3: fp8r, nvfp4): which format runs instead. `None` on PyTorch or for an offered
/// format.
#[must_use]
pub(super) fn ref_edit_sdcpp_format_fallback_line(desc: &EngineDescriptor, settings: &RefEditSettings) -> Option<String> {
    let stored = settings.dit_format(desc);
    let used = settings.run_dit_format(desc);
    (stored != used).then(|| tf!("cleaning.tools.reference_edit.sdcpp_format_fallback_status", stored = (desc.dit_label)(stored), used = (desc.dit_label)(used)))
}

/// What the seed field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefEditSeedInput {
    /// Empty: every run draws a fresh random seed (the backend's, echoed back).
    Random,
    /// A whole number in `0..=u64::MAX`: every run uses it.
    Pinned(u64),
    /// Anything else: the run is refused until it is fixed, never silently randomized.
    Invalid,
}

impl RefEditSeedInput {
    /// The value the settings persist: `Some` only for a pinned seed. `Invalid` has none and
    /// keeps the previous stored value (the field is what is wrong, not the setting).
    pub(super) fn seed(self) -> Option<Option<u64>> {
        match self {
            Self::Random => Some(None),
            Self::Pinned(seed) => Some(Some(seed)),
            Self::Invalid => None,
        }
    }
}

/// Reads the seed field: blank = random, a whole number = pinned, anything else = invalid.
#[must_use]
pub(super) fn parse_seed_input(text: &str) -> RefEditSeedInput {
    let text = text.trim();
    if text.is_empty() {
        return RefEditSeedInput::Random;
    }
    text.parse::<u64>().map_or(RefEditSeedInput::Invalid, RefEditSeedInput::Pinned)
}

/// The first reason a run cannot start that this engine sees, or `None`.
///
/// The region size and the empty mask belong to the host (`constraints()`, `allows_empty_mask()`).
/// `Unknown` readiness never blocks — the backend keeps the final word and refuses with its own
/// message.
#[must_use]
pub(super) fn ref_edit_run_block_reason(desc: &EngineDescriptor, settings: &RefEditSettings, readiness: &RefEditModelReadiness, seed: RefEditSeedInput) -> Option<String> {
    match readiness {
        RefEditModelReadiness::NoRoot => return Some(t!("cleaning.tools.reference_edit.model_root_required_error").to_string()),
        RefEditModelReadiness::RootNotAbsolute => return Some(t!("cleaning.tools.reference_edit.model_root_not_absolute_error").to_string()),
        RefEditModelReadiness::Missing(missing) => {
            let components = missing.names(desc);
            return Some(match settings.source_mode() {
                RefEditSourceMode::Download => tf!("cleaning.tools.reference_edit.model_not_downloaded_error", components = components),
                RefEditSourceMode::Manual => (desc.texts.components_missing)(&components),
            });
        }
        RefEditModelReadiness::Unknown | RefEditModelReadiness::Ready => {}
    }
    if settings.prompt.trim().is_empty() {
        return Some(t!("cleaning.tools.reference_edit.prompt_required_error").to_string());
    }
    if seed == RefEditSeedInput::Invalid {
        return Some(t!("cleaning.tools.reference_edit.seed_invalid_error").to_string());
    }
    None
}

/// The localized name of a backend progress `stage` (`region.progress_stages()`), `None` for
/// an id this build does not know (the bar then shows the backend's own label).
#[must_use]
pub(super) fn ref_edit_stage_label(stage: &str) -> Option<&'static str> {
    Some(match stage {
        "prepare" => t!("cleaning.tools.reference_edit.stage_prepare"),
        "dit_load" => t!("cleaning.tools.reference_edit.stage_dit_load"),
        "ae_load" => t!("cleaning.tools.reference_edit.stage_ae_load"),
        "dit_offload" => t!("cleaning.tools.reference_edit.stage_dit_offload"),
        "encoder_load" => t!("cleaning.tools.reference_edit.stage_encoder_load"),
        "encode" => t!("cleaning.tools.reference_edit.stage_encode"),
        "encoder_release" => t!("cleaning.tools.reference_edit.stage_encoder_release"),
        "ref_encode" => t!("cleaning.tools.reference_edit.stage_ref_encode"),
        "dit_restore" => t!("cleaning.tools.reference_edit.stage_dit_restore"),
        "denoise" => t!("cleaning.tools.reference_edit.stage_denoise"),
        "dit_offload_decode" => t!("cleaning.tools.reference_edit.stage_dit_offload_decode"),
        "decode" => t!("cleaning.tools.reference_edit.stage_decode"),
        _ => return None,
    })
}

/// Every stage id the backend sends, in its order (`region.progress_stages()`); the catalog
/// test walks it.
#[cfg(test)]
pub(super) const REF_EDIT_STAGES: [&str; 12] = [
    "prepare", "dit_load", "ae_load", "dit_offload", "encoder_load", "encode", "encoder_release", "ref_encode", "dit_restore", "denoise",
    "dit_offload_decode", "decode",
];

/// The engine's line about a finished run: the seed it used (so a good result can be
/// repeated), and for a degraded run the step pair it actually ran as.
#[must_use]
pub(super) fn ref_edit_run_done_status(seed: u64, degraded: Option<&RunDegraded>) -> String {
    match degraded {
        Some(degraded) => {
            let unknown = || t!("large_models.step.unknown_label").to_string();
            tf!(
                "cleaning.tools.reference_edit.run_degraded_status",
                seed = seed,
                vram = degraded.vram.map_or_else(unknown, |step| step.label().to_string()),
                ram = degraded.ram.map_or_else(unknown, |step| step.label().to_string())
            )
        }
        None => tf!("cleaning.tools.reference_edit.run_done_status", seed = seed),
    }
}

/// The catalog bundle the CURRENT selection needs in download mode, for the selected runtime
/// and the DiT format it runs (`run_dit_format`, the descriptor's `bundle`). FLUX.3: on PyTorch
/// base, root DiT config for bf16 / GGUF, DiT, encoder; on Stable-Diffusion.cpp base, DiT, encoder.
/// Empty in manual mode, which never draws or probes a catalog block. Pure: no disk access.
#[must_use]
pub(super) fn ref_edit_catalog_bundle(desc: &EngineDescriptor, settings: &RefEditSettings) -> Vec<&'static ExternalModelSpec> {
    match settings.source_mode() {
        RefEditSourceMode::Download => (desc.bundle)(settings.runtime(desc), settings.run_dit_format(desc), settings.encoder_format(desc)),
        RefEditSourceMode::Manual => Vec::new(),
    }
}

/// The hover of one text-encoder format row (FLUX.3's GGUF encoder also closes the references
/// in the encoder, D6).
#[must_use]
pub(super) fn ref_edit_encoder_format_hint(desc: &EngineDescriptor, format: FormatChoice) -> &'static str {
    if format.is_gguf() { (desc.texts.gguf_encoder_hint)() } else { (desc.texts.bf16_encoder_hint)() }
}

/// Appends the installed mark: a literal glyph, as in FLUX.2 klein's format rows.
fn with_installed_mark(label: String, installed: bool) -> String {
    if installed { format!("{label} ✓") } else { label }
}

/// The row (and closed-combo) caption of a DiT format: its name with the download size of its
/// catalog spec, and a trailing ✓ when `status` (already guarded to the current root) says its
/// file is there. No answer claims nothing.
#[must_use]
pub(super) fn ref_edit_dit_format_row(desc: &EngineDescriptor, format: FormatChoice, status: Option<&RefEditStatus>) -> String {
    let label = tf!("cleaning.tools.reference_edit.format_sized_label", format = (desc.dit_label)(format), size = format_gib((desc.dit_bytes)(format)));
    with_installed_mark(label, status.is_some_and(|status| status.dit_available(format)))
}

/// The row caption of a text-encoder format: name, catalog download size, ✓ when present.
#[must_use]
pub(super) fn ref_edit_encoder_format_row(desc: &EngineDescriptor, format: FormatChoice, status: Option<&RefEditStatus>) -> String {
    let label = tf!("cleaning.tools.reference_edit.format_sized_label", format = (desc.encoder_label)(format), size = format_gib((desc.encoder_bytes)(format)));
    with_installed_mark(label, status.is_some_and(|status| status.encoder_available(format)))
}

/// The encoder source id of every library entry of this engine: a model here has one encoder
/// family (FLUX.3: the stock Qwen3-VL in bf16 shards or a GGUF quant), so the source is always
/// `stock` (D12).
const REF_EDIT_PROMPT_ENCODER_SOURCE: &str = "stock";

/// The precision id of a weight-only fp8 encode in the shared gate. FLUX.3 has no fp8 encoder,
/// so no FLUX.3 entry carries it; an entry that did would rank after every known format
/// (`PromptLibraryCaps::rank`), exactly as the backend ranks an unknown id.
const REF_EDIT_PROMPT_PRECISION_FP8: &str = "fp8";

/// What the shared «Кэшировать» gate knows about the typed text and the encoder `settings`
/// select:
/// - an encoder is always configured (download mode derives it; manual mode reads it under the
///   package folder, whose absence is the readiness line's business);
/// - `current` is `(stock, <encoder format id>)` in DOWNLOAD mode, where the catalog names the
///   encoder files, and `None` in manual mode (no "more precise" check then);
/// - the ranking is the library's (`PromptLibraryCaps::rank`);
/// - while an image goes to the encoder (`text_mode_in_effect` false) caching is closed with
///   that reason: the encoding then depends on the pixels, so no library entry can serve it.
#[must_use]
pub(super) fn ref_edit_cache_context<'a>(desc: &EngineDescriptor, library: &PromptLibraryCaps, settings: &'a RefEditSettings) -> CacheContext<'a> {
    let current = match settings.source_mode() {
        RefEditSourceMode::Download => Some((REF_EDIT_PROMPT_ENCODER_SOURCE.to_string(), settings.encoder_format(desc).wire.to_string())),
        RefEditSourceMode::Manual => None,
    };
    CacheContext {
        prompt: &settings.prompt,
        encoder_configured: true,
        current,
        rank: library.rank,
        fp8_id: REF_EDIT_PROMPT_PRECISION_FP8,
        engine_block: (!settings.text_mode_in_effect(desc)).then(|| t!("cleaning.tools.reference_edit.prompt_cache_images_tooltip").to_string()),
    }
}

/// The localized name of the encoder that made a library entry: the encoder format's own name
/// (`BF16` shards / `GGUF <quant>`), an unknown format id verbatim, else the backend's
/// `encoder_label`. Empty only when the entry says nothing at all (the shared line then names
/// no encoder).
#[must_use]
pub(super) fn ref_edit_encoder_caption(desc: &EngineDescriptor, entry: &PromptLibraryEntry) -> String {
    let format = entry.encoder_format.trim();
    if let Some(known) = desc.encoder_choice(format) {
        return (desc.encoder_label)(known);
    }
    if !format.is_empty() {
        return format.to_string();
    }
    entry.encoder_label.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(file: &str, format: &str, current: Option<bool>) -> PromptLibraryEntry {
        PromptLibraryEntry {
            file: file.to_string(),
            encoder_source: REF_EDIT_PROMPT_ENCODER_SOURCE.to_string(),
            encoder_format: format.to_string(),
            current_encoder: current,
            ..PromptLibraryEntry::default()
        }
    }

    fn preset(name: &str, entries: Vec<PromptLibraryEntry>) -> PromptLibraryText {
        PromptLibraryText { prompt: FLUX3.default_prompt.to_string(), name: name.to_string(), selected: entries[0].clone(), entries }
    }

    /// The shared gate over the FLUX.3 context of `settings`, backend ready.
    fn ref_edit_cache_button(settings: &RefEditSettings, hit: Option<&PromptLibraryText>, name: &str, prompt_cached: Option<bool>) -> CacheButton {
        cache_button(&ref_edit_cache_context(&FLUX3, flux3_library(), settings), hit, name, prompt_cached, Some(true), true)
    }

    /// With an image in the encoder «Кэшировать» is closed with that reason, right after
    /// readiness — either switch alone does it; a GGUF encoder (no image can reach it) keeps it
    /// open.
    #[test]
    fn caching_is_closed_while_an_image_goes_to_the_encoder() {
        let _locale = english();
        let closed = CacheButton::Closed(CacheBlock::Engine(t!("cleaning.tools.reference_edit.prompt_cache_images_tooltip").to_string()));
        let both = RefEditSettings { region_to_encoder: true, references_to_encoder: true, ..RefEditSettings::default() };
        assert_eq!(ref_edit_cache_button(&both, None, "", None), closed);
        assert_eq!(cache_button(&ref_edit_cache_context(&FLUX3, flux3_library(), &both), None, "", None, None, false), CacheButton::Closed(CacheBlock::NotReady));
        let region = RefEditSettings { region_to_encoder: true, ..RefEditSettings::default() };
        assert_eq!(ref_edit_cache_button(&region, None, "", None), closed);
        let references = RefEditSettings { references_to_encoder: true, ..RefEditSettings::default() };
        assert_eq!(ref_edit_cache_button(&references, None, "", None), closed, "the marks may travel as a reference: conservative");
        let gguf = RefEditSettings { text_encoder_format: "q8_0".to_string(), ..both };
        assert_eq!(ref_edit_cache_button(&gguf, None, "", None), CacheButton::Cache);
        assert_eq!(ref_edit_cache_button(&RefEditSettings::default(), None, "", None), CacheButton::Cache);
        let blank = RefEditSettings { prompt: " ".to_string(), ..RefEditSettings::default() };
        assert_eq!(ref_edit_cache_button(&blank, None, "", None), CacheButton::Closed(CacheBlock::NothingToEncode));
    }

    /// A strictly more precise entry closes a download-mode build; manual mode knows no current
    /// encoder and never closes for that reason.
    #[test]
    fn a_more_precise_entry_closes_caching_in_download_mode() {
        let q4 = RefEditSettings { text_encoder_format: "q4_k_m".to_string(), ..RefEditSettings::default() };
        let q8 = entry("q8.msprompt", "q8_0", Some(false));
        let hit = preset("sfx", vec![q8.clone()]);
        assert_eq!(ref_edit_cache_button(&q4, Some(&hit), "sfx", Some(true)), CacheButton::Closed(CacheBlock::MorePrecise(q8)));
        let bf16 = RefEditSettings::default();
        assert_eq!(ref_edit_cache_button(&bf16, Some(&hit), "sfx", Some(true)), CacheButton::Cache, "a less precise entry keeps it open");
        let manual = RefEditSettings { source_mode: "manual".to_string(), model_root: "/m/flux3".to_string(), ..q4 };
        assert_eq!(ref_edit_cache_button(&manual, Some(&hit), "sfx", Some(true)), CacheButton::Cache);
        // `.status` says the prompt is not served: the build stays open whatever the library holds.
        assert_eq!(ref_edit_cache_button(&RefEditSettings { text_encoder_format: "q4_k_m".to_string(), ..RefEditSettings::default() }, Some(&hit), "sfx", Some(false)), CacheButton::Cache);
    }

    /// The current encoder's own entry closes caching; a different name renames it.
    #[test]
    fn an_entry_of_the_current_encoder_offers_only_a_rename() {
        let settings = RefEditSettings::default();
        let hit = preset("sfx", vec![entry("a.msprompt", "bf16", Some(true))]);
        assert_eq!(ref_edit_cache_button(&settings, Some(&hit), "sfx", Some(true)), CacheButton::Closed(CacheBlock::AlreadyCached));
        assert_eq!(ref_edit_cache_button(&settings, Some(&hit), "sound effects", Some(true)), CacheButton::Rename);
    }

    /// The caption names the encoder format; an unknown id is shown verbatim, an empty one
    /// falls back to the backend's label.
    #[test]
    fn the_encoder_caption_names_the_format() {
        let _locale = english();
        assert_eq!(ref_edit_encoder_caption(&FLUX3, &entry("a", "bf16", None)), (FLUX3.encoder_label)(flux3_encoder(Flux3EncoderFormat::Bf16)));
        assert!(ref_edit_encoder_caption(&FLUX3, &entry("a", "q4_k_m", None)).contains("Q4_K_M"));
        assert_eq!(ref_edit_encoder_caption(&FLUX3, &entry("a", "q2_k", None)), "q2_k");
        let labelled = PromptLibraryEntry { encoder_label: "text_encoder".to_string(), ..PromptLibraryEntry::default() };
        assert_eq!(ref_edit_encoder_caption(&FLUX3, &labelled), "text_encoder");
        assert_eq!(ref_edit_encoder_caption(&FLUX3, &PromptLibraryEntry::default()), "");
    }

    /// Blank is random, a number is pinned (the full u64 range), anything else is refused.
    #[test]
    fn the_seed_field_reads_blank_as_random() {
        assert_eq!(parse_seed_input(""), RefEditSeedInput::Random);
        assert_eq!(parse_seed_input("   "), RefEditSeedInput::Random);
        assert_eq!(parse_seed_input(" 42 "), RefEditSeedInput::Pinned(42));
        assert_eq!(parse_seed_input("18446744073709551615"), RefEditSeedInput::Pinned(u64::MAX));
        assert_eq!(parse_seed_input("18446744073709551616"), RefEditSeedInput::Invalid);
        assert_eq!(parse_seed_input("-1"), RefEditSeedInput::Invalid);
        assert_eq!(parse_seed_input("abc"), RefEditSeedInput::Invalid);
        assert_eq!(RefEditSeedInput::Random.seed(), Some(None));
        assert_eq!(RefEditSeedInput::Pinned(7).seed(), Some(Some(7)));
        assert_eq!(RefEditSeedInput::Invalid.seed(), None);
    }

    /// The gate: no folder and missing parts block with their own sentence, `Unknown` never
    /// blocks, an empty prompt and an invalid seed do.
    #[test]
    fn the_run_gate_blocks_only_on_what_the_user_can_fix() {
        let _locale = english();
        let settings = RefEditSettings::default();
        assert!(ref_edit_run_block_reason(&FLUX3, &settings, &RefEditModelReadiness::Unknown, RefEditSeedInput::Random).is_none());
        assert!(ref_edit_run_block_reason(&FLUX3, &settings, &RefEditModelReadiness::Ready, RefEditSeedInput::Pinned(1)).is_none());
        assert!(ref_edit_run_block_reason(&FLUX3, &settings, &RefEditModelReadiness::NoRoot, RefEditSeedInput::Random).is_some());
        assert!(ref_edit_run_block_reason(&FLUX3, &settings, &RefEditModelReadiness::RootNotAbsolute, RefEditSeedInput::Random).is_some());
        let missing = RefEditModelReadiness::Missing(RefEditMissingParts(vec![RefEditPart::Autoencoder]));
        let download = ref_edit_run_block_reason(&FLUX3, &settings, &missing, RefEditSeedInput::Random).expect("missing blocks");
        let manual = RefEditSettings { source_mode: "manual".to_string(), model_root: "/m".to_string(), ..RefEditSettings::default() };
        let manual_reason = ref_edit_run_block_reason(&FLUX3, &manual, &missing, RefEditSeedInput::Random).expect("missing blocks");
        assert_ne!(download, manual_reason, "the fix differs by mode, so does the sentence");
        let blank = RefEditSettings { prompt: " ".to_string(), ..RefEditSettings::default() };
        assert!(ref_edit_run_block_reason(&FLUX3, &blank, &RefEditModelReadiness::Ready, RefEditSeedInput::Random).is_some());
        assert!(ref_edit_run_block_reason(&FLUX3, &settings, &RefEditModelReadiness::Ready, RefEditSeedInput::Invalid).is_some());
    }

    /// The readiness line: only the missing / no-folder lines offer «Установить», a forecast that
    /// does not fit turns the ready line amber.
    #[test]
    fn the_readiness_line_follows_the_verdict() {
        let summary = |fits| RefEditMemorySummary { line: "≈ 8 GiB".to_string(), fits };
        assert_eq!(ref_edit_readiness_line(&FLUX3, &RefEditModelReadiness::Ready, false, Some(summary(false))).tone(), RefEditLineTone::Warn);
        assert_eq!(ref_edit_readiness_line(&FLUX3, &RefEditModelReadiness::Ready, false, Some(summary(true))).tone(), RefEditLineTone::Ok);
        assert!(!ref_edit_readiness_line(&FLUX3, &RefEditModelReadiness::Ready, false, None).offers_install());
        assert!(ref_edit_readiness_line(&FLUX3, &RefEditModelReadiness::NoRoot, false, None).offers_install());
        let relative = ref_edit_readiness_line(&FLUX3, &RefEditModelReadiness::RootNotAbsolute, false, None);
        assert!(relative.offers_install());
        assert_eq!(relative.tone(), RefEditLineTone::Warn);
        let missing = RefEditModelReadiness::Missing(RefEditMissingParts(vec![RefEditPart::TextEncoder(flux3_encoder(Flux3EncoderFormat::Bf16))]));
        assert!(ref_edit_readiness_line(&FLUX3, &missing, true, Some(summary(true))).offers_install());
        assert_eq!(ref_edit_readiness_line(&FLUX3, &RefEditModelReadiness::Unknown, false, None).tone(), RefEditLineTone::Neutral);
        // An incomplete catalog bundle takes a ready or unanswered line (and offers the block),
        // but a `Missing` verdict keeps naming its parts.
        for readiness in [RefEditModelReadiness::Ready, RefEditModelReadiness::Unknown] {
            let line = ref_edit_readiness_line(&FLUX3, &readiness, true, Some(summary(true)));
            assert_eq!(line, RefEditReadinessLine::BundleMissing);
            assert!(line.offers_install());
            assert_eq!(line.tone(), RefEditLineTone::Warn);
        }
        assert!(matches!(ref_edit_readiness_line(&FLUX3, &missing, true, None), RefEditReadinessLine::Missing { .. }));
    }

    /// The bundle is the catalog's bundle of the selected DiT + encoder (base, root DiT config
    /// when the DiT reads it, DiT, encoder) in download mode, nothing in manual mode, for every
    /// pair of formats.
    #[test]
    fn the_catalog_bundle_follows_the_selection_and_only_in_download_mode() {
        for &dit in Flux3DitFormat::all() {
            for &encoder in Flux3EncoderFormat::all() {
                let settings = RefEditSettings { format: dit.wire().to_string(), text_encoder_format: encoder.wire().to_string(), ..RefEditSettings::default() };
                let ids: Vec<&str> = ref_edit_catalog_bundle(&FLUX3, &settings).iter().map(|spec| spec.id).collect();
                let mut expected = vec!["flux3_klein_base"];
                if dit == Flux3DitFormat::Bf16 || dit.is_gguf() {
                    expected.push("flux3_klein_dit_config");
                }
                expected.extend([flux3_klein_dit_spec(dit).id, flux3_klein_encoder_spec(encoder).id]);
                assert_eq!(ids, expected, "{dit:?} {encoder:?}");
                // sd.cpp: no DiT config, and the DiT it runs (fp8r / nvfp4 fall back).
                let sdcpp = RefEditSettings { runtime: "sdcpp".to_string(), ..settings.clone() };
                let ids: Vec<&str> = ref_edit_catalog_bundle(&FLUX3, &sdcpp).iter().map(|spec| spec.id).collect();
                let run = Flux3DitFormat::from_wire(ref_edit_closest_offered(&FLUX3, flux3_dit(dit), ImageEditRuntime::SdCpp).wire).expect("a FLUX.3 format");
                assert_eq!(ids, vec!["flux3_klein_base", flux3_klein_dit_spec(run).id, flux3_klein_encoder_spec(encoder).id], "sd.cpp {dit:?} {encoder:?}");
                let manual = RefEditSettings { source_mode: "manual".to_string(), model_root: "/m".to_string(), ..settings };
                assert!(ref_edit_catalog_bundle(&FLUX3, &manual).is_empty(), "manual mode has no catalog block");
            }
        }
    }

    /// The token row is drawn for the gated BFL repository while a spec from it is not seen
    /// installed: any bundle needs the base (gated), a GGUF DiT also the root DiT config
    /// (gated); the open GGUF repositories never ask.
    #[test]
    fn the_token_row_follows_the_gated_specs_not_installed() {
        let gguf = RefEditSettings { format: "q8_0".to_string(), text_encoder_format: "q4_k_m".to_string(), ..RefEditSettings::default() };
        let bundle = ref_edit_catalog_bundle(&FLUX3, &gguf);
        assert_eq!(catalog_gated_repos_missing(&bundle, |_| false), [FLUX3.repo]);
        let base_installed = |spec: &ExternalModelSpec| spec.id == "flux3_klein_base";
        assert_eq!(catalog_gated_repos_missing(&bundle, base_installed), [FLUX3.repo], "the root DiT config is gated");
        let bfl_installed = |spec: &ExternalModelSpec| spec.id == "flux3_klein_base" || spec.id == "flux3_klein_dit_config";
        assert!(catalog_gated_repos_missing(&bundle, bfl_installed).is_empty(), "the GGUF repositories are open");
        let native = ref_edit_catalog_bundle(&FLUX3, &RefEditSettings::default());
        assert_eq!(catalog_gated_repos_missing(&native, base_installed), [FLUX3.repo], "the fp8r DiT and the bf16 encoder are gated");
        assert!(catalog_gated_repos_missing(&native, |_| true).is_empty());
    }

    /// A format row names the format and its catalog size, and carries ✓ exactly when the
    /// guarded answer says its file is there.
    #[test]
    fn a_format_row_names_the_size_and_the_installed_mark() {
        let _locale = english();
        let status = status_with(&[Flux3DitFormat::Q80], true, true);
        for &format in Flux3DitFormat::all() {
            let row = ref_edit_dit_format_row(&FLUX3, flux3_dit(format), Some(&status));
            assert!(row.contains(&format_gib(flux3_klein_dit_spec(format).total_bytes())), "{row}");
            assert_eq!(row.ends_with('✓'), format == Flux3DitFormat::Q80, "{row}");
            assert!(!ref_edit_dit_format_row(&FLUX3, flux3_dit(format), None).ends_with('✓'), "no answer claims nothing");
            if let Some(quant) = format.quant_token() {
                assert!(row.contains(quant), "{row}");
            }
        }
        for &format in Flux3EncoderFormat::all() {
            let row = ref_edit_encoder_format_row(&FLUX3, flux3_encoder(format), Some(&status));
            assert!(row.contains(&format_gib(flux3_klein_encoder_spec(format).total_bytes())), "{row}");
            // `status_with` reports only the aggregate flag, which covers the selection.
            assert!(row.ends_with('✓'), "{row}");
        }
    }

    /// The PyTorch requirement: only PyTorch without Torch on an sd.cpp platform names the way
    /// out; elsewhere the engine says nothing (the host's own refusal applies).
    #[test]
    fn the_torch_gate_table() {
        let _locale = english();
        for runtime in ImageEditRuntime::ALL {
            for torch in [false, true] {
                for platform in [false, true] {
                    let reason = ref_edit_torch_block_reason(runtime, torch, platform);
                    let expected = runtime == ImageEditRuntime::PyTorch && !torch && platform;
                    assert_eq!(reason.is_some(), expected, "{runtime:?} torch {torch} platform {platform}");
                    if expected {
                        assert_eq!(reason.as_deref(), Some(t!("cleaning.tools.sdcpp.torch_missing_hint")));
                    }
                }
            }
        }
    }

    /// The sd.cpp gate, in order: the runtime's own block, the files (checking or refused), the
    /// prompt, the seed field and the seed range.
    #[test]
    fn the_sdcpp_run_gate_table() {
        let _locale = english();
        let settings = RefEditSettings { runtime: "sdcpp".to_string(), ..RefEditSettings::default() };
        let ready = RefEditSdcppFilesState::Ready;
        assert_eq!(ref_edit_sdcpp_run_block_reason(&settings, None, &ready, RefEditSeedInput::Random), None);
        assert_eq!(ref_edit_sdcpp_run_block_reason(&settings, Some("runtime".to_string()), &ready, RefEditSeedInput::Random).as_deref(), Some("runtime"), "the runtime first");
        assert_eq!(ref_edit_sdcpp_run_block_reason(&settings, None, &RefEditSdcppFilesState::Checking, RefEditSeedInput::Random).as_deref(), Some(t!("cleaning.tools.reference_edit.sdcpp_files_checking_status")));
        let refused = RefEditSdcppFilesState::Refused(RefEditSdcppFilesError::NoRoot);
        assert_eq!(ref_edit_sdcpp_run_block_reason(&settings, None, &refused, RefEditSeedInput::Random).as_deref(), Some(t!("cleaning.tools.reference_edit.model_root_required_error")));
        let blank = RefEditSettings { prompt: " ".to_string(), ..settings.clone() };
        assert!(ref_edit_sdcpp_run_block_reason(&blank, None, &ready, RefEditSeedInput::Random).is_some());
        assert!(ref_edit_sdcpp_run_block_reason(&settings, None, &ready, RefEditSeedInput::Invalid).is_some());
        assert_eq!(ref_edit_sdcpp_run_block_reason(&settings, None, &ready, RefEditSeedInput::Pinned(REF_EDIT_SDCPP_SEED_MAX)), None, "the largest int64 seed runs");
        assert!(ref_edit_sdcpp_run_block_reason(&settings, None, &ready, RefEditSeedInput::Pinned(REF_EDIT_SDCPP_SEED_MAX + 1)).is_some(), "above int64 is refused");
    }

    /// The sd.cpp files line: root problems keep their lines, an incomplete bundle offers the
    /// download, refused files name the reason and offer «Установить».
    #[test]
    fn the_sdcpp_files_line_follows_the_state() {
        let _locale = english();
        assert_eq!(ref_edit_sdcpp_readiness_line(&RefEditSdcppFilesState::Checking, false), RefEditReadinessLine::SdcppFilesChecking);
        assert_eq!(ref_edit_sdcpp_readiness_line(&RefEditSdcppFilesState::Ready, false).tone(), RefEditLineTone::Ok);
        assert_eq!(ref_edit_sdcpp_readiness_line(&RefEditSdcppFilesState::Ready, true), RefEditReadinessLine::BundleMissing);
        let root = RefEditSdcppFilesState::Refused(RefEditSdcppFilesError::RootNotAbsolute);
        assert_eq!(ref_edit_sdcpp_readiness_line(&root, true), RefEditReadinessLine::RootNotAbsolute);
        let missing = RefEditSdcppFilesState::Refused(RefEditSdcppFilesError::Files(ms_sdcpp::ModelFilesError::Missing { role: ms_sdcpp::ComponentRole::Vae, path: PathBuf::from("/m/ae.safetensors") }));
        let line = ref_edit_sdcpp_readiness_line(&missing, false);
        assert!(matches!(line, RefEditReadinessLine::SdcppFilesRefused(_)));
        assert!(line.offers_install() && line.tone() == RefEditLineTone::Warn);
        assert_eq!(ref_edit_sdcpp_readiness_line(&missing, true), RefEditReadinessLine::BundleMissing);
    }

    /// The fallback line appears only on sd.cpp with a stored format it cannot run.
    #[test]
    fn the_format_fallback_line_names_both_formats() {
        let _locale = english();
        assert!(ref_edit_sdcpp_format_fallback_line(&FLUX3, &RefEditSettings::default()).is_none(), "PyTorch runs fp8r");
        let sdcpp = RefEditSettings { runtime: "sdcpp".to_string(), ..RefEditSettings::default() };
        let line = ref_edit_sdcpp_format_fallback_line(&FLUX3, &sdcpp).expect("fp8r falls back");
        assert!(line.contains(&(FLUX3.dit_label)(flux3_dit(Flux3DitFormat::Fp8r))) && line.contains("Q8_0"), "{line}");
        let offered = RefEditSettings { format: "q4_k_m".to_string(), ..sdcpp };
        assert!(ref_edit_sdcpp_format_fallback_line(&FLUX3, &offered).is_none());
    }

    /// Every stage the backend sends has a name; an unknown one falls back to the label.
    #[test]
    fn every_backend_stage_has_a_name() {
        for stage in REF_EDIT_STAGES {
            assert!(ref_edit_stage_label(stage).is_some(), "{stage}");
        }
        assert!(ref_edit_stage_label("some_future_stage").is_none());
    }

    /// The finished line names the seed; a degraded run also names the steps it ran as.
    #[test]
    fn the_done_line_names_the_seed() {
        let _locale = english();
        assert!(ref_edit_run_done_status(1234, None).contains("1234"));
        let degraded = RunDegraded { vram: Some(VramStep::Half), ram: None, reason: None };
        let line = ref_edit_run_done_status(99, Some(&degraded));
        assert!(line.contains("99") && line.contains(VramStep::Half.label()), "{line}");
    }

    /// Every stage id in the backend's order with its English caption: a backend stage the
    /// engine stops naming would fall back to the backend's own label without a failure.
    #[test]
    fn the_stage_label_table_is_pinned() {
        let _locale = english();
        let table: [(&str, &str); 12] = [
            ("prepare", "Preparing"),
            ("dit_load", "Loading the main model"),
            ("ae_load", "Loading the autoencoder"),
            ("dit_offload", "Freeing video memory for the encoder"),
            ("encoder_load", "Loading the text encoder"),
            ("encode", "Reading the prompt"),
            ("encoder_release", "Releasing the text encoder"),
            ("ref_encode", "Encoding the reference images"),
            ("dit_restore", "Returning the main model to the card"),
            ("denoise", "Generating the image"),
            ("dit_offload_decode", "Freeing video memory for the decoding"),
            ("decode", "Turning the result into pixels"),
        ];
        assert_eq!(table.map(|(stage, _)| stage), REF_EDIT_STAGES);
        for (stage, label) in table {
            assert_eq!(ref_edit_stage_label(stage), Some(label), "{stage}");
        }
    }

    /// The spec ids of every format pair on both runtimes, as literals: `(DiT, encoder, PyTorch
    /// ids, sd.cpp ids)`, space-joined in download order. On sd.cpp fp8r and nvfp4 fetch the GGUF
    /// they fall back to and no root DiT config. Manual mode fetches nothing on either runtime.
    #[test]
    fn the_bundle_ids_are_pinned_for_every_format_pair_on_both_runtimes() {
        let table: [(&str, &str, &str, &str); 21] = [
            ("bf16", "bf16", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_bf16 flux3_klein_text_encoder_bf16", "flux3_klein_base flux3_klein_dit_bf16 flux3_klein_text_encoder_bf16"),
            ("bf16", "q8_0", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_bf16 flux3_klein_text_encoder_gguf_q8_0", "flux3_klein_base flux3_klein_dit_bf16 flux3_klein_text_encoder_gguf_q8_0"),
            ("bf16", "q4_k_m", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_bf16 flux3_klein_text_encoder_gguf_q4_k_m", "flux3_klein_base flux3_klein_dit_bf16 flux3_klein_text_encoder_gguf_q4_k_m"),
            ("fp8r", "bf16", "flux3_klein_base flux3_klein_dit_fp8r flux3_klein_text_encoder_bf16", "flux3_klein_base flux3_klein_dit_gguf_q8_0 flux3_klein_text_encoder_bf16"),
            ("fp8r", "q8_0", "flux3_klein_base flux3_klein_dit_fp8r flux3_klein_text_encoder_gguf_q8_0", "flux3_klein_base flux3_klein_dit_gguf_q8_0 flux3_klein_text_encoder_gguf_q8_0"),
            ("fp8r", "q4_k_m", "flux3_klein_base flux3_klein_dit_fp8r flux3_klein_text_encoder_gguf_q4_k_m", "flux3_klein_base flux3_klein_dit_gguf_q8_0 flux3_klein_text_encoder_gguf_q4_k_m"),
            ("nvfp4", "bf16", "flux3_klein_base flux3_klein_dit_nvfp4 flux3_klein_text_encoder_bf16", "flux3_klein_base flux3_klein_dit_gguf_q4_k_m flux3_klein_text_encoder_bf16"),
            ("nvfp4", "q8_0", "flux3_klein_base flux3_klein_dit_nvfp4 flux3_klein_text_encoder_gguf_q8_0", "flux3_klein_base flux3_klein_dit_gguf_q4_k_m flux3_klein_text_encoder_gguf_q8_0"),
            ("nvfp4", "q4_k_m", "flux3_klein_base flux3_klein_dit_nvfp4 flux3_klein_text_encoder_gguf_q4_k_m", "flux3_klein_base flux3_klein_dit_gguf_q4_k_m flux3_klein_text_encoder_gguf_q4_k_m"),
            ("q8_0", "bf16", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q8_0 flux3_klein_text_encoder_bf16", "flux3_klein_base flux3_klein_dit_gguf_q8_0 flux3_klein_text_encoder_bf16"),
            ("q8_0", "q8_0", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q8_0 flux3_klein_text_encoder_gguf_q8_0", "flux3_klein_base flux3_klein_dit_gguf_q8_0 flux3_klein_text_encoder_gguf_q8_0"),
            ("q8_0", "q4_k_m", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q8_0 flux3_klein_text_encoder_gguf_q4_k_m", "flux3_klein_base flux3_klein_dit_gguf_q8_0 flux3_klein_text_encoder_gguf_q4_k_m"),
            ("q6_k", "bf16", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q6_k flux3_klein_text_encoder_bf16", "flux3_klein_base flux3_klein_dit_gguf_q6_k flux3_klein_text_encoder_bf16"),
            ("q6_k", "q8_0", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q6_k flux3_klein_text_encoder_gguf_q8_0", "flux3_klein_base flux3_klein_dit_gguf_q6_k flux3_klein_text_encoder_gguf_q8_0"),
            ("q6_k", "q4_k_m", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q6_k flux3_klein_text_encoder_gguf_q4_k_m", "flux3_klein_base flux3_klein_dit_gguf_q6_k flux3_klein_text_encoder_gguf_q4_k_m"),
            ("q5_k_m", "bf16", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q5_k_m flux3_klein_text_encoder_bf16", "flux3_klein_base flux3_klein_dit_gguf_q5_k_m flux3_klein_text_encoder_bf16"),
            ("q5_k_m", "q8_0", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q5_k_m flux3_klein_text_encoder_gguf_q8_0", "flux3_klein_base flux3_klein_dit_gguf_q5_k_m flux3_klein_text_encoder_gguf_q8_0"),
            ("q5_k_m", "q4_k_m", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q5_k_m flux3_klein_text_encoder_gguf_q4_k_m", "flux3_klein_base flux3_klein_dit_gguf_q5_k_m flux3_klein_text_encoder_gguf_q4_k_m"),
            ("q4_k_m", "bf16", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q4_k_m flux3_klein_text_encoder_bf16", "flux3_klein_base flux3_klein_dit_gguf_q4_k_m flux3_klein_text_encoder_bf16"),
            ("q4_k_m", "q8_0", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q4_k_m flux3_klein_text_encoder_gguf_q8_0", "flux3_klein_base flux3_klein_dit_gguf_q4_k_m flux3_klein_text_encoder_gguf_q8_0"),
            ("q4_k_m", "q4_k_m", "flux3_klein_base flux3_klein_dit_config flux3_klein_dit_gguf_q4_k_m flux3_klein_text_encoder_gguf_q4_k_m", "flux3_klein_base flux3_klein_dit_gguf_q4_k_m flux3_klein_text_encoder_gguf_q4_k_m"),
        ];
        assert_eq!(table.len(), Flux3DitFormat::all().len() * Flux3EncoderFormat::all().len(), "every pair is listed");
        for (dit, encoder, pytorch, sdcpp) in table {
            for (runtime, expected) in [("pytorch", pytorch), ("sdcpp", sdcpp)] {
                let settings = RefEditSettings { format: dit.to_string(), text_encoder_format: encoder.to_string(), runtime: runtime.to_string(), ..RefEditSettings::default() };
                let ids: Vec<&str> = ref_edit_catalog_bundle(&FLUX3, &settings).iter().map(|spec| spec.id).collect();
                assert_eq!(ids.join(" "), expected, "{dit} {encoder} {runtime}");
                let manual = RefEditSettings { source_mode: "manual".to_string(), ..settings };
                assert!(ref_edit_catalog_bundle(&FLUX3, &manual).is_empty(), "{dit} {encoder} {runtime}");
            }
        }
    }
}
