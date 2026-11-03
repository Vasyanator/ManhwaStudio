/*
File: cleaning/tools/ai_editor/engines/reference_edit/test_support.rs

Purpose:
`cfg(test)` only: the fixtures the `mod tests` of this directory share — the English catalog
under the crate's locale lock, a `.status` answer with dictated presence, a reference with a
recognisable byte, and the lists of every `cleaning.tools.reference_edit.*` and
`cleaning.tools.flux3_klein.*` key the code spells plus the shared «Постобработка» keys the panel
draws.

Key items:
- `english()`, `status_with()`, `test_reference()`
- `REF_EDIT_PLAIN_KEYS`, `REF_EDIT_PLACEHOLDER_KEYS` (the stage keys come from `REF_EDIT_STAGES`),
  `FLUX3_PLAIN_KEYS`, `FLUX3_PLACEHOLDER_KEYS`, `POSTPROCESS_KEYS` (the shared section's full keys), `REF_EDIT_RETIRED_KEYS` (keys of the
  retired backend download, absent from every catalog)

Notes:
Not a test module itself; it declares no `#[test]`.
*/

use super::*;

/// Installs the English reference catalog under the crate's shared locale lock (`t!` reads the
/// PROCESS-GLOBAL catalog, so tests that read a text must serialize on it).
pub(super) fn english() -> std::sync::MutexGuard<'static, ()> {
    let guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let en = ms_i18n::LocaleTag::parse("en").expect("en tag is valid");
    ms_i18n::set_locale(&en).expect("en catalog installs");
    guard
}

/// The FLUX.3 table row of a config format (the rows are proven equal to the vocabulary in
/// `models/flux3.rs`).
pub(super) fn flux3_dit(format: Flux3DitFormat) -> FormatChoice {
    FormatChoice { wire: format.wire(), quant: format.quant_token() }
}

/// The FLUX.3 table row of a config encoder format.
pub(super) fn flux3_encoder(format: Flux3EncoderFormat) -> FormatChoice {
    FormatChoice { wire: format.wire(), quant: format.quant_token() }
}

/// FLUX.3's prompt library.
pub(super) fn flux3_library() -> &'static PromptLibraryCaps {
    FLUX3.prompt_library.expect("FLUX.3 has a prompt library")
}

/// FLUX.3's `.prompt_cache.*` method family.
pub(super) fn flux3_prompt_methods() -> PromptCacheMethods {
    flux3_library().methods
}

/// A `.status` answer whose present DiT formats and shared parts are dictated (a row for every
/// DiT id, no encoder rows: `text_encoder_present` covers the selection).
pub(super) fn status_with(formats: &[Flux3DitFormat], ae_present: bool, text_encoder_present: bool) -> RefEditStatus {
    let mut entries = serde_json::Map::new();
    for format in Flux3DitFormat::all() {
        entries.insert(format.wire().to_string(), json!({ "available": formats.contains(format), "reason": null, "dit_bytes": 1 }));
    }
    parse_ref_edit_status(&json!({ "formats": entries, "ae_present": ae_present, "text_encoder_present": text_encoder_present }))
}

/// A 64x32 reference whose wire bytes are the single byte `marker` (tests read it back).
pub(super) fn test_reference(name: &str, marker: u8) -> RefEditReference {
    RefEditReference { name: name.to_string(), size: [64, 32], png: Arc::new(vec![marker]) }
}

/// Every `cleaning.tools.reference_edit.<key>` without placeholders (the catalog test walks it;
/// the stage keys come from `REF_EDIT_STAGES`). No text here may name a model.
pub(super) const REF_EDIT_PLAIN_KEYS: [&str; 72] = [
    "advanced_heading", "cancel_pending_error", "browse_folder_tooltip", "bundle_missing_status",
    "download_destination_label", "empty_mask_error", "format_gguf_hint", "dit_format_picker_hint",
    "format_label", "install_button", "install_heading", "install_hint", "licence_link",
    "mask_heading", "mask_hint", "memory_heading", "model_readiness_unknown_status",
    "model_ready_status", "model_root_label", "model_root_missing_status",
    "model_root_not_absolute_error", "model_root_not_absolute_status", "model_root_required_error",
    "part_text_encoder", "prompt_cache_busy_error", "prompt_hint", "prompt_label",
    "prompt_required_error", "references_add_button", "references_add_disabled_tooltip",
    "references_add_tooltip", "references_clear_button", "references_clear_tooltip",
    "references_dialog_title", "references_files_filter", "references_loading_error",
    "references_remove_tooltip", "references_tooltip", "refresh_state_button",
    "refresh_state_hint", "residency_none", "residency_unloaded_status", "reuse_seed_button",
    "reuse_seed_tooltip", "seed_hint", "seed_invalid_error", "seed_label", "seed_random_hint",
    "source_mode_download", "source_mode_download_hint", "source_mode_label", "source_mode_manual",
    "text_encoder_format_bf16_label", "text_encoder_format_hint", "text_encoder_format_label",
    "unload_button", "unload_disabled_tooltip", "unload_done_status", "unload_nothing_status",
    "unload_requested_status", "sdcpp_files_checking_status", "sdcpp_files_ready_status",
    "switch_busy_reason", "dit_format_bf16_label", "dit_format_bf16_hint", "licence_text_link",
    "region_to_encoder_label", "region_to_encoder_hint", "references_to_encoder_label",
    "references_to_encoder_hint", "prompt_cache_images_status", "prompt_cache_images_tooltip",
];

