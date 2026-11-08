# Module: crates/ms-models/src/layer_model/surface

## Purpose
Transformation layers («Слой трансформации»; "surface" in code): a layer of the hierarchy that
renders nothing itself but warps the raster and text layers bound to it. This module is the ONE
owner of their mapping math, of the binding rule, of the materialization of a bound layer's page
geometry, of the outline clip coverage and of the `LayerDoc` operations that keep all of it
consistent. GUI-free; the tabs (typing: editor, panel, menus, move sessions; PS: list, placement)
build on the API here.

## Architecture
- **Data.** On disk a surface is a side table, `PageLayers.surfaces` (`manifest::SurfaceRec`,
  schema v5), and a bound layer carries `LayerRec.surface_binding` (`SurfaceBindingRec`). An older
  build ignores both and keeps rendering the page. In memory a surface is a `LayerNode` of kind
  `NodeKind::Surface` with `NodeBody::Surface(SurfaceBody)`, so every Z owner (reorder, band order,
  lists) treats it as a node; its `transform` is derived (outline-bounds centre), its `deform` is
  `None`, it has no pixels.
- **Grid and source** (`source.rs`): the user edits two things. The GRID is the mapping quad (4
  page-px corners). The SOURCE («исходник») is a flat polygon in real units (rectangle / triangle /
  ellipse preset or custom vertices), normalized so its box starts at `(0, 0)`; its box maps onto
  the grid, so `uv_size` IS the source's box size (model-owned invariant) and the source's size and
  shape drive the warp scale (a bigger source shows bound text smaller; a wider one compresses it
  horizontally). The page OUTLINE (clip and intersection test) is DERIVED, the forward image of the
  source's vertices (exact: a homography keeps edges straight), never edited; it is still written
  (`outline_px`) for page ops and older readers. `source.display_px` (where the source is drawn on
  the page) is cosmetic. A record without `source` gets one on read (rectangle of `uv_size` when its
  outline is the grid, else the inverse-mapped outline; its bindings then keep their relative
  position and are re-materialized once).
