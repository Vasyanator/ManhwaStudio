# Module: crates/ms-tab-typing/src/tab

## Purpose
The behaviour half of the «Текст» (typing) tab: every method group and free-function slab of
`TypingTabState` / `TypingTextOverlayLayer`. The data model, the public facade and the
`CanvasHooks` impl live in the module root `../tab.rs`; this directory holds what those types DO.
The tab's architecture, terminology and its cross-module contracts (deferred-save policy, whole-chapter
gating, font identity) are stated in the crate readme `../MODULE_README.md`; each file's own contracts
live in its header (the table below says where). This file is the map of the directory.

## Architecture
```text
tab.rs (structs/enums, TypingTabState facade, impl CanvasHooks, mod wiring)
  -> input.rs          declarations + per-frame dispatch (runs before canvas.draw)
  -> draw_page.rs      per-page draw + interaction  -> move_layer.rs / touch_layers.rs /
                       selection_rasters.rs / vector_transform.rs / layout_editor.rs
  -> doc_layers.rs + page_residency.rs   LayerDoc projection, band-Z, page loads
  -> render_jobs.rs -> render_store.rs (worker side)   create / edit / raster renders
  -> persist.rs        deferred text saves into LayerDoc / staging
  -> undo.rs           recording into the shared LayerDoc history, undo / redo, the gate
  -> transform_layer/  transformation layers: projection, edit mode, editor, dock tab, clip
  -> export.rs, flatten_to_file.rs      PNG / PSD / PDF export, image-set page flatten
  -> studio_tab.rs     ms_studio_tab::StudioTab answers
```
Every file is a DESCENDANT of module `tab`: it reads the model's private fields directly and
pulls the root's imports through `use super::*;`. Items are `pub(super)` (or `pub(crate)` when a
typing-level sibling such as `panel.rs` / `psd_export.rs` calls them).

## Files and submodules
- `input.rs`: the tab's `ms-input` declarations (ids are persistence keys), contexts, binding
  labels and THE dispatch of fired commands and axes.
