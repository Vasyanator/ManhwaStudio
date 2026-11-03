/*
File: crates/ms-tab-cleaning/src/lib.rs

Purpose:
Crate root of the «Клининг» (cleaning) tab. Re-exported by the binary from
`src/tabs/mod.rs` as `crate::tabs::cleaning`, so every existing
`crate::tabs::cleaning::…` call site keeps its path.

Layer:
The TOP of the library stack — above the canvas, the models, the tooling primitives, the
widgets, `ms-local-ai` (AI backend health) and `ms-tab-translation` (it drives the text
detector and the MT service through that crate), and below only `studio.rs`, which calls
`CleaningTabState::draw`. It must never name `studio` or `launcher`.
It does NOT depend on `ms-tab-typing` and must not start to. Atomic file writes (the
watermark library, the engines' settings files) go through the level-0 owner `ms-atomic-file`.

Modules:
- `tab`: tab state, `CanvasHooks` implementation and the dock arrangement.
- `tools`: the whole cleaning tool set (mask brush, patch, region edit v2, the AI editor
  engines (AOT among them), watermark removal, Flux-Fill inpainting, mask generation).
- `autoclean`: the batch "clean the whole chapter" driver.
- `clean_status`: the «Клин» tab's clean-folder status area (worker scan + dismissible warnings).
- `watermark_chapter`: the GUI-free chapter-level watermark decomposition engine.
- `studio_tab`: `impl ms_studio_tab::StudioTab` (input declarations and contexts, dock builder,
  GPU eviction, source-page window, committed-tree rescan, the teardown flush of the tools'
  settings writers) — the studio root's order-free per-tab hooks.
- `text_mask_storage`: reads a page's stored text-detector mask with the sizes the store
  recorded (the display-cache load and the quick text clean's disk fallback).
- `input`: the tab's `ms-input` declarations, contexts, gesture targets and hint labels.
- `canvas_input`: the stroke driver — the canvas-wide claim (mouse drag or finger long-press
  drag) -> the active tool's stroke calls.
*/

#![warn(clippy::all)]

// The `ms-i18n` UI-string macros (`t!` / `tf!` / `tp!`), mounted crate-wide exactly as
// `src/lib.rs` mounts them for the binary: this tab's localized labels use the bare
// macro names the extraction tool emits and the key-validation test scans for.
#[macro_use]
extern crate ms_i18n;

mod autoclean;
mod canvas_input;
mod clean_status;
mod input;
mod studio_tab;
mod tab;
mod text_mask_storage;
mod tools;
// GUI-free chapter-level watermark decomposition engine (`I = c + s*B`, solved from several
// occurrences), consumed by the «По главе (точное вычитание)» mode of
// `tools/watermark_removal/`. Split into stage files under `watermark_chapter/`.
//
// `allow(dead_code)`: the tool uses the flat-sample path, so the engine's estimated-background
// REFINEMENT surface (`refit_with_refined_backgrounds`, `provisional_background`,
// `SampleBackground::Estimated` and the constants and error variants that belong to it) plus a
// handful of accessors currently have no product caller. They are a finished, deliberately kept
// capability — a chapter with no flat-ring occurrence at all needs them — and every one of them is
// exercised by this module's own tests, which `dead_code` does not count. Removing them would be
// removing measured functionality, not dead weight.
#[allow(dead_code)]
mod watermark_chapter;

pub use tab::{CleaningDrawParams, CleaningTabState};
/// The «Клининг» dock arrangement builder, handed to the app-owned dock state by
/// `studio.rs::restore_panel_dock` before the first frame. `pub`, not crate-private: the
/// caller lives in the binary.
pub use tab::cleaning_default_dock_layout;
/// Test-only door: marks the process as a test process so the cloud-edit tool never writes the
/// user's `ai_api_edit_settings` file. A dependent crate's test that builds `CleaningTabState`
/// calls it first (with this crate's `test-support` feature enabled from `[dev-dependencies]`).
#[cfg(any(test, feature = "test-support"))]
pub use tools::suppress_ai_api_editor_settings_persistence_for_tests;
/// Test-only door: marks the process as a test process so neither hosted region-edit tool writes
/// its «Постобработка» file (`ai_editor_postprocess_settings`, `ai_api_edit_postprocess_settings`).
/// Same use as the door above.
#[cfg(any(test, feature = "test-support"))]
pub use tools::suppress_region_edit_postprocess_persistence_for_tests;
