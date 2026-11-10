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
- **Grid and source** (`source.rs`): the user edits two things. The GRID (`SurfaceGrid`) is the
  page-px part of the mapping: the perspective quad (4 corners, mode «Перспектива»), a mesh
  lattice (mode «Сетка по прямоугольнику», `MeshGrid`) or a contour grid (mode «Сетка по контуру»,
  `ContourGrid`: handles on the source contour, optional inner rings and a centre). The SOURCE («исходник») is a flat shape in real units: a polygon (rectangle /
  triangle preset or custom vertices) or a SMOOTH closed curve through control points
  (`SurfaceSourceRec.smooth`; the ellipse preset, `smooth_ellipse` with `n` handles and a phase),
  normalized so the box of its shape polygon starts at `(0, 0)`; its box maps onto
  the grid, so `uv_size` IS the source's box size (model-owned invariant) and the source's size and
  shape drive the warp scale (a bigger source shows bound text smaller; a wider one compresses it
  horizontally). The page OUTLINE (clip and intersection test) is DERIVED, the forward image of the
  source's shape polygon (its vertices alone on a homography, exact since edges stay straight; each
  edge densified first on a mesh, `MESH_OUTLINE_SAMPLES_PER_CELL` per lattice cell), never edited;
  it is still written
  (`outline_px`) for page ops and older readers. `source.display_px` (where the source is drawn on
  the page) is cosmetic. A record without `source` gets one on read (rectangle of `uv_size` when its
  outline is the grid, else the inverse-mapped outline; its bindings then keep their relative
  position and are re-materialized once).
