/*
File: ai_editor/mod.rs

Purpose:
The «ИИ-редактор области» cleaning tool: a `HostSpec` for the generic region-editing host
(`../region_edit_v2/host.rs`) plus the catalog of local AI engines it offers (`engines/`). The
host owns the frame, the run and mask-generation pipelines, the apply path and both panel
bodies; this module only says which tool it is and which engines it hosts.

Key structures:
- `AI_EDITOR_SPEC`: the tool's id, title, egui id salts, log tag, catalog and «Постобработка»
  settings file (with the legacy engine files it adopts once, `ai_editor_postprocess_legacy_paths`)

Key functions:
- `tool()`: builds the tool, as the cleaning tab registers it

Submodules:
- `engines`: the engine catalog, one module per engine
- `large_model_resources`: the two-axis memory widget the large-model engines draw

Notes:
The spec values are frozen: the id salts key egui's stored widget state (the folded
mask-generation section and its source popup, the folded «Постобработка» section), so changing
one silently resets that state for every user, and the post-process path is the user's file.
Design: `dev-docs/region_edit_v2_plan.md` (§13).
*/

mod engines;
// The «Видеопамять» × «Оперативная память» widget of the large-model engines (FLUX.2, FLUX.3).
mod large_model_resources;

use super::region_edit_v2::host::{HostSpec, RegionEditHost};
use super::region_edit_v2::postprocess_store::PostprocessStoreSpec;
use ms_config::Flux2Variant;
use std::path::PathBuf;

/// The «ИИ-редактор области» tool as the generic host sees it.
static AI_EDITOR_SPEC: HostSpec = HostSpec {
    tool_id: "ai_editor",
    title: ai_editor_title,
    log_tag: "[cleaning/ai_editor]",
    mask_generation_section_salt: "cleaning_ai_editor_mask_generation_section",
    mask_source_picker_salt: "cleaning_ai_editor_mask_source_picker",
    catalog: engines::all_engines,
    postprocess: PostprocessStoreSpec {
        path: ms_config::ai_editor_postprocess_settings_path,
        legacy_paths: ai_editor_postprocess_legacy_paths,
        section_salt: "cleaning_ai_editor_postprocess",
        log_label: "AI region editor",
    },
};

/// The engine files that held the «Постобработка» values before the host owned them, in the
/// CATALOG order (`engines::all_engines`): the first one the user tuned is adopted once.
fn ai_editor_postprocess_legacy_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Flux2Variant::all().into_iter().map(ms_config::flux2_klein_settings_path).collect();
    paths.extend([ms_config::flux3_klein_settings_path(), ms_config::fibo2_edit_settings_path(), ms_config::qwen_image21_settings_path()]);
    paths
}

/// The tool's localized name; a function because `t!` takes only a literal key.
fn ai_editor_title() -> &'static str {
    t!("cleaning.tools.area_editor.title")
}

/// Builds the «ИИ-редактор области» tool: a region-editing host over the local engine catalog.
#[must_use]
pub fn tool() -> RegionEditHost {
    RegionEditHost::new(&AI_EDITOR_SPEC)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The catalog must not be empty, every engine must name itself uniquely, and every mask
    /// layer it declares must have a name the catalog can resolve — the picker and the frame's
    /// layer chips both show those strings.
    #[test]
    fn every_hosted_engine_is_usable_by_the_picker() {
        // The assertion below reads a UI string, and `t!` / `tf!` / `ms_i18n::lookup`
        // answer against the PROCESS-GLOBAL active catalog: with none installed they
        // degrade to the bare key. Install the reference catalog under the shared lock
        // (the catalog slot is one `ArcSwap`, so tests must serialize on it).
        let _locale_guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK.lock().expect("locale lock");
        let en = ms_i18n::LocaleTag::parse("en").expect("en tag is valid");
        ms_i18n::set_locale(&en).expect("en catalog installs");
        // The spec's own catalog, which is exactly what the host builds its engines from.
        let engines = (AI_EDITOR_SPEC.catalog)();
        assert!(!engines.is_empty(), "the picker would have nothing to offer");
        let mut ids: Vec<&str> = engines.iter().map(|engine| engine.id()).collect();
        ids.sort_unstable();
        let unique = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), unique, "engine ids are used as widget id stems and must be unique");
        for engine in &engines {
            assert!(!engine.title().is_empty(), "engine {} has no picker caption", engine.id());
            let layers = engine.mask_layers();
            assert!(!layers.is_empty(), "engine {} declares no mask layer", engine.id());
            for layer in &layers {
                assert!(
                    ms_i18n::lookup(layer.label_key).is_some(),
                    "engine {} names a mask layer with an unknown key {}",
                    engine.id(),
                    layer.label_key
                );
            }
        }
    }

    /// The migration adopts the FIRST tuned legacy file, so its order is the picker's: every
    /// raw-answer engine of the catalog, in catalog order, one file each.
    #[test]
    fn the_legacy_post_files_follow_the_catalog() {
        let legacy = ai_editor_postprocess_legacy_paths();
        assert_eq!(legacy.len(), 5);
        assert_eq!(legacy[0], ms_config::flux2_klein_settings_path(Flux2Variant::Klein9B));
        assert_eq!(legacy[1], ms_config::flux2_klein_settings_path(Flux2Variant::Klein4B));
        assert_eq!(legacy[2..], [ms_config::flux3_klein_settings_path(), ms_config::fibo2_edit_settings_path(), ms_config::qwen_image21_settings_path()]);
        let raw_engines = (AI_EDITOR_SPEC.catalog)().iter().filter(|engine| engine.answers_raw()).count();
        assert_eq!(raw_engines, legacy.len(), "every raw-answer engine had its own post-process values");
    }

    /// The host's switch rule keeps the painted mask, the marks and their undo across a switch
    /// exactly when both engines declare the same number of mask layers. Every engine of this
    /// catalog declares one today, so every switch it offers keeps that work; an engine with
    /// another count would make some switches refuse on a frame that holds work, which this test
    /// makes a deliberate decision.
    #[test]
    fn every_catalog_engine_declares_one_mask_layer() {
        for engine in &(AI_EDITOR_SPEC.catalog)() {
            assert_eq!(engine.mask_layers().len(), 1, "engine {} declares another layer count", engine.id());
        }
    }

    /// The default trait body is `None`: an engine that owns no such work must not have to
    /// implement the hook, and every real engine in the catalog is switchable at rest.
    #[test]
    fn a_resting_catalog_never_blocks_the_picker() {
        for engine in &(AI_EDITOR_SPEC.catalog)() {
            assert!(
                engine.switch_block_reason().is_none(),
                "engine {} refuses a switch while it is doing nothing",
                engine.id()
            );
        }
    }
}
