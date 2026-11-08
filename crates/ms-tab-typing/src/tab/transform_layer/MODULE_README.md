# Module: crates/ms-tab-typing/src/tab/transform_layer

## Purpose
The typing tab's side of transformation layers («Слой трансформации»; "surface" in the model): a
layer of the hierarchy that renders nothing itself and warps the text and raster layers bound to it.
The model, the mapping / binding / materialization / clip math and the doc operations are owned by
`ms_models::layer_model::surface` (read its `MODULE_README.md` first); this directory is the tab's
projection, edit mode, editor, dock tab, page menu and outline clip. In the editor a layer is a GRID
(four page-px corners: the perspective; dragged inside, it moves whole) and a SOURCE (the flat,
real-size shape the grid maps: rectangle / triangle / ellipse / custom vertices, drawn only for the
selected layer at its cosmetic display position); the page OUTLINE (clip and hit test) is derived
from the two and has no handle. A child of `tab` (not a crate
sibling) because it reads and writes the private runtime of `TypingTextOverlayLayer` (overlays,
rasters, move session) like every other `tab/` file.

## Architecture
```text
sync_from_doc ──> TypingTransformLayerState::project_page (per-page ProjectedSurface, changed uids)
draw_canvas_overlay_on_page (tab.rs)
  -> refresh_bound_layer_previews        live warp of rotated / scaled bound layers
  -> editor::transform_layer_page_input  page widget UNDER the layer widgets (over the canvas row):
                                          page menu, edit-mode body select / menu / grid drag, the
                                          selected source's body drag and edge double-click; hands
                                          the canvas' page click back
  -> on_page_click (after the layer pass) the one deselect decision, for that page click
  -> draw_page_overlays                  (layers)
  -> editor::transform_layer_page_overlay outlines (always), the selected layer's grid + corner
                                          handles and source + vertex / box-corner handles, each per
                                          its view checkbox, OVER the layers
editor drags settle ──> create::write_surface_edit: grid -> set_surface_quad, source shape / size ->
               set_surface_source, source position -> set_surface_source_display (one step each)
move_layer.rs  TypingLayerMoveBase::Surface ──> write_surface_move_geometry (flat-space preview)
               settle ──> settle_surface_layer_move (set_layer_placement Uv)
undo.rs        commit_overlay_geometry ──> set_layer_placement(placement_intent(..))
selection_rasters.rs  raster funnels ──> place_raster_in_doc ──> set_layer_placement
every surface doc edit ──> with_surface_doc (lock, stale -> re-project, reconcile, edit + record,
               re-project, whole-page save)
```

## Files and submodules
- `mod.rs` — `TypingTransformLayerState` (projection, mode, selection, drag, page-menu requests, the
  two view preferences),
  `ProjectedSurface`, `SurfaceDrag`, the pure placement rules (`warp_active`, `placement_intent`,
  `flat_delta`; the warp-disabled / warped split is `surface::materialize::placement_of`), bound-layer preview refresh, flat-space move write and settle, the
  warp switch, the `with_surface_doc` funnel, the drag settle driver, the menu helpers.
- `editor.rs` — the two canvas passes, the pure editor math (`topmost_surface_at`, `nearest_edge`,
  `insert_vertex`, `remove_vertex`, `source_on_page`, `box_corners`, `drag_working`, `working_body`,
  `handle_kinds`), drags and their live preview (bound layers follow a grid or source-size change).
- `create.rs` — new layer at a click (`default_quad_side`, `default_quad`, `quad_uv_size`: a square
  grid with a rectangle source of its pixel size), the geometry write funnel (`SurfaceWrite`,
  `write_surface_edit`), the source presets (`SourcePreset`, `preset_source`), removal, the per-frame
  mode sync with the Actions panel and the page menu's «Создать текст».
- `panel.rs` — the «Слой трансформации» dock tab body (name, type, view checkboxes «Видимость
  сетки» / «Видимость исходника», source presets, deletion) and the «Слои» row of a transformation
  layer.
- `clip.rs` — the outline clip: canvas `CoverageCache`, export `ExportSurfaceClip`, the samplers
  `apply_coverage_to_rgba` / `apply_coverage_to_color_image`.
- `tests.rs` — pure math, clip, S-141 and the doc round trips (create, bind on drop, flat move,
  unbind, warp switch, grid drag + undo gate, source drag moves only its display, a bigger source
  shows the bound text smaller, presets, view preferences and handles).