- **Mapping** (`mapping.rs`): flat `(u, v)` in `[0, uv_size]` <-> page px. Phase 1 has one kind, the
  exact 4-point homography, built on `geometry::QuadHomography` (the crate's one homography). The
  on-disk mapping is tagged by `kind`; an unknown kind (a later cylinder / mesh) or a malformed
  record is kept VERBATIM (`SurfaceMappingRec::Unknown`) and makes the surface INERT.
- **Binding** (`binding.rs`): a layer binds to the active surface whose outline intersects its
  UNWARPED affine footprint, nearest in Z, tie -> the one above. A layer with its own deform mesh is
  never bound. The binding stores the layer's centre `(u, v)`, rotation and scale in flat space.
- **Materialization** (`materialize.rs`): binding -> `transform` (centre = image of `(u, v)`) plus a
  deform mesh sampled through the exact mapping on the smallest odd grid in `9..=65` whose bilinear
  cells stay within 0.5 page px. That `transform` / `deform` pair is a cache stored on the node, so
  canvas, export, PSD, PS composite, page ops and older builds render a bound layer with no
  knowledge of surfaces. `warp_disabled` places the layer flat at the image of `(u, v)` (no mesh,
  no outline clip) while keeping the binding.
- **Clip** (`clip.rs`): anti-aliased coverage of an outline (supersampled
  `ms_raster::fill_polygon_spans` + `ms_raster::downscale_box`, in stripes, cropped to the outline's
  box). Consumers multiply a bound, warp-enabled layer's alpha by it, sampled through the layer's
  materialized mesh (the page mask clip's seam).
- **Doc operations** (`doc_ops.rs`): see Contracts.

## Files and submodules
- `mod.rs` — `SurfaceBody` (grid, source, derived outline), `SurfaceShape` (grid + source),
  `SurfaceParamsValue`, `SurfaceSpec`, `surface_rec`.
- `source.rs` — `normalize`, `source_size`, presets (`rectangle`, `triangle`, `ellipse`),
  `derived_outline`, `mapping_of`, `default_display_px`, `rescale_binding`, `active_body`,
  `body_from_record` (+ `ReadBody`), `SourceError`.
- `mapping.rs` — `Homography` (`from_rec`, `from_quad`, `forward`, `inverse`, `jacobian`), `MappingError`.
- `geometry.rs` — outline rules: `validate_outline`, `point_in_polygon`, `segments_intersect`,
  `polygon_bounds`, `polygon_area`, `OutlineError`.
- `binding.rs` — `SurfaceProbe`, `BindingProbe`, `footprint_polygon`, `footprint_intersects_outline`,
  `resolve`, `bind`.
- `materialize.rs` — `footprint_uv`, `grid_for`, `materialize`, `flat_transform`, `placement_of`, the grid constants.
- `clip.rs` — `outline_coverage`, `OutlineCoverage`, `ClipError`.
- `doc_ops.rs` — `impl LayerDoc` for surfaces, `PlacementIntent`, `PlacementError`,
  `SurfaceEditError`, `BoundGeometry`, `LayerEditOp::surface_lifecycle`.
- `tests.rs` — math, rule, doc state machine, history and persistence tests.

## Contracts and invariants
- `LayerDoc::set_layer_placement(page, uid, PlacementIntent)` is the ONE placement entry point of a
  raster / text layer for both tabs: it resolves the binding and materializes the geometry. It
  RECORDS NOTHING and returns the placement it replaced; the tab records
  `LayerEditOp::Geometry { before, after: node_geometry(..) }` at gesture settle (`NodeGeometry`
  carries the binding, so undo restores the binding and its materialized result together).
  `set_node_geometry` writes a `NodeGeometry` verbatim (the undo path): `NodeGeometry::new` is an
  UNBOUND value.
- Surface edits (`add_surface`, `remove_surface`, `set_surface_quad`, `set_surface_source`,
  `set_surface_source_display`, `set_surface_params`) return the ready `LayerEditOp` to record. A
  grid or source edit re-materializes every bound layer in the same mutation (a source edit first
  re-places `(u, v)` relative to the box, `source::rescale_binding`) and is refused when one would
  reach beyond the horizon; a display move touches no layer but is an undo step. The
  `SurfaceGeometry` op carries both shapes and the bound layers' placements on each side, so undo
  restores grid, source, display and the bindings together; its apply re-materializes for the
  layers' current size and keeps the recorded geometry when that fails (never refused by a bound
  layer). Removing a surface unbinds its layers (each keeps its flat placement), and the op's undo
  rebinds them exactly.
- Bindings change only at a placement, never because a surface moved; a layer whose image is
  re-rendered at another size is re-materialized in the same mutation (`set_text_render`,
  `set_effects`, `set_raster_pixels`). A tab that re-fits a bound layer after a re-render calls
  `LayerDoc::refit_bound_layer` (keeps the binding exactly, never re-runs the binding rule; a fit
  past the horizon is refused with nothing changed), never `set_layer_placement`;
  `refit_bound_layer_with(.., rotation, scale)` is the same with the flat rotation / scale of a panel
  slider edit set in the binding (surface, `(u, v)` and `warp_disabled` kept).
- `materialize::placement_of` is the ONE `warp_disabled` split (flat placement vs warped mesh); the
  tabs' previews call it.
- A re-added layer (undo of its delete) whose surface is gone comes back unbound and flat (the
  dangling-binding rule). A refused surface undo step (a bound layer grew past the restored shape's
  horizon) is skipped by the history; the page's stack is kept.
- Bindings to an INERT surface (unknown mapping kind) read as unbound but are written back verbatim
  while that surface is kept (`persist::SurfacesEdit` never clears them).
- Every doc save of a page that holds (or held) surface state carries the page's full
  `persist::SurfacesEdit` (surfaces + every node's binding) as a structural part applied last; the
  raster and text writers PRESERVE the side table and the bindings they find. Merge: the staging
  page's surfaces win (the `groups` precedent).
- Reading never fails on surfaces: an inert surface stays (round-trips verbatim) and binds nothing; a
  binding naming a missing or inert surface reads as unbound (logged). The materialized cache on disk
  is not recomputed on load.
- Drawing consumers never draw a surface node; `ordering::CompositeKey::Surface` exists for list
  consumers (it ranks above text at equal Z).

## Editing map
- New mapping kind (cylinder, mesh): a `SurfaceMappingRec` variant + its serde tag (`manifest.rs`),
  its math next to `Homography`, `SurfaceBody::active_homography` generalized (and the binding /
  materialize calls that take a `Homography`).
- Vector warping (a later phase): `SurfaceTransformKind::Vector` is stored but inert; the renderer's
  vector warp must then be fed from the surface instead of the materialized raster mesh.
- Grid density / error bound: `materialize.rs` constants.
- Binding rule: `binding.rs` (`resolve`); placement state machine: `doc_ops.rs`.
- Persisted surface state: `persist::SurfacesEdit` (`persist/structural.rs`), the doc's attach in
  `layer_doc.rs` (`attach_surfaces_edit`, `write_page_surfaces`).
