# Module: crates/ms-tab-typing/src/tab/transform_layer

## Purpose
The typing tab's side of transformation layers («Слой трансформации»; "surface" in the model): a
layer of the hierarchy that renders nothing itself and warps the text and raster layers bound to it.
The model, the mapping / binding / materialization / clip math and the doc operations are owned by
`ms_models::layer_model::surface` (read its `MODULE_README.md` first); this directory is the tab's
projection, edit mode, editor, dock tab, page menu and outline clip. In the editor a layer is a GRID
(`SurfaceGrid`: four page-px corners in «Перспектива», a lattice in «Сетка по прямоугольнику», or
handles on the source contour, its inner rings and centre in «Сетка по контуру»; dragged inside, it
moves whole) and a SOURCE (the flat,
real-size shape the grid maps: rectangle / triangle / custom vertices, or a smooth closed curve
through control points such as the ellipse preset, drawn only for the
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
  -> editor::transform_layer_page_overlay outlines (always), the selected layer's grid lines + grid
                                          handles (quad corners / lattice points / contour handles;
                                          orange) + rotation handle and source + vertex / box-corner
                                          handles (blue), each per its view checkbox, OVER the layers
editor drags settle ──> create::write_surface_edit: grid (handle, move, rotation) -> set_surface_grid,
               source shape / size -> set_surface_source, source position ->
               set_surface_source_display (one step each)
panel «Режим» / lattice size / «Внутренние ручки» / contour counts ──> write_surface_edit ->
               set_surface_mode / set_surface_mesh_size / set_surface_mesh_interior /
               set_surface_contour_counts (one step each)
move_layer.rs  TypingLayerMoveBase::Surface ──> write_surface_move_geometry (flat-space preview)
               settle ──> settle_surface_layer_move (set_layer_placement Uv)
undo.rs        commit_overlay_geometry ──> set_layer_placement(placement_intent(..))
selection_rasters.rs  raster funnels ──> place_raster_in_doc ──> set_layer_placement
vector.rs  per drawn page drive_surface_vector_renders (vector-routed, settled texts, key moved)
               ──> worker render_text_to_page ──> poll ──> clipped texture ──> draw_page fill pass;
               exports: snapshot surface_vector (ready or rendered on the export worker)
every surface doc edit ──> with_surface_doc (lock, stale -> re-project, reconcile, edit + record,
               re-project, whole-page save)
```

## Files and submodules
- `mod.rs` — `TypingTransformLayerState` (projection, mode, selection, drag, page-menu requests, the
  two view preferences),
  `ProjectedSurface`, `SurfaceDrag`, the pure placement rules (`warp_active`, `placement_intent`,
  `flat_delta`; the warp-disabled / warped split is `surface::materialize::placement_of`), bound-layer preview refresh, flat-space move write and settle, the
  warp switch, the `with_surface_doc` funnel, the drag settle driver, the menu helpers.
- `editor.rs` — the two canvas passes, the pure editor math (`surfaces_at`, `is_repeat_click`, `pick_on_click`,
  `press_target`, `nearest_edge`,
  `insert_vertex`, `insert_vertex_on_shape_edge`, `remove_vertex`, `source_on_page`, `box_corners`, `drag_working`, `working_body`,
  `handle_kinds`, `grid_handle_look`, `grid_corners`, `grid_centre`, `rotation_handle`,
  `grid_lines_flat`), drags and their live preview (bound layers follow a grid or source-size change).
- `create.rs` — new layer at a click (`default_quad_side`, `default_quad`, `quad_uv_size`: a square
  grid with a rectangle source of its pixel size), the geometry write funnel (`SurfaceWrite`,
  `write_surface_edit`), the source presets (`SourcePreset`, `preset_source`, the ellipse parameter
  rules, `regenerate_smooth_ellipse`), removal, the per-frame
  mode sync with the Actions panel and the page menu's «Создать текст».
- `panel.rs` — the «Слой трансформации» dock tab body (name, type, view checkboxes
  «Видимость сетки» / «Видимость исходника», source presets, then the mapping block «Режим»
  (`MODE_CHOICES`: «Перспектива» / «Сетка по прямоугольнику» / «Сетка по контуру») with the lattice
  size and «Внутренние ручки» in the rectangle grid, the density («Ручек на сторону» / «Ручек по
  контуру», by source kind) and «Внутренние кольца» in the contour grid, deletion), its pure write
  rules (`mode_write`, `mesh_size_write`, `contour_density_range`, `contour_counts_write`, the
  deferred commit `take_when_idle`) and the «Слои» row of a transformation layer.
- `vector.rs` — the «Векторный» kind: the route owner `vector_route` (a warp-enabled bound TEXT on
  an active «Векторный» layer; rasters and the rest stay on the raster warp) and the refusal classes
  (`VectorFallback`), the page mesh `page_warp_for` (exact mapping over the binding's footprint,
  refined to `PAGE_WARP_MAX_ERROR_PX`, `effect_scale` = binding scale × `sqrt|det J|`), the product
  key `vector_key`, the latest-wins worker jobs and canvas textures (`SurfaceVectorRenders`), and the
  export side (`SurfaceVectorExport`, `resolve_surface_vector`, `export_vector_clipped_rgba`,
  `psd_text_case`).
- `clip.rs` — the outline clip: canvas `CoverageCache`, export `ExportSurfaceClip`, the samplers
  `apply_coverage_to_rgba` / `apply_coverage_to_color_image`.
- `tests.rs` — pure math, clip, S-141 and the doc round trips (create, bind on drop, flat move,
  unbind, warp switch, grid drag + undo gate, source drag moves only its display, a bigger source
  shows the bound text smaller, presets, view preferences and handles, the grid mode: lattice
  handles, lattice point drag, rotation handle and drag, panel mode / size / interior writes; the
  contour mode: handle looks and views, rings and spokes, rotation centre, three-mode and count
  rules, mode / counts / handle-drag steps, the not-star-shaped message; the «Векторный» kind: route, refusal
  classes, page-mesh accuracy and effect scale, product key, PSD case, the kind write).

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
- **Three mapping modes, one generic path.** The projection, previews, moves, outline and grid-line
  drawing go through the generic `SurfaceMapping` (`ProjectedSurface::active_mapping`), the drag's
  working copy is a `SurfaceGrid`, and a grid write is `set_surface_grid` — so a rectangle- or
  contour-grid layer is drawn (its lines curved, through the handles: the lattice's lines, or the
  contour curve, its inner rings and the spokes to the centre from the model's `ContourLayout`),
  moved whole and has its source edited like a perspective one. `GridCorner(i)` is grid handle `i` of
  every mode: the four quad corners, a lattice point (boundary always, interior only while
  `MeshGrid::interior` is on), or a contour handle (every stored one: the model derives none; its
  role — vertex, on a side, ring, centre — only picks its look). The working copy
  is always the model's canonical grid (`SurfaceGrid::canonical`: a derived interior is re-derived
  during the drag, never by the tab's own math); a folding lattice keeps the last valid copy.
- **Rotation handle.** While the grid is shown, a round handle (the text layers' rotation-handle
  look, `Alias` cursor) sits `ROTATE_HANDLE_DISTANCE_PX` screen points outward from the middle of
  the flat top edge (the mapping's image of `(W / 2, 0)`, normal pointing away from the centre).
  Its drag turns the whole grid about `grid_centre` — the MEAN OF THE FOUR GRID CORNERS (a contour
  grid: of its boundary handles' bounding box, so the ring count never moves it) — by the pointer's
  angle change around it (`SurfaceGrid::rotated_about`); the source is not
  turned. One `set_surface_grid` step on release.
- **Mode, lattice and contour parameters** are doc data written from the panel: «Режим» at once (only
  on a change; to «Перспектива» keeps the four corners), the lattice size and the contour counts once
  the spin boxes are idle (the same deferred commit as the ellipse parameters), «Внутренние ручки» at
  once; one step each. A source that is not star-shaped cannot be in the contour mode (the switch or
  the source edit is refused with its own message); any other source edit there resets the bend
  (the model's rule). A source drag previews exactly that rule (`editor::source_edit_preview_grid`
  over `surface::grid_after_source_edit`): the re-laid-out grid, or, for a shape the release refuses,
  the last valid copy with the outline drawn refused. The contour fields offer only counts within the
  model's handle budget (`panel::contour_count_ranges`); a refusal over it has its own message.
- **The editor never builds a mapping per frame.** Idle, it draws through the projection's cached
  mapping; a drag builds the working mapping and outline once per changed working copy and keeps
  them in `SurfaceDrag`.
- **Two colour families.** The grid (lines, handles) is orange (`ms_theme::canvas::CROP_FRAME`), the
  source (shape, box, vertex and box handles, leaders) blue (`SELECTION` / `SELECTION_HOVER`). A
  view checkbox hides its family's handles too: the source's own handles exist only while
  «Видимость исходника» is on, the grid's only while «Видимость сетки» is on.
- **Grid, source, outline.** The user edits only the grid and the source. A source shape or size
  change re-places bound layers relative to the box (the doc's rule) and shows them smaller / larger
  without moving the grid; moving the drawn source changes nothing but where it is drawn. The
  derived outline is drawn for every layer in the mode, the selected one highlighted, even with both
  view checkboxes off. The view checkboxes are tab preferences persisted at exit
  (`TextTab.transform_layer_grid_visible` / `transform_layer_source_visible`, default shown), never
  doc data; a hidden grid or source has no handles and is not dragged.
- **Smooth sources.** A smooth source is drawn, hit-tested and boxed by its flattened shape polygon
  (`source::shape_polygon`, the model's one owner); its vertex handles are its CONTROL points, box
  handles scale the control points, an edge double-click inserts a control point into the control
  segment of the hit edge (`insert_vertex_on_shape_edge`), and every source write keeps the
  `smooth` flag. The ellipse's «Количество ручек» (3..=32, default 4) and «Поворот» (`[0, 360°/n)`)
  are remembered tab state, never doc data; a change on a selected smooth source regenerates it at
  its box size as ONE step once the widget interaction ends (`panel.rs` `draw_ellipse_params`).
- **Canvas hit of overlapping layers.** The canvas hits only visible, active transformation layers
  (a hidden or inert one is selected from the «Слои» list), topmost Z first. A select click picks the
  topmost; a click again within `SELECT_CYCLE_TOLERANCE_PX` screen points of the previous one picks
  the next layer below the selected one there (wrapping to the top); a click elsewhere starts from the
  top again. A body drag and the layer menu act on the selected layer where it is hit, else the
  topmost. The selected layer's handles lie above the page widget, so they keep priority.
- **«Векторный» kind: derived, never stored.** A bound text of a «Векторный» layer is drawn from a
  page render of its glyph outlines through the exact mapping (`ms_text_render::pipeline::
  render_text_to_page`, effects after the warp in page px), made on a worker and kept per text uid
  under `vector_key` (render data, plain size, binding, projected mesh). The stored plain PNG and the
  materialized `transform` / `deform` stay the truth (PS editor, older builds, the disk-fallback
  export: `dev-docs/known_gaps.md` KG-039), the canvas preview during a surface drag or a move, and
  the fallback of every refusal (colour glyphs, the mirror effect, too large, a mesh that cannot be
  built), counted per reason in the panel. The canvas draws a current product at its page rectangle,
  clipped like the raster (page mask, outline); PNG / PDF blit it at its origin, the PSD keeps its
  hidden editable text plus the product as the visible raster (`psd_text_case`); an export renders a
  missing or stale product itself on the export worker. Rasters bound to it stay raster. A product
  lives only as long as its text (removal, reload and unknown uids free it and cancel its job); its
  texture is in the tab's GPU accounting (`gpu_memory_snapshot`) and evictable.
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
- Grid editing: lattice / contour handles in `handle_kinds` and their look in `grid_handle_look`, the
  drawn lines in `grid_lines_flat`, the rotation handle in `rotation_handle` / `grid_centre`
  (`editor.rs`); the panel's mode / size / interior / contour counts in `panel.rs`
  (`draw_mapping_params`, `draw_contour_params`), routed through `SurfaceWrite` (`create.rs`) to
  `LayerDoc::set_surface_mode` / `set_surface_mesh_size` / `set_surface_mesh_interior` /
  `set_surface_contour_counts`; a refusal's message in `write_surface_edit`.
- How a bound layer is placed or previewed: `mod.rs` (`placement_intent`; `surface::materialize::placement_of`), the
  binding rule itself is `ms_models::layer_model::surface::binding`.
- The clip's supersampling or sampling: `clip.rs`; the coverage math is `surface::clip`.
- The «Векторный» route, page mesh or product key: `vector.rs`; the canvas use is the fill pass of
  `../draw_page.rs` and the upload in `../create_upload.rs`, the exports `../export.rs`
  (`flatten_page_rgba`) and `crate::psd_export`.

## Known gaps
- The export's disk fallback (a page flattened from `layers.json` without a projection) has no
  transformation-layer projection: its rasters export without the outline clip.
- The page menu and the editor are mouse-only; a finger long-press does not open the page menu.
- While the grid or the source is dragged, bound layers keep the doc's outline clip until the release.