## Contracts and invariants
- **One placement entry point.** Every settled placement of a text or raster reaches the doc through
  `LayerDoc::set_layer_placement`, with `placement_intent`: a bound, warp-enabled layer's mesh is
  the binding's materialized cache and is dropped from the intent (the doc re-materializes); any other
  mesh is the layer's OWN deform (never bound). `undo::same_geometry` and the runtime
  `NodeGeometry`s carry the binding, so a comparison or an undo never unbinds silently.
- **Bound layers are doc-placed only.** The raw reconcile funnels (`reconcile_page_text_geometry_into_doc`,
  `sync_overlay_state_into_doc`) and the visibility limit skip bound layers; their runtime mesh is a
  page-clamped preview of the doc's cache.
- **Live preview, settle in the doc.** A move of a bound layer happens in flat space
  (`TypingLayerMoveBase::Surface`: the exact inverse mapping of the page delta, also for keyboard
  nudges); rotation / scale previews re-materialize per frame; an editor drag previews its bound
  layers. All of it is runtime-only until the settle, which records ONE step.
- **Own deform vs binding** are mutually exclusive: «Войти в режим трансформации» (raster and
  vector) is disabled with a hint while the layer is bound with its warp on.
- **Clip.** A bound, warp-enabled layer shows and exports only inside its transformation layer's
  outline (alpha × coverage sampled through its page mesh), composed with the page-mask clip; a
  layer with nothing left inside is drawn and exported EMPTY. The page-mask clip treats a mask with
  no painted pixel as no mask. The canvas coverage is cached per (page, layer, outline, page size).
- **Grid, source, outline.** The user edits only the grid and the source. A source shape or size
  change re-places bound layers relative to the box (the doc's rule) and shows them smaller / larger
  without moving the grid; moving the drawn source changes nothing but where it is drawn. The
  derived outline is drawn for every layer in the mode, the selected one highlighted, even with both
  view checkboxes off. The view checkboxes are tab preferences persisted at exit
  (`TextTab.transform_layer_grid_visible` / `transform_layer_source_visible`, default shown), never
  doc data; a hidden grid or source has no handles and is not dragged.
- **Edit mode.** Transformation layers are drawn, hit and edited only while the mode is on; the
  layer tools stay usable alongside it. Its dock tab shows while one is selected; the transformation
  layer and layer selections are exclusive. The page menu works in and out of the mode.
- Every transformation-layer doc edit goes through `with_surface_doc` and records its own step; the
  undo gate refuses while an editor drag is open.
- A text created on a transformation layer is placed through `set_layer_placement` before its add is
  recorded (`bind_created_layer`): it binds like a dropped layer, and the one add step carries the
  binding.
- A new layer's default name takes the smallest free number on its page (`free_default_name`).
- **A re-render never binds or rebinds.** The edit-render landing (`render_jobs.rs`) refits a bound
  text to its new size with `LayerDoc::refit_bound_layer_with` (surface and flat position kept, even
  when the outline no longer covers it or a nearer layer lies over it; the panel's rotation / scale go
  into the binding when they differ from the doc's; not recorded, like every render edit); a refit beyond the horizon keeps the old
  placement and tells the user; an unbound text keeps the plain transform push.

## Editing map
- New editor gesture: declare it in `../input.rs` (`typing.transform_layer.*`), resolve it in
  `editor.rs` with `InputFrame::gesture_for`.
- New source preset: `create.rs` (`SourcePreset`, `preset_source`; the shapes are
  `ms_models::layer_model::surface::source`) + a button in `panel.rs`.
- New kind of editor drag: `SurfaceDragKind` (`mod.rs`), `drag_working` / `handle_kinds` and the
  settle's `SurfaceWrite` (`editor.rs`).
- How a bound layer is placed or previewed: `mod.rs` (`placement_intent`; `surface::materialize::placement_of`), the
  binding rule itself is `ms_models::layer_model::surface::binding`.
- The clip's supersampling or sampling: `clip.rs`; the coverage math is `surface::clip`.
- Vector warping (a later phase): `SurfaceTransformKind::Vector` is shown disabled in `panel.rs`.

## Known gaps
- The export's disk fallback (a page flattened from `layers.json` without a projection) has no
  transformation-layer projection: its rasters export without the outline clip.
- The page menu and the editor are mouse-only; a finger long-press does not open the page menu.
- While the grid or the source is dragged, bound layers keep the doc's outline clip until the release.