- `studio_tab.rs`: `impl StudioTab for TypingTabState`, exit-only `user_config` keys, bottom hint.
- `draw_page.rs`: `draw_page_overlays` (one page's overlays and rasters), the pure
  `merged_fill_plan`, centering assist. Structural changes requested during the draw are applied
  as its last statement.
- `move_layer.rs`: THE layer-move session (pointer drag, arrow nudge, finger drag).
- `touch_layers.rs`: finger tap / drag on text layers, from typed canvas touch output only.
- `selection_rasters.rs`: selection switching, removal, duplication, wheel / key transforms,
  raster canvas interaction and its context menu.
- `vector_transform.rs`: vector deform mode of text overlays (baked into `raster_transform`).
- `layout_editor.rs`: vector-lines layout editor helpers and its stored-params codec.
- `panels.rs`: dock tab bodies (deformation, layers list, layout editor) and the editor lifecycle.
- `create_upload.rs`: create rectangle, on-canvas text editor, status toasts, texture uploads.
- `doc_layers.rs`: `LayerDoc` sync, band-Z, composite items shared by canvas and export, the
  whole-chapter page preloader, the raster layers' draw (GPU tiles: `crate::gpu_tiles`).
- `page_residency.rs`: one page's layer load, split into a disk half and a GUI-thread apply half.
- `render_jobs.rs`: GUI-side job bookkeeping (create / edit / raster effects / shape variants,
  loader and migration workers); `render_store.rs`: their worker-side render bodies.
- `persist.rs`: deferred text placement saves, staging flushes, `flush_text_layers`.
- `undo.rs`: this tab's side of the chapter's shared layer history: the recording helpers every edit
  site calls (`commit_overlay_geometry`, `persist_raster_geometry_recorded`, `record_node_added`,
  `record_layer_edit`, the coalesced wheel gesture), the stale-projection test
  (`projection_stale`), the undo gate and driver (`undo_blocker`, `undo_layer_edit`), the «Слои»
  undo / redo row and the localized step names.
- `transform_layer/` (own `MODULE_README.md`): transformation layers — the per-page projection
  (`sync_from_doc`), the edit mode and its canvas passes (page menu, outlines, handles), the dock tab,
  the binding-aware placement intent every settle uses, flat-space moves of bound layers, the warp
  switch, the outline clip on canvas and in export, and the «Векторный» kind (`vector.rs`: bound
  texts drawn as derived page-vector renders by the canvas and every export).
- `codec.rs`: overlay JSON <-> typed render params, legacy normalizers, schema-1 -> 2 upgrade.
- `export.rs`: export routes (one-to-one / collecting), page flatten, export job polling; a
  panicked or missing worker result fails the run; PSD pages chosen as PSB are written as `.psb`.
- `flatten_to_file.rs` (native only): flatten ONE page to a file for image-set Save / Save As.
- `autotype.rs`: auto-typing (bubble detection -> alignment) and its debug overlay.
- `helpers.rs`: selection-to-page resolution, seed text, overlay runtime builders, legacy file IO.
- `geometry.rs` / `mesh_geometry.rs`: pure coordinate, hit-test and deform-mesh math (no state).
- `tests.rs`, `composite_characterization_tests.rs`, `clean_snapshot_characterization_tests.rs` (worker clean snapshot pinned to the pre-move behaviour), `raster_tiles_tests.rs` (raster layer tiled draw):
  unit and characterization tests (test-only).

## Contracts and invariants
- Where each contract lives: dock, repaint, export gate, per-frame order -> `../tab.rs` header;
  deferred-save mechanics and quiescence -> `persist.rs`; the move session -> `move_layer.rs`;
  projection, «Слои» order, reconcile-before-reproject, page preloader -> `doc_layers.rs`; chapter
  loader, image import as raster, raster effects -> `render_jobs.rs`; raster selection / menu /
  hit-test, deselect, duplication -> `selection_rasters.rs`; centering assist -> `draw_page.rs`;
  recorded vs not recorded undo -> `undo.rs`; the action set -> `input.rs`; render PNG ownership,
  image-overlay effects -> `render_store.rs`; export snapshots, клин fallback, straight alpha, routes ->
  `export.rs`; mesh density, editor font naming -> `create_upload.rs`; vector warp placement ->
  `vector_transform.rs`; schema-1 conversion safety rules -> `codec.rs`. Do not restate them here.
- No file here decides composite order or visibility: `ms_models::layer_model::ordering` does;
  `doc_layers.rs` is the one mapping onto it, shared by the canvas and the export flatten.
- No file here owns layer geometry: `ms_models::layer_model::geometry` owns the footprint quad, the
  quad homography and the default mesh expansion, the effective mesh and the bilinear sampler. The
  runtime supplies only its policy (centre clamp, scale floor, angle skip and UV allowance in
  `export::default_quad_uv_for_page`, the page clamp of `TypingOverlayDeformMesh`, the sampler's
  degenerate fallbacks). The one exception is display math: the canvas quad drawn in scene space
  (`mesh_geometry::default_overlay_quad_scene`), not a second owner of the persisted geometry.
- The GUI thread does no file I/O beyond the residency / loader-start paths: decode, render,
  export and flatten run on workers (`render_store.rs`, `export.rs`, `flatten_to_file.rs`).
- Input is read only through the frame's `InputFrame` (`input.rs` and the gesture sites); raw
  key reads are forbidden by the crate's `clippy.toml`.

## Editing map
- New command, mode or gesture: `input.rs` (declaration + dispatch), then the widget site.
- Moving a layer in any way: `move_layer.rs` only (a bound layer's flat-space write and settle are
  `transform_layer/mod.rs` helpers it calls).
- Placing a layer in the doc (any settle): `LayerDoc::set_layer_placement` with
  `transform_layer::placement_intent`, never `set_transform` / `set_node_geometry` on a layer that
  may be bound.
- Layer order / visibility on canvas or in export: `ms_models::layer_model::ordering`, then the
  item mapping in `doc_layers.rs`.
- Whether a bound text draws as page vectors or through its raster mesh: ONLY
  `transform_layer::vector` (`vector_route` + the render's fallback); the canvas fill pass
  (`draw_page.rs`), the PNG / PDF flatten (`export.rs`) and the PSD (`crate::psd_export`) ask it
  through `paint_surface_vector` / `TypingExportOverlaySnapshot::surface_vector`.
- When an edit is written to disk: `persist.rs` (policy: `../MODULE_README.md`, "Deferred text writes").
- A new layer edit: record it through `undo.rs` right after it reached the doc (an unrecorded edit
  of a recorded kind breaks the shared history; rules in the `undo.rs` header).
- A new stored text parameter: `codec.rs` plus the schema owner `../panel/text_params_schema.rs`.
- Export format or route: `export.rs` (+ `../psd_export.rs`, `../pdf_export.rs`).
- How a layer's quad / mesh is derived or sampled: `ms_models::layer_model::geometry` first.
- The deform edit-grid density or the out-of-page allowance: the constants `DEFORM_EDIT_GRID` /
  `MAX_OUT_OF_BOUNDS_UV` in `ms_models::layer_model::geometry`; the one place a stored mesh is
  resampled to the edit grid is a text overlay's transform-mode entry (`create_upload.rs`
  `ensure_overlay_deform_mesh`); a raster's perspective mode (`selection_rasters.rs`
  `ensure_raster_deform_mesh`) edits its stored mesh at its own density.
- A new per-tab studio hook: `studio_tab.rs`.
