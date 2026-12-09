# Module: crates/ms-tab-ps-editor/src

## Purpose
Standalone Photoshop-like, single-page, layered editor exposed as the `AppTab::PsEditor`
(«PS-подобный редактор») tab. Unlike Translation / Cleaning / Typing it is **not** a `CanvasView`:
it owns its own pan/zoom camera, layer stack, selection, tool set and tiled GPU cache.

Crate root of `ms-tab-ps-editor`, re-exported by the binary from `src/tabs/mod.rs` as
`crate::tabs::ps_editor`. Layer: above `ms-canvas` / `ms-models` / `ms-tools` / `ms-widgets` and
`ms-tab-typing` (the layers panel renders typing's text preview label), below `studio.rs` and the
page-manager tab. It must never name `studio` or `launcher`. Public entry points: `PsEditorTabState`
(`draw`, `handle_hotkeys`, `undo` / `redo`, `flush_layers`, `has_deferred_layer_edits`,
`sync_view_from_canvas` / `current_page` / `camera`, the model setters) and
`ps_editor_default_dock_layout` (`pub`: the studio restores the stored arrangement against it,
`StudioTab::default_dock_layout`).

## Architecture
```
project page -> page_loader (worker): source + clean ColorImage + DecodedPagePayload
                (user rasters / texts / groups, decoded lock-free by LayerDoc::decode_page_payload)
             -> poll_loader: brief doc lock to insert_decoded_page (never a decode under the lock)
             -> LayerStack (Source + Clean base layers); sync_view_from_doc projects the user
                rasters, texts and bands from the shared LayerDoc (the source of truth)
             -> per-layer LayerTiles cache over ms_widgets::tiled_image (sized to the layer
                image, one shared per-frame tile budget)
             -> draw_canvas: composite bottom -> top, each layer local -> page -> screen
tool input  -> active PsTool::interact -> ToolOutcome (dirty rect / selection change)
            -> tile invalidation; marquee from Selection::outline_loops
tool worker -> PsTool::poll_workers (poll_tools, every tool) -> PsTool::take_actions
            -> apply_tool_actions -> commit_pixel_region (doc push + one history step, or the
               CleanOverlaysModel write)
```
- **Base layers** project shared state: `Исходник` from `CleanOverlaysModel::cached_page_rgba`
  (read-only in every respect) and `Клин` from `overlay_rgba` (absent → transparent), whose PIXELS
  are editable and written straight back to the model. Both are structurally locked (never deleted,
  reordered, grouped or transformed; page-sized, identity transform) and can be hidden; in the panel
  `Клин` is listed above `Исходник`, matching the composite.
- **User layers** are doc nodes: rasters (may be smaller than the page, affine `LayerTransform`,
  optional own `deform` mesh), the typing tab's text overlays (display + placement only) and
  transformation layers (listed, never drawn). They persist through the shared `LayerDoc`'s saver
  (`{chapter}_unsaved/layers/layers.json` + PNGs, merged by save-to-project); on-disk schema:
  `crates/ms-models/src/layer_model/`.
- **UI shape:** no static panels — the canvas fills the program-tab area as the BACKGROUND and seven
  floating panel-dock tabs (`ms_widgets::panel_dock`) sit over it (table below).

## Files and submodules
`lib.rs` holds only the `mod` list, the constants, every type of the tab (`PsEditorTabState`, `RowSel`,
`GroupOp`, `PanelActions`, `PsEditorDockCx`, `PsEditorPanelVisibility`, composite views,
`CompositeBound`, `CanvasInput`, `DashRun`, `PsRasterEffectsJob`) and `impl Default`. Behaviour lives
in sibling files, each an `impl PsEditorTabState` block or free functions reached through
`use super::*`. Each file's header holds its detailed contracts.
- `frame.rs`: `draw` (the per-frame entry; full frame order in its header) and the non-layer tab bodies.
- `dock_panels.rs`: default dock layout, tab bodies, «Панели…» menu, visibility rules, hint grid.
- `doc_sync.rs`: model injection, doc -> view projection, cross-tab sync, `route_to_doc`.
- `history.rs`: undo / redo (one chronology), recording sites, doc writers,
  `write_clean_region_to_model`.
- `edit_op.rs`: pixel undo deltas and history captions (ops live in `ms_models::layer_model::history`).
- `page_session.rs`: camera hand-over with `CanvasView`, page loader, page persistence, tool /
  selection setters and the gesture-abandon rules.
- `layers_panel.rs`: the «Слои» panel (rows, selection, active-row contract, active-layer strip,
  panel actions, merge target).
- `grouping.rs`: band moves, group ops and the structural-edit funnel `apply_structural_edit`.
- `tree.rs`: pure unified tree builder (`ordered_user_rows` -> `build_unified_tree` /
  `unified_band_order`).
- `raster_effects.rs`: effects editor, off-thread render, GUI-side apply.
- `canvas_draw.rs`: input gate, `draw_canvas`, tool routing and commits, render cache, composite,
  sampling mode, pixel grid, eyedropper, tab shortcuts.
- `selection_ops.rs`: text drag, marquee, selection menu, copy / cut, `merge_down`.
- `composite.rs`: composite-plan adapter `composite_steps`, `composite_rect`, `composite_to_page`
  and the as-drawn sampler (`PageSampler` / `WarpedLayer`).
- `bound_drag.rs`: `BoundDrag`, the flat-space drag of a layer bound to a transformation layer.
- `raster_ops.rs` (pure raster / record helpers, `overlay_pointer`), `marquee.rs` (decimation and
  arc-length dashing).
- `layers.rs`: `LayerStack`, `Layer`, `LayerKind`, `LayerTransform`, `LayerGroup`; base-layer
  invariants, grouping, persisted default names.
- `selection.rs`: `Selection` mask, `SelectionOp`, pixel-edge outline tracer.
- `text_layers.rs`: `PsTextLayer`, the typing overlays' runtime, kept out of `LayerStack`; drawn
  through its own `LayerTiles` (affine quad, or the control-point mesh split per tile with
  `DeformSubdivision::ControlLines`).
- `viewport.rs`: `PsViewport` camera and `ViewTransform`; `canvas_touch.rs`: finger input.
- `layer_render.rs`: `LayerTiles` (PS glue over the shared `ms_widgets::tiled_image::TiledImage`:
  dirty rects, affine / deform mapping, opacity tint), page checkerboard. Tiling itself (grid,
  tile side `min(1024, max_texture_side)`, budgeted upload, per-tile deform patches) and the
  grid-error policy (`TiledImage::sync_logged`: logged once, failing geometry latched) are never
  re-implemented here.
- `page_loader.rs`: base-layer + user-payload decode worker; the source page is decoded through
  `ms_page_ops::page_decode` (page limits).
- `studio_tab.rs`: `impl StudioTab` (only `default_dock_layout`).
- `tools/`: `PsTool` and the brush, selection, transform, deform and patch tools — own
  `MODULE_README.md`.
- `correction/`: the VIEW-ONLY «Коррекция» GPU pass — own `MODULE_README.md`.
- `tests.rs` (crate-root unit tests), `composite_plan_tests.rs` (pins `composite_steps` and the tree
  order).

## Panels: seven dock tabs over a full-area canvas
| tab id (stable, non-localized) | caption key | body |
|---|---|---|
| `ps_editor.main` | `ps_editor.tab.main` | page switch, «Вписать» / «100%», zoom, spinners, `load_error`, «Сглаживание» / «Сетка пикселей», «Панели…» menu |
| `ps_editor.tools` | `ps_editor.tab.tools` | tool selector by `PsToolSection::ORDER`, «Выделить слой полностью» / «Снять выделение» |
| `ps_editor.active_tool` | `ps_editor.tab.active_tool` | active tool's `options_ui`, or `ps_editor.active_tool.no_options` |
| `ps_editor.hotkeys` | `ps_editor.tab.hotkeys` | active tool's `hotkey_rows`, `ps_editor_common_hotkey_rows`, history status |
| `ps_editor.layers` | `ps_editor.tab.layers` | `layers_panel_body` + `draw_active_controls` |
| `ps_editor.correction` | `ps_editor.tab.correction` | `correction::correction_panel_body` |
| `ps_editor.tool_panel` | the active tool's `PsTool::title` | `PsTool::draw_main_panel`, only while `wants_main_panel` |

The tab ids are PERSISTENCE identities (they key the panel in `user_config` and `PanelDockState`):
non-localized literals, an i18n exclusion (`dev-docs/i18n_exclusions.md` §A9). All seven are
declared every frame (a skipped declaration loses its slot). The canvas is drawn LAST in `draw` yet
ends up underneath (panels are `Order::Foreground` areas, the canvas paints `Order::Background`;
`egui-docs/06-overlays.md`), so its input gate uses THIS frame's panel rects.

## Contracts and invariants
- **No texture in this crate is uploaded outside `LayerTiles`** (rasters and overlays alike): any
  image here can exceed the GPU's maximum texture side.
- **The doc is the source of truth and the persist source.** A page is read from disk once (the
  loader's decode, inserted into the doc); every later state, text pin meta included, comes from the
  doc. When the doc holds the page, persistence writes FROM THE DOC, never from the stack. Layer
  writes are off-thread saver jobs (`enqueue_page_save`, `enqueue_page_text_save`,
  `enqueue_raster_effects`, structural jobs); durability comes from the save-to-project barrier and
  the app-close drain. `layers_dirty` / `has_deferred_layer_edits` report edits not yet enqueued.
  Detail: `page_session.rs`, `grouping.rs`, `doc_sync.rs` headers.
- **Composite order, visibility and group fold have ONE owner: `ms_models::layer_model::ordering`.**
  `sync_view_from_doc` builds `self.bands` with `ordering::doc_page_bands`; `draw_composite` turns the
  user rasters (stack order, own visible / opacity, `group_uid`) and the texts (creation order) into
  `CompositeItem`s and draws `ordering::composite_plan` through `composite_steps`. So: band Z first, a
  raster below a text at equal Z, ties by input order (newest text on top, never page Y), text band
  lookup uid-first, group opacity clamped to `[0, 1]`, an unknown group folds as visible / 1.0. Every
  node-keyed band-Z lookup goes through `ordering::band_z`; the tree, the structural band order and
  the eyedropper take their order from the owner too, so ▲▼ and grouping act on the neighbour the
  user sees. Every text is its own `PinnedText` band: any move / grouping op persists every text of
  the page pinned at its visible Z (`persist::apply_band_order`); ungroup / group delete only clear
  `pinned_by_group`. There is NO pin toggle; the on-disk `pinned` / `text_pinned` flags stay readable
  and are rewritten only by structural edits. Base layers stay outside the plan (drawn first,
  view-only visibility / opacity). Do not re-implement ordering or the fold here.
- **Undo / redo: one chronology, no stack of its own.** User-layer edits record into the chapter's
  ONE layer history inside `LayerDoc` (shared with typing, kept across page switches, ops name their
  page); `Клин` strokes record into `CleanOverlaysModel` stamped with `LayerDoc::history_clock`. One
  keypress takes the most recent action of either; a doc step persists itself
  (`UndoOutcome::persist`). Merge-down, bake, effects, reorders / grouping and view state are not
  undoable here. Detail: `history.rs` header.
- **The `Клин` write-back has one path**, `write_clean_region_to_model` (callers:
  `commit_pixel_region`, `perform_clip`, `merge_down`): push only the rect, model FIRST then local
  state, refuse a model size mismatch, adopt the model revision only when no foreign bump happened.
  Its declaration comment holds the six obligations. Disk persistence of `Клин` belongs to the
  model's autosave / save-to-project; `Исходник` is never written back.
- **Pixel commits share one path**: `commit_pixel_region` (raster delta built before the push;
  `Клин` via the write-back; `Source` nothing), used by the brush commit and by tool-requested
  writes (`apply_tool_actions`). A tool ASKS for a durable commit (`PsToolAction`), never performs
  one; tool worker results are drained in `poll_tools` for every tool. See `tools/MODULE_README.md`,
  «Deferred tool actions».
- **Tool-gesture lifecycle is the TAB's job**: `set_active_tool` (sole writer of `active_tool_idx`)
  and `reset_active_tool` call `PsTool::reset`, a frame routed to a pan / text drag `PsTool::freeze`.
  The brush stroke commit hangs off the stroke's end latch OUTSIDE the routing gate, and every
  abandonment commits a painted stroke first (on a page switch before `persist_current_page`).
  Detail: `canvas_draw.rs`, `page_session.rs` headers.
- **Input gate**: an open popup, a panel rect, any layer above `Order::Background`, or the active
  tool's `captures_canvas_pointer` withholds wheel, zoom anchor, tool routing and the cursor preview
  (`overlay_pointer` + `gesture_in_flight`). Panning and `handle_hotkeys` are never gated, so no
  surface can disable undo / redo. Brush keys and the Alt + click eyedropper are the TAB's
  (`brush_shortcuts`, `sample_visible_composite`). Detail: `canvas_draw.rs` header.
- **The panel's active row**: `panel_primary` is always `Some` while a page is loaded and names an
  existing row (`normalize_panel_primary`); base rows are selectable but structurally locked
  (`RowSel::is_base`). Detail: `layers_panel.rs` header.
- **A page selection is `Some` only when a pixel is set** (`set_selection` / `non_empty_selection`,
  tools' `normalize_selection`): an all-zero mask hides the marquee yet blocks the brush.
- **Page rectangles composite through `composite_rect`** with a named `CompositeBound`; never
  `composite_to_page` (whole page) or per-pixel `sample_visible_composite`. Detail: `composite.rs`.
- **The GUI thread never decodes images** nor holds a model / doc lock across a decode
  (`page_loader`); effects render off-thread latest-wins (`raster_effects.rs`).
- **View aids are session state, not persisted**: «Сглаживание» (one sampling decision,
  `layer_texture_options`, for layer tiles and text overlays), «Сетка пикселей» (a PAGE grid, late
  overlay pass, zoom-gated) and «Коррекция» (`correction/`, the project's GPU shader pass, rendered
  through `egui-shader-layers`; it never writes a layer, the doc, `layers.json` or the clean model).
- **Default layer / group names are persisted literals** (`layers.rs` header); base-layer names are
  display-only and localized.
- **Cross-tab sync** is by `LayerDoc::page_revision` (`refresh_view_if_doc_version_changed`); the
  clean overlay syncs by `CleanOverlaysModel::revision` on tab entry (`sync_view_from_canvas`). This
  tab is excluded from the studio's source-page residency window and manages its own residency.

## Transformation layers
A transformation layer («Слой трансформации», doc `NodeKind::Surface`; model owner
`ms_models::layer_model::surface`) is created and edited only in the typing tab. Here:
- **Listed, never drawn.** `sync_view_from_doc` projects Surface nodes into `surfaces`
  (`tree::PsSurfaceRow`); the tree lists them at their Z (no eye, no `RowSel`, never grouped) with
  inline ▲▼ through `move_band_ref(BandRef::Surface)`. `composite_steps` builds no item for them.
- **Bound layers draw like any placement:** their doc `transform` / `deform` are the binding's
  materialized result.
- **Placements go through the doc's rule** (`history::settle_layer_placement` over
  `LayerDoc::set_layer_placement`). An UNBOUND layer is dragged in page space and settled with
  `PlacementIntent::Affine` (`own_deform`: a bound layer's mesh is never passed as an own mesh);
  dropped on a surface it binds.
- **A BOUND layer is dragged like typing drags it** (`bound_drag::BoundDrag`, begun at the press from
  the doc): pointer travel in the surface's flat (u, v) space, rotation and scale from the binding,
  preview = the binding's materialized placement recomputed every frame
  (`surface::materialize::placement_of`; a proposal beyond the horizon is not adopted), release
  settles `PlacementIntent::Uv` as ONE `Geometry` step; dragged off every surface it unbinds. Text:
  `handle_text_layer_drag`; raster: the transform tool edits the stack transform
  (`PsToolContext::active_layer_bound`) and `preview_bound_raster_drag` turns it into the flat-space
  proposal. Only a layer with its OWN mesh is refused by the transform tool and the text drag.
- **The deform tool makes a mesh the layer's OWN**, which unbinds it; a click that changed nothing
  writes nothing.
- **Every CPU read of the composite samples as drawn**: `composite::PageSampler` samples a layer
  with a mesh (its own or a binding's materialized warp) through that mesh (`WarpedLayer`
  rasterizes the same `ms_widgets::tiled_image::DeformPatch` triangles (`DeformSubdivision::Uniform`)
  `LayerTiles::draw_deform` draws, only inside the
  box the caller reads), any other layer through its affine transform. Its users: merge-down
  (`composite_to_page`; the merged lower layer is written flat, mesh-free and unbound,
  `set_node_geometry(NodeGeometry::new(identity, None))`), selection copy / cut and the patch tool
  (`composite_rect`), the copy/cut layer list (`raster_ops::layer_touches_selection`), the
  eyedropper (`sample_as_drawn`, a one-pixel box on the GUI thread). The cut's CLEAR
  (`raster_ops::clear_selected_pixels`) takes a meshed layer's pixels from the SAME triangle walk
  (`composite::cut_clear_pixels`, sharing `MeshWalk` with `WarpedLayer`): every image pixel whose
  centre maps into a selected page pixel (the affine rule) plus every pixel the copy lifted.
- **No outline clip** in PS (`dev-docs/known_gaps.md` KG-038), and no creation / editing.

## Editing map
Per-file roles are in «Files and submodules»; the non-obvious routes:
- How a `Клин` edit reaches the model: `write_clean_region_to_model` (`history.rs`) only — never a
  second copy.
- Merge target: `merge_candidates_by_band_z` / `raster_below_uid` (`layers_panel.rs`) and `merge_down`
  (`selection_ops.rs`). Base-layer visibility: the `toggle_visible_raster` arm of
  `apply_panel_actions`.
- Which panels exist and their defaults: `ps_editor_default_dock_layout` / `ps_editor_panels_menu`
  (`dock_panels.rs`) + `PsEditorPanelVisibility` (`lib.rs`); what a panel shows: its
  `*_tab_contents` (`frame.rs`) or `layers_panel_body`; when the tool panel appears:
  `tool_panel_visible` (`raster_ops.rs`) + `PsTool::wants_main_panel`.
- Panel row ORDER (incl. the `Клин`-above-`Исходник` tail): `build_unified_tree` (`tree.rs`), never
  the `LayerStack` vector. Reorders: `build_unified_order` / `move_band_one` / `move_group_block`;
  structural persistence and doc mirror: `apply_structural_edit` / `text_pin_meta_after`; active row
  and highlight: `normalize_panel_primary` and the pure helpers of `layers_panel.rs`.
- A tool: `tools/` (its readme), registered in `PsEditorTabState::default` (`lib.rs`). A
  tool-requested write: `apply_tool_actions` / `apply_tool_region_write` (`canvas_draw.rs`) +
  `blend_premul_region`; what any pixel commit records: `commit_pixel_region` +
  `edit_op::raster_pixels_diff` (shared with the brush stroke).
- Page-rectangle compositing and as-drawn sampling: `composite.rs` (`composite_rect`,
  `visible_layers_bottom_to_top`, `PageSampler` / `WarpedLayer` / `MeshWalk`).
- Marquee look: `marquee.rs` + `draw_selection_marquee` + `tools/select.rs` `draw_dashed_preview`;
  `walk_dash_runs` is shared with the brush's cursor outline.
- A TAB-LEVEL shortcut: `handle_hotkeys` AND `ps_editor_common_hotkey_rows` (`canvas_draw.rs`).
- Sampling mode: `layer_texture_options` (`canvas_draw.rs`), the ONE decision. Pixel grid painter:
  `canvas::pixel_grid::draw_pixel_grid` (shared); its gate lives in `draw_canvas`. Colour
  correction: `correction/` + `draw_correction_pass`.