/// Every `cleaning.tools.flux3_klein.<key>` without placeholders: the texts that name FLUX.3 or
/// state a fact of its package, and the expert switches only it offers.
pub(super) const FLUX3_PLAIN_KEYS: [&str; 29] = [
    "ae_bf16_hint", "ae_bf16_label", "catalog_download_hint", "format_bf16_hint",
    "format_bf16_label", "format_fp8r_hint", "format_fp8r_label", "format_nvfp4_hint",
    "format_nvfp4_label", "fp8_compute_auto", "fp8_compute_dequant", "fp8_compute_hint",
    "fp8_compute_label", "fp8_compute_scaled_mm", "model_root_dialog_title", "package_folder_hint",
    "model_root_placeholder", "part_autoencoder", "prompt_tooltip", "reference_cap_hint", "reference_cap_label",
    "reference_cap_off", "source_mode_manual_hint", "steps_hint", "text_encoder_format_bf16_hint",
    "text_encoder_format_gguf_hint", "title", "unload_hint", "vl_refs_gguf_disabled_hint",
];

/// The FULL keys of the shared «Постобработка» section this panel draws (owned by
/// `ms_region_postprocess`, outside both namespaces above).
pub(super) const POSTPROCESS_KEYS: [&str; 10] = [
    "cleaning.region_postprocess.section_title", "cleaning.region_postprocess.feather_label",
    "cleaning.region_postprocess.feather_hint", "cleaning.region_postprocess.color_match_label",
    "cleaning.region_postprocess.color_match_hint", "cleaning.region_postprocess.color_match_local_label",
    "cleaning.region_postprocess.color_match_local_hint", "cleaning.region_postprocess.color_match_scale_label",
    "cleaning.region_postprocess.color_match_scale_hint", "cleaning.tab.pixels_suffix",
];

/// Every `cleaning.tools.reference_edit.<key>` with the placeholders the code fills.
pub(super) const REF_EDIT_PLACEHOLDER_KEYS: [(&str, &[&str]); 23] = [
    ("blob_length_error", &["{actual}", "{declared}"]),
    ("malformed_answer_error", &["{field}"]),
    ("download_repo_status", &["{repo}"]),
    ("format_gguf_label", &["{quant}"]),
    ("format_sized_label", &["{format}", "{size}"]),
    ("last_seed_status", &["{seed}"]),
    ("model_missing_status", &["{components}"]),
    ("model_not_downloaded_error", &["{components}"]),
    ("model_ready_memory_status", &["{memory}"]),
    ("part_dit", &["{format}"]),
    ("part_text_encoder_format", &["{format}"]),
    ("reference_unreadable_error", &["{err}", "{name}"]),
    ("references_full_error", &["{count}", "{max}"]),
    ("references_heading", &["{count}", "{max}"]),
    ("residency_status", &["{dit}", "{encoder}"]),
    ("run_degraded_status", &["{ram}", "{seed}", "{vram}"]),
    ("run_done_status", &["{seed}"]),
    ("status_error", &["{err}"]),
    ("too_many_references_error", &["{max}"]),
    ("sdcpp_format_fallback_status", &["{stored}", "{used}"]),
    ("sdcpp_files_error", &["{err}"]),
    ("sdcpp_seed_range_error", &["{max}"]),
    ("sdcpp_reference_error", &["{err}"]),
];

/// Every `cleaning.tools.flux3_klein.<key>` with the placeholders the code fills.
pub(super) const FLUX3_PLACEHOLDER_KEYS: [(&str, &[&str]); 7] = [
    ("model_components_missing_error", &["{components}"]),
    ("reference_cap_side", &["{side}"]),
    ("serialize_settings_error", &["{err}"]),
    ("settings_malformed_status", &["{path}"]),
    ("settings_save_blocked_error", &["{err}"]),
    ("settings_save_error", &["{err}"]),
    ("write_settings_error", &["{err}"]),
];

/// The retired `cleaning.tools.flux3_klein.<key>`s: the backend download's (its progress lines,
/// its engine-picker blocks — now the shared catalog block's — and the run-gate line a download
/// used to hold), the ids whose text was reworded under a new id, and the retired «Референсы и в
/// текстовый энкодер» switch: absent from every catalog.
pub(super) const REF_EDIT_RETIRED_KEYS: [&str; 15] = [
    "download_cancelled_status", "download_done_status", "download_error", "download_running_status", "download_tooltip",
    "pipeline_busy_error", "switch_blocked_check", "switch_blocked_download",
    // Reworded under a new id (an install's on-disk catalog never overwrites an existing key):
    // `catalog_download_hint`, `dit_format_picker_hint`, `package_folder_hint`.
    "download_hint", "format_hint", "model_root_hint",
    // The expert switch the two «через энкодер» switches replaced (protocol 28), and its cache
    // line, now neutral `reference_edit.prompt_cache_images_*`.
    "vl_refs_label", "vl_refs_hint", "prompt_cache_vl_refs_status", "prompt_cache_vl_refs_tooltip",
];