- **Mapping** (`mapping.rs`, `mesh.rs`): flat `(u, v)` in `[0, uv_size]` <-> page px through ONE
  generic value, `SurfaceMapping` (forward, inverse, Jacobian, `uv_size`, `lattice`,
  `densify_flat`), over three kinds: the exact 4-point homography (`Homography`, built on
  `geometry::QuadHomography`, the crate's one homography) and the MESH (`mesh::MeshMapping`):
  tensor-product uniform Catmull-Rom through a `cols × rows` lattice (each side
  `2..=MESH_MAX_SIDE`), end tangents second-order one-sided (a 2 × 2 lattice is bilinear), linear
  beyond the lattice up to the horizon (normalized uv outside
  `[-MAX_OUT_OF_BOUNDS_UV, 1 + MAX_OUT_OF_BOUNDS_UV]` has no image), inverse by Newton iteration
  seeded by a coarse lattice search. A mesh is usable iff fold-free: one strict Jacobian sign at
  `MESH_FOLD_SAMPLES_PER_CELL` samples per cell side and a simple densified boundary. A mesh with
  `interior == false` stores its DERIVED interior (the discrete Coons patch of its boundary handles,
  `mesh::coons_interior`), applied by `SurfaceGrid::canonical` inside `source::active_body` on every
  write and read. The CONTOUR GRID (`contour::ContourMapping`): its flat layout comes from the
  source (`contour::layout_from_source`: a polygon gets a handle at every vertex plus `per_side`
  evenly along each edge, a smooth source `count` handles evenly by arc length; inner rings are the
  boundary handles scaled toward a centre chosen in the source's kernel), and the page map is an
  affine part plus a thin-plate spline through the densified boundary (per-side Catmull-Rom, so
  corners stay corners; periodic for a smooth source), every ring handle and the centre: exact at the
  handles, C1, no centre singularity, affine extrapolation to the mesh's horizon, Newton inverse.
  The source must be star-shaped about that centre (`MappingError::NotStarShaped`; the kernel margin
  is relative to the smaller box side, so thin convex sources pass). Usable iff fold-free (one
  strict Jacobian sign, either: a MIRRORED grid is legal; a simple densified boundary). A grid holds
  at most `contour::CONTOUR_MAX_HANDLES` handles (boundary + rings + centre), which bounds the O(n³)
  spline solve to a few ms in release: beyond it `Mapping(LatticeSize)`; an explicit count edit is
  refused, a mode switch and a source reset lower their counts to fit (`contour::fit_to_budget`). The record
  is self-contained (normalized flat boundary + centre stored next to the page handles). The on-disk
  mapping is tagged by `kind` (`homography`, `mesh`, `contour`); an unknown kind (a later cylinder)
  or a malformed record is kept VERBATIM (`SurfaceMappingRec::Unknown`) and makes the surface
  INERT.
- **Binding** (`binding.rs`): a layer binds to the active surface whose outline intersects its
  VISIBLE footprint (`probe_footprint`), nearest in Z, tie -> the one above. The visible footprint
  of a layer currently bound and warped is the page image of its flat footprint on that surface
  (`visible_footprint`), so a nudge never binds to a surface it does not visibly touch and a layer
  dragged visibly off its surface unbinds; an unbound or warp-disabled layer is probed by its plain
  affine footprint (what it shows). A layer with its own deform mesh is never bound. The binding
  stores the layer's centre `(u, v)`, rotation and scale in flat space.
- **Bind / unbind keep what the layer shows** (`binding.rs`: `local_similarity`,
  `visible_placement`, `bind_keeping_visible`, one owner, used by `set_layer_placement` on every
  transition). The mapping's local similarity at `(u, v)` (`LocalSimilarity`) is `sqrt(|det J|)`
  (area-preserving uniform scale) and the polar rotation of J; on a MIRRORED mapping (`det J < 0`)
  the reflection is factored out as a flip of the flat v axis and a flat rotation shows reversed
  (`page = θ - flat`). Only a collapsed J (`|det| ≤ ε`) has none; a new binding then falls back to
  `bind` (cache convention). A warped layer that unbinds is placed flat at its
  visible centre, scale = flat scale × local scale, rotation = flat rotation + local rotation
  (only the warp disappears); a warp-disabled one keeps the flat placement it is drawn with. A
  layer that newly binds (from unbound, or moved onto another surface) gets the inverse: flat
  scale = page scale / local scale, flat rotation = page rotation - local rotation. A layer
  re-placed on the surface it is bound to keeps the CACHE convention: its `transform` holds the
  flat rotation and scale (`materialize::flat_transform`), and an `Affine` intent's rotation /
  scale are copied into the binding as given (`bind`).
- **Materialization** (`materialize.rs`): binding -> `transform` (centre = image of `(u, v)`) plus a
  deform mesh sampled through the exact mapping (either kind) on the smallest odd grid in `9..=65` whose bilinear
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
- `mod.rs` — `SurfaceBody` (mapping record, source, derived outline; `active_mapping`, `shape`),
  `SurfaceShape` (grid + source), `SurfaceGrid` (+ `canonical`, `translated`, `rotated_about`),
  `MeshGrid`, `SurfaceMode`, `SurfaceParamsValue`, `SurfaceSpec`, `surface_rec`.
- `source.rs` — `SourceShape`, `shape_polygon` (+ `control_segment_of_edge`, `validate_shape`),
  `normalize`, `source_size`, presets (`rectangle`, `triangle`, `smooth_ellipse`,
  `ellipse_phase_step_deg`),
  `derived_outline`, `mapping_of`, `default_display_px`, `rescale_binding`, `active_body`,
  `body_from_record` (+ `ReadBody`), `SourceError`.
- `mapping.rs` — `SurfaceMapping` (the generic usable mapping, `from_rec`), `Homography`
  (`from_quad`, `forward`, `inverse`, `jacobian`), `MappingError`.
- `mesh.rs` — `MeshMapping` (Catmull-Rom lattice warp, Newton inverse, Jacobian, fold rule),
  `coons_interior`, `sample_lattice`, `check_lattice_size`, the mesh constants; `curve` (also the
  contour grid's per-side curve).
- `contour.rs` — `ContourGrid`, `ContourDensity`, `ContourHandle` (per-handle role), `ContourLayout`
  (flat layout, `flat_point(s, t)` for rings / spokes), `layout_from_source`, `ContourMapping`
  (thin-plate-spline warp, Newton inverse, Jacobian, fold rule), the contour constants and defaults;
  its math unit tests.
- `geometry.rs` — outline rules: `validate_outline`, `point_in_polygon`, `segments_intersect`,
  `polygon_bounds`, `polygon_area`, `OutlineError`.
- `binding.rs` — `SurfaceProbe`, `BindingProbe`, `footprint_polygon`, `visible_footprint`,
  `probe_footprint`, `footprint_intersects_outline`, `resolve`, `bind`.
- `materialize.rs` — `footprint_uv`, `grid_for`, `materialize`, `flat_transform`, `placement_of`, the grid constants.
- `clip.rs` — `outline_coverage`, `OutlineCoverage`, `ClipError`.
- `doc_ops.rs` — `impl LayerDoc` for surfaces, `PlacementIntent`, `PlacementError`,
  `SurfaceEditError`, `BoundGeometry`, `LayerEditOp::surface_lifecycle`, the mode-switch defaults
  (`DEFAULT_MESH_COLS` / `DEFAULT_MESH_ROWS` / `DEFAULT_MESH_INTERIOR`).
- `tests.rs` — math, rule, doc state machine, history and persistence tests.

## Contracts and invariants
- `source::shape_polygon(points, smooth)` is the ONE rule turning a source into its polygon (a smooth
  source: per control segment a cubic Bézier with tangents `(P_{i+1} - P_{i-1}) * k(N)`, flattened
  into `SMOOTH_SAMPLES_PER_SEGMENT` samples). Validity, normalization, `uv_size`, the derived outline
  and the editors' drawing / hit test / box all go through it; the record stores only the control
  points (`smooth` omitted when false, so polygon sources serialize unchanged). The rule is linear
  in the points, so translating or scaling the control points (normalization, page-op stitch) maps
  the curve identically. A re-read smooth source's box may move by float noise; `body_from_record`
  ignores such a `uv_size` difference (relative tolerance) instead of re-placing bindings.
- `LayerDoc::set_layer_placement(page, uid, PlacementIntent)` is the ONE placement entry point of a
  raster / text layer for both tabs: it resolves the binding and materializes the geometry. It
  RECORDS NOTHING and returns the placement it replaced; the tab records
  `LayerEditOp::Geometry { before, after: node_geometry(..) }` at gesture settle (`NodeGeometry`
  carries the binding, so undo restores the binding and its materialized result together).
  `set_node_geometry` writes a `NodeGeometry` verbatim (the undo path): `NodeGeometry::new` is an
  UNBOUND value.
- Surface edits (`add_surface`, `remove_surface`, the grid writes, `set_surface_source`,
  `set_surface_source_display`, `set_surface_params`) return the ready `LayerEditOp` to record. The
  grid writes: `set_surface_grid` (any grid, either mode, any orientation: a rotation is
  `SurfaceGrid::rotated_about` + this write), `set_surface_quad` (perspective only),
  `set_surface_mesh_points` (grid mode only; full lattice), `set_surface_mode` (to the mesh samples
  the current mapping at `DEFAULT_MESH_COLS × DEFAULT_MESH_ROWS`, interior off; mesh -> perspective
  keeps the four lattice corners, contour -> perspective takes the box corners' images, both LOSSY;
  to the contour samples the current mapping at the source's contour layout, default counts),
  `set_surface_mesh_size` (resamples the current mapping, corners exact), `set_surface_mesh_interior`
  (on keeps the derived interior as the start, off re-derives it), `set_surface_contour_points`
  (contour mode only; every handle), `set_surface_contour_counts` (rebuilds the layout, resamples the
  current mapping); a write in the wrong mode is `WrongMode`, a folding grid `Mapping(Folded)`. In
  the contour mode `set_surface_source` keeps the grid on a pure box scale and otherwise rebuilds the
  layout and RESETS the bend — the one rule is the public `grid_after_source_edit` (`doc_ops.rs`,
  re-exported), which an editor's live preview calls so it shows what the release writes (page handles = the homography of the current box corners' images; the
  affine image of three of them when that quad is unusable, logged); a source that is not
  star-shaped is refused (`Mapping(NotStarShaped)`). A
  grid or source edit re-materializes every bound layer in the same mutation (a source edit first
  re-places `(u, v)` relative to the box, `source::rescale_binding`) and is refused when one would
  reach beyond the horizon; a display move touches no layer but is an undo step. The
  `SurfaceGeometry` op carries both shapes (the grid is the whole mapping but `uv_size`: mode,
  lattice size, interior flag) and the bound layers' placements on each side, so undo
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
- The dangling-binding rule has ONE owner, `doc_ops::settle_binding` (with `binding_target`), used
  by the page decode, the re-add of a deleted layer (undo) and the surface removal: a binding whose
  surface is GONE leaves the layer unbound and flat at its place (binding and materialized mesh
  dropped, `transform` kept); a binding to an INERT surface reads as unbound with the geometry kept.
  A refused surface undo step (a bound layer grew past the restored shape's
  horizon) is skipped by the history; the page's stack is kept.
- "Inert" has ONE owner: the reader's verdict `source::body_from_record` (unknown or unusable
  mapping, invalid source shape, failing derived outline), exposed as `SurfaceBody::inert_reason` /
  `active_mapping` and, for stored records, `record_is_inert`. Bindings to an inert surface read as
  unbound but are written back verbatim while that surface is kept (`persist::SurfacesEdit` keeps
  every disk binding to a surface `record_is_inert` names).
- Every doc save of a page that holds (or held) surface state carries the page's full
  `persist::SurfacesEdit` (surfaces + every node's binding) as a structural part applied last; the
  raster and text writers PRESERVE the side table and the bindings they find. Merge: the staging
  page's surfaces win (the `groups` precedent).
- Reading never fails on surfaces: an inert surface stays (round-trips verbatim) and binds nothing; a
  binding naming a missing or inert surface reads as unbound by the dangling-binding rule (logged). The materialized cache on disk
  is not recomputed on load.
- Drawing consumers never draw a surface node; `ordering::CompositeKey::Surface` exists for list
  consumers (it ranks above text at equal Z).

## Editing map
- New mapping kind (cylinder): a `SurfaceMappingRec` variant + its serde tag (`manifest.rs`), its
  math in its own file, a `SurfaceMapping` variant (every consumer already takes the generic value),
  a `SurfaceGrid` variant, and its page-op remap in `ms-page-ops` `json_remap.rs`.
- Mesh interpolation, fold rule, inverse tolerance, outline densification: `mesh.rs` constants.
- Contour layout (handle placement, centre / star rule), spline sampling budget, handle budget, fold
  rule, inverse seeds, outline densification, count ranges and defaults: `contour.rs` constants; the
  source-edit reset and the mode-switch sampling: `doc_ops.rs` (`grid_after_source_edit`,
  `reset_contour`, `contour_grid_of`, `fit_counts`).
- The inert verdict and its cost: `source::body_from_record` builds the mapping ONCE and returns it
  (`ReadBody::mapping`); `SurfaceBody::active_mapping` is one such call, and the page decode
  classifies each surface once from its read.
- Vector warping (a later phase): `SurfaceTransformKind::Vector` is stored but inert; the renderer's
  vector warp must then be fed from the surface instead of the materialized raster mesh.
- Grid density / error bound: `materialize.rs` constants.
- Binding rule: `binding.rs` (`resolve`); placement state machine: `doc_ops.rs`.
- Persisted surface state: `persist::SurfacesEdit` (`persist/structural.rs`), the doc's attach in
  `layer_doc.rs` (`attach_surfaces_edit`, `write_page_surfaces`).
