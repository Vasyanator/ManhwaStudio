# Module: crates/ms-models/src/layer_model

Unified layer model shared between the PS editor and (in later phases) the typing tab. The goal is
one notion of "layer" for both tabs: a normal raster layer and a text layer are the same node,
differing only in metadata and in which operations they permit.

## Model (design)
- **Normal (raster)** — pixels from any source (pasted, cut out of another layer, or rasterized
  text). Can be painted, deformed, cut, merged, transformed, and run through the effects render.
- **Text** — re-renderable from its text params (render type 1) and editable as text. Can be
  deformed, transformed, and run through the effects render. Cannot be painted / cut / merged
  without first rasterizing (a later text render would discard those edits).
- **Group** — a folder of layers. A PS-editor group (`GroupRec`, referenced by `LayerRec.group_uid`)
  may now mix raster AND text nodes; it is orthogonal to a text node's `layer_idx` (the typing tab's
  «Группа текста N» axis). See `tabs/ps_editor/tree.rs` for the unified panel tree that consumes it.
- **Transformation layer** (surface) — a node with a Z that renders nothing but warps the raster /
  text layers bound to it (schema v5). Owner: `surface/` (see "Transformation layers" below).

Two render types: (1) **text render** regenerates a text layer's base image from its parameters;
(2) **effects render** applies a post-effects chain over a *preserved* base image and works on any
non-group layer — so every effected layer stores its pre-effects base separately. Rasterizing a
text layer freezes its current render into a normal raster base, drops the text params, and keeps
the effects chain and deform.

Per-kind capability gating (paint / clip / merge / text-render / …) is done inline by the tabs against
`LayerKind`; the old design-only `LayerKindRec::can_*` table was removed in Phase D (never wired).

## Persistence
On disk under `{chapter}/layers/` (staged in `{chapter}_unsaved/layers/`, merged on "save to
project"):
- `layers.json` — `LayersManifest`: explicit `schema_version` (now **5**). v2 added
  `LayerRec.pinned_by_group` + `GroupRec.collapsed`; **v3 inlines the TEXT payload** onto a text
  `LayerRec` (`render_data`, the rendered-PNG name in `rendered_file`, `mask_clip`,
  `overlay_is_image`, and the reused
  `transform`/`deform` geometry), so `layers.json` is self-sufficient for text and `text_info.json`
  is read-only legacy. **v4 persists the typing tab's centering-assist state** on a TEXT `LayerRec`:
  `text_centers` (`TextCentersRec { mean, median }`, the renderer-measured centers in FINAL-IMAGE px
  of the node's `rendered_file`) and `centering_frame` (`CenteringFrameRec { cx, cy, half_w, half_h }`
  — center in PAGE px, half-extents in the frame's LOCAL rotated axes, NO rotation stored: the frame's
  angle is always the overlay's total visual angle, so duplicating it could only go stale). An
  all-`None` measurement is normalized to an ABSENT `text_centers` at both the write and the read
  boundary, so "measured nothing" and "never measured" are one on-disk state. **v5 adds
  transformation layers**: the per-page side table `surfaces` (`SurfaceRec`: uid, name, z, visible,
  outline, tagged mapping, transform kind) and `LayerRec.surface_binding` on a bound raster / text
  node, whose `transform` / `deform` hold the materialized warp. All v3/v4/v5 fields are
  serde-default, so an older file still reads cleanly; an older build ignores surfaces and bindings
  (and drops them on its next whole-file write, like every newer field).
  Per-page trees of `LayerRec` nodes ordered bottom-to-top by `z`; carries `groups`, `deform`,
  `effects`, `payload_ref` into `text_images/`; `group_uid` is populated on both raster and text nodes.
- `ps_p{page:04}_{uid}.png` — each raster layer's pre-effects base pixels.
- `ps_p{page:04}_{uid}_text.png` — a TEXT node's rendered image (the displayed text render). Written
  by the doc text flush only when the in-memory render is dirty or the file is missing (an unchanged
  text PNG is never re-encoded, mirroring the raster `pixels_dirty` rule).

### Text geometry encoding
A TEXT node reuses the canonical `transform`/`deform` fields (rotation in **radians**, same as a
raster), NOT the legacy `text_info.json` degree encoding. The inline v3 payload needs no conversion.
The PS-owned `layer_idx` (text-group axis), carried on the doc node, plus pin/z/group fields are
preserved across a doc flush.

### `text_payload` is the SINGLE text-geometry codec (read + write)
All overlay-geometry decode/encode for BOTH tabs and the doc lives in `text_payload`, so an old chapter
resolves identically everywhere (a critical fix: the doc, now the authoritative text writer, would
otherwise snap legacy text to page-center and bake that into the inline payload, losing the original
geometry permanently).
- READ — `decode_overlay_placement(obj, page_size)` covers the full legacy per-entry vocabulary:
  position `img_x_px`/`img_y_px` (page px) → `img_u`/`img_v` or bare `u`/`v` (center-anchor normalized,
  page-relative) → page center; rotation `rotation_deg` or its `angle` alias (deg→rad); scale `scale`
  or its `user_scale` alias; deform `deform_mesh` (`points_px` or legacy `points_uv`) or a `transform_uv`
  quad expanded to a `geometry::DEFORM_EDIT_GRID` (13×13) projective mesh (`geometry::projective_mesh_points`). A stored `deform_mesh` decodes at its own density. `decode_deform_mesh` is the single mesh parser.
- CROSS-ENTRY migration — `migrate_overlay_entries` normalizes the oldest families (absolute ribbon
  `x`/`y`+`region_w`/`region_h` via `project::LegacyRibbonGeometry`, and the two top-left-anchored
  `u`/`v` generations) to modern `img_u`/`img_v` BEFORE per-entry decode. Both the typing
  loader and the doc loader run it. **Bare `u`/`v` is a CENTRE by default** and is copied verbatim;
  `legacy_uv_anchor` returns which of the three `LegacyUvAnchor` conventions an entry uses (`W` = page
  width px, `us` = `user_scale`, PNG aspect for the height):
  - `TkinterScaledTopLeft` (`region_w`/`region_h`, or `page` with none of `text`/`style`/`user_scale`):
    `u`/`v` is the corner of the SCALED box — shift by half `w_frac * W * us`;
  - `QtUnscaledTopLeft` (`text`, no top-level `align`, no nested `style`): every surviving Qt overlay
    item pins the transform origin to the box centre (`old_or_test/text_tab_old/text_overlay_item.py:118`,
    `old_or_test/2.X/ui_new/tabs/text_tab/text_overlay_item.py:222`), so scaling is centre-preserving and
    `u`/`v` is the corner of the UNSCALED box — shift by half `w_frac * W`, with `us` NOT entering the
    position;
  - `Centre` (top-level `align`, or a nested `style`, or nothing recognizable): copied verbatim.
  The `region_*` markers are tested first, so a Tkinter entry that also carries `text` cannot fall into
  the Qt clause. Treating every `u`/`v` entry as a top-left anchor displaced the whole Qt-2.X legacy
  majority down-right by half its own footprint; treating both top-left generations alike mis-shifts
  each by a `user_scale` factor.
  For the two top-left generations ONLY, the migration also normalizes the displayed SIZE: both drew
  the strip at `w_frac * W * us` while the modern decoder sizes an overlay from its PNG's own pixels
  times the placement scale, and the two have drifted (median 14 px, up to ~6 %). So when `w_frac` and
  the PNG size are known it writes an explicit `scale = w_frac * W * us / png_w`, which the per-entry
  decoder prefers over the `user_scale` alias. Centre families are left alone.
  The `png_size` callback the caller supplies is used only in the top-left cases and returns
  `(0.0, 0.0)` for a missing PNG. The half-shift then degrades in steps: `w_frac` alone still fixes the
  HORIZONTAL half (`w_frac * W * us / 2`), so that part is applied; only the vertical half, which needs
  the PNG aspect, drops to 0, and no `scale` is injected (it divides by `png_w`). With no usable
  `w_frac` either, there is no shift at all. A separate guard covers an entry whose page index is
  ABSENT from the page-size map: `[1, 1]` is then a placeholder, not a page, so a top-left `u`/`v` is
  copied verbatim instead of being shifted by a meaningless extent (the ribbon and centre paths are
  unaffected). All three callers must resolve the PNG by `Path::file_name()`, since overlay PNGs sit
  flat in the text dirs while a legacy `file` may carry a directory prefix.
  The absolute-ribbon family recovers a CHAPTER-WIDE scale from every page's aspect ratio, so it
  requires the FULL chapter page-size map — passing only the loaded page's size makes other pages
  default to a square aspect and corrupts the solve (and, because any doc edit flushes the page's text
  inline and then ignores `text_info.json`, that corruption is permanent).
- WRITE — `encode_transform_fields` (center→img_x/y, rad→`rotation_deg`) and `encode_deform_mesh`
  (`DeformRec`→`deform_mesh`) are the single serialization point for the disk vocabulary; the typing
  tab's `build_storage_overlay_entry` calls them (no hand-rolled deg/mesh serialization remains).
`ensure_page_loaded(page_idx, primary, fallback, legacy_text_dir, page_sizes)` takes the FULL chapter
page-size map `&HashMap<usize,[usize;2]>` (the loaded page's size is `page_sizes[page_idx]`; the whole
map feeds the ribbon solve). Callers build it: typing from its memoized page-image-dimension cache
(`page_sizes_map`), PS from `project.pages` image dimensions (memoized, the loaded page seeded from the
stack size).

### Lock-free decode split (off-thread page load)
`ensure_page_loaded` is a thin composition of two parts so the page-switch PNG decode can run off the
GUI thread WITHOUT holding the shared doc lock across a multi-MB decode:
- `decode_page_payload(page_idx, primary, fallback, legacy_text_dir, page_sizes) -> Result<DecodedPagePayload, String>`
  — a PURE associated fn (no `&mut self`). It does ALL the disk I/O + PNG decode + legacy migration and
  returns the OWNED `DecodedPagePayload` (the page's raster + text `LayerNode`s, already z-sorted and
  re-ranked, plus the raster groups). It still REQUIRES the FULL chapter `page_sizes` map (the
  absolute-ribbon legacy migration recovers a chapter-wide scale from every page's aspect — a partial
  map corrupts geometry). `DecodedPagePayload`/`LayerNode`/`ColorImage`/`Value` are `Send`, so the
  payload can be built on a worker thread.
  - `legacy_text_dir: Option<&Path>` is the un-migrated legacy `text_images/` dir, appended as the LAST
    text source after `primary`/`fallback` (so a migrated `layers/text_info.json` still wins), or `None`
    once the chapter is migrated. It feeds BOTH the `text_info.json` read and the overlay-PNG lookups, so
    a never-migrated legacy chapter's text becomes visible in the shared doc (hence the PS editor, whose
    only text source is the doc). A uid-less legacy entry gets a DETERMINISTIC uid via
    `text_payload::stable_overlay_uid` (UUIDv5 of the PNG file name), matching the typing loader so the
    same overlay never double-renders. GATE (both tabs): the legacy dir is threaded ONLY when
    `migrate::manifest_has_inline_text(committed_layers_dir)` is false, computed once per chapter and
    cached (typing: `doc_legacy_text_dir` set in `render_jobs::ensure_loader_started`; PS:
    `doc_legacy_text_dir_cache` in `request_page`) — a migrated chapter passes `None` so a stale
    `text_images/text_info.json` can never resurrect a deleted overlay.
- `insert_decoded_page(&mut self, page_idx, payload)` — takes the doc lock only to MOVE the payload into
  `self.pages` (no I/O). Memoized: an already-resident page discards the incoming payload (live in-memory
  edits are never clobbered) and does NOT bump; a real insert bumps the page (its `page_revision` and
  the document `version`).
- Change tracking: every mutator records its page through the private `bump_page(page)` (advances
  `version`, stamps `page_revisions[page]` with it); there is no page-less bump. Callers that edit
  through `node_mut` call `mark_page_changed(page)`. Persistence bookkeeping (`pixels_dirty`, save
  epochs, acks) never bumps. Contract and the property test guarding it
  (`page_revision_tracks_every_content_change`, exhaustive field fingerprint — a new node / group field
  fails to compile there until classified): see `../MODULE_README.md` "Model revisions".
`ensure_page_loaded` = `decode_page_payload` + `insert_decoded_page` (unchanged behavior for the
synchronous callers and all tests). The PS page loader (`ps_editor/page_loader.rs`) calls
`decode_page_payload` lock-free on its worker and `poll_loader` calls `insert_decoded_page` under a brief
lock — so no doc lock is ever held across a decode.

Loads read the unsaved dir first, falling back to the main dir, for both the manifest and each PNG
(mirroring `text_images/`). Unmaterializable nodes (text/group) and missing/size-mismatched PNGs
are skipped with a warning rather than failing the load.

## Format compatibility (forward-only)
All `layers.json` reads go through `compat::read_manifest`, the **single** home for old-format
handling, so the rest of the code only ever sees a canonical, current-version `LayersManifest`.
A read parses the file as untyped JSON, inspects `schema_version` (absent ⇒ v1), and either reads
best-effort + warns (file is *newer* than supported) or runs the forward migration chain
`migrate_value` (file is *older*) and **re-stamps** it to the current version. Re-stamping matters:
a forward-only write then records the current version, instead of silently re-emitting the old one.
Compat is the only reader of retired/renamed fields — the canonical structs in `manifest.rs` carry
no compat-only concerns, so migrating a legacy field can never corrupt a current parameter. Adding a
version: bump `LAYERS_SCHEMA_VERSION`, add a `migrate_vN_to_vN1` step, chain it, then drop the
now-retired `#[serde(default)]` from the canonical struct (the migration is its only reader).

## Document ownership (`ms-docstore`)
`layers.json` is an owned document of `ms-docstore` (`DocKind::Layers`): `compat::read_manifest`
reads it with `ms_docstore::read_value` (unlocked), and `persist::write_manifest` replaces it whole
with `ms_docstore::write` (atomic temp+rename on native; pretty, struct field order, no trailing
newline — byte-identical to the historical writer; the parent dir must already exist). The manifest
may be `layers.json` or `layers.db`: an existing one keeps its format, and a NEW one (either tree)
is created in the chapter's format — `write_manifest` names it through
`ms_page_ops::chapter_docs::chapter_doc_for_write` (docstore rule B.3). The save-to-project merge
(`merge_unsaved_layers_into_committed`) therefore reads staging in its format and writes committed
in committed's format; it never copies files. Never open `layers.json` with `std::fs`/the storage
seam directly. `MANIFEST_LOCK` still wraps every multi-step
per-page RMW; the document lock is taken inside `write_manifest`, so the fixed order is
**`MANIFEST_LOCK` → document lock** — never the reverse.

**One transaction, many pages (`persist::ManifestTxn`).** Every docstore write is a durable commit
(~100-170 ms of fsyncs on an HDD for a `.db`), so the page writers are expressed as operations on a
`ManifestTxn`: `begin` takes `MANIFEST_LOCK` and reads the manifest once; `save_page_rasters` /
`write_page_text_payload` / `update_raster_effects` edit the in-memory manifest (each atomic: an `Err`
restores its page from a checkpoint); `commit` writes ONCE (skipped when nothing changed). The free
functions of the same names are one-operation transactions. The STRUCTURAL ops `save_page_band_order` /
`save_page_grouping` are transaction operations too (no PNG IO); with a committed `fallback_dir` they seed a
committed-only page (undoing the seed when the edit changes nothing), while the free functions pass none
and keep the historical "page absent ⇒ no-op, page present ⇒ rewrite" bytes. File ordering invariant: a PNG is written
BEFORE any manifest names it (during the operation), and a file that became unreferenced (raster orphan
prune, a replaced `_fx` render) is deleted only AFTER the commit, keeping every file the committed page
still references (so a page's live `_text.png` renders survive a raster save). A failed commit deletes
nothing. Durability: `write_manifest` asks `ms_page_ops::chapter_docs::chapter_doc_durability` — a
`{chapter}_unsaved` staging manifest is not fsynced (JSON; `.db` ignores durability), a committed one
keeps `Contents`.

## Composite order, visibility and group fold (one owner)
`ordering.rs` is the ONE owner of how a page's layers are composited: bottom-to-top order,
item visibility and the PS unified-group fold. Consumers: the typing canvas draw and hit-test, the
typing CPU flatten / export, and the PS editor GPU composite. Each builds `CompositeItem`s from its
own runtime and draws the returned `CompositeStep`s; none re-implements a band-Z lookup or a sort.
- Bands: `doc_page_bands(&DocPage)` for resident pages, `page_bands(&PageLayers)` for disk paths.
  A transformation layer is a band too (`Band::Surface`, `BandRef::Surface` in a band order).
- `band_z` — uid-first: raster by uid; text by `PinnedText` uid, else `TextGroup` `layer_idx`;
  no band ⇒ `bands.len()` (top of stack).
- `composite_plan` — omits an item that is not visible, sits in a hidden group, or whose
  effective opacity (item × group, each clamped to [0, 1]) is `<= 0` or NaN; an unknown group
  folds as visible / 1.0; group nesting (`parent_uid`) is not folded. Order is a stable sort on
  `composite_rank(z, kind)` (Raster below Text below Surface at equal Z; only list consumers build
  a `Surface` item, drawing consumers never do), so equal ranks keep INPUT order:
  rasters in stack order, texts in creation order (newest on top). No page-Y tie-break.
- Base layers (source page, clean) are not items: every consumer draws them first.

## Effective geometry (one owner)
`geometry.rs` owns how a layer's canonical `TransformRec` + optional `DeformRec` become page-space
geometry:
- the affine footprint quad (`affine_footprint_quad`, row-major TL, TR, BL, BR; centre-anchored,
  `scale`, then `rotation` in radians about the centre, an exactly-zero rotation not applied) and the
  same quad in page UV (`footprint_quad_uv`, clockwise, clamped to the caller's out-of-page allowance);
- the homography of a quad (`projective_quad_point`, bilinear fallback `bilinear_quad_point`) and its
  expansion into a grid (`projective_mesh_points`). The DEFAULT mesh of an un-deformed text overlay is
  `projective_mesh_points(footprint_quad_uv(..))`; a legacy `transform_uv` quad expands the same way;
- the effective mesh a renderer draws (`effective_mesh`: the stored deform verbatim, never resampled or
  clamped, else the 2×2 affine quad), THE bilinear mesh sampler (`MeshGrid::sample`,
  `sample_mesh_page_px`) and `mesh_bounds`.

Pure: no egui, no I/O, and no policy. Callers pass their policy in as values or apply it around the
call: the typing tab's centre clamp, scale floor (0.01) and sub-EPSILON angle skip (on the
`TransformRec` it builds), its out-of-page UV allowance, the edit-grid density, its page clamp of mesh
points; the PS editor's AABB hit outline for a deformed text layer; the space a sample lives in (the
typing mask clip and the vector-warp lattice sample their own points directly). The float evaluation
order is the persisted / exported default overlay mesh's and is pinned bit-exactly here and next to
each caller (`mesh_geometry.rs`, `mask.rs`, `text_payload.rs` tests); change it only with those pins.

The two shared policy VALUES are defined here once, so the typing tab and the legacy codec cannot
drift: `DEFORM_EDIT_GRID` (13×13, the density a mesh is created and edited at) and
`MAX_OUT_OF_BOUNDS_UV` (0.90, the out-of-page slack in page UV). Density is an EDIT-mode property: a
stored mesh of any valid density (`cols, rows >= 2`) is drawn, sampled and exported as stored; only
entering a layer's own transform mode resamples it to the edit grid.

Two pieces of layer geometry deliberately stay with their tab and are NOT second owners:
- the typing overlay quad drawn on the canvas (`mesh_geometry::default_overlay_quad_scene` and what is
  built from it): display math in SCENE space (zoom inside the arithmetic) for the frame being drawn;
- the PS editor's `PsTextLayer::world_corners`: the clockwise outline its own hit-tests and affine
  draw use, in the PS camera's types.
Both describe the same footprint as `affine_footprint_quad` within float rounding.

## Transformation layers (one owner: `surface/`)
A surface is an in-memory node (`NodeKind::Surface`) and an on-disk side table (`PageLayers.surfaces`).
A surface is a GRID (mapping quad) plus a flat SOURCE polygon whose box maps onto it (`uv_size` = the
box size); its page outline is derived from them. `LayerDoc::set_layer_placement` is the one placement entry point of a raster / text layer: it binds
by intersection (nearest Z, tie -> above; never a layer with its own mesh), stores the flat
placement in `surface_binding` and MATERIALIZES the warp into the node's `transform` / `deform`, so
every renderer and page op stays surface-agnostic. Surface edits re-materialize bound layers;
deleting a surface unbinds them. The doc records nothing: tabs record the `Geometry` op /
the op a surface edit returns. Persistence: every doc save of a page with surface state carries its
`persist::SurfacesEdit` (structural part, applied last); the raster / text writers preserve surfaces
and bindings. An unknown mapping kind is kept verbatim (inert surface); a dangling binding reads as
unbound. Contracts: `surface/MODULE_README.md`.

## Undo history (one per chapter)
`history/` (held by `LayerDoc`) is the ONE undo/redo history of layer edits for every tab: per
chapter, survives page switches, pruned per page by `evict_page`. Tabs record after their live doc
mutation (`record_edit`) and call `undo` / `redo`, which change the doc and persist the page
themselves; tabs only re-project from the page revision. Placement write-back rule: a tab's runtime
writes placement into the doc only while its projection of that page is current (its projected
revision equals `page_revision(page)`); otherwise the doc wins and the runtime re-projects first.
Contracts: `history/MODULE_README.md`.

## Files
- `manifest.rs` — serde schema (`LayersManifest`, `PageLayers`, `LayerRec`, `LayerKindRec`,
  `TransformRec`, `DeformRec`, `TextCentersRec`, `CenteringFrameRec`, `GroupRec`, `PayloadRef`, and
  the v5 `SurfaceRec`, `SurfaceBindingRec`, `SurfaceMappingRec` / `HomographyRec` / `MeshRec`,
  `SurfaceTransformKind` with their verbatim-unknown serde).
- `compat.rs` — isolated backwards-compatibility: `read_manifest` (raw JSON → version-migrated
  canonical manifest) and the `migrate_value` forward-migration chain. `persist::read_manifest`
  delegates here.
- `ordering.rs` — `Band`, `page_bands`, `doc_page_bands` and the composite owner (`band_z`,
  `composite_rank`, `composite_plan`; see the section above). GUI-free, no I/O.
- `history/` — the chapter's layer undo/redo history: ops (`LayerEditOp`), their apply, the
  `LayerDoc` undo / redo driver and the page persistence of a step (see "Undo history").
- `surface/` — transformation layers: mapping, binding rule, materialization, outline clip and the
  `LayerDoc` surface operations (see "Transformation layers").
- `geometry.rs` — the one owner of a layer's effective geometry: footprint quad (page px / UV),
  quad homography (`QuadHomography`, also under the surface mapping) and its mesh expansion, effective mesh, the bilinear mesh sampler, mesh bounds, the
  shared `DEFORM_EDIT_GRID` / `MAX_OUT_OF_BOUNDS_UV` values (see "Effective geometry"). GUI-free, no
  I/O, no policy.
- `migrate.rs` — eager one-shot chapter migration (`chapter_needs_migration` / `migrate_chapter_to_v3`)
  that converts a legacy `text_info.json` chapter to v3 inline on disk, renaming overlay PNGs (pixels
  preserved) and `.bak`-ing `text_info.json` last. Triggered in the background on chapter open (see the
  Eager migration section). Pure file/manifest ops — no UI/render deps.
- `persist/` — save/load for both node kinds, with a process-wide `MANIFEST_LOCK` so the two
  writers never corrupt the shared `layers.json`. A directory module whose public items are all
  re-exported from `persist/mod.rs`, so callers name them `persist::X`; to change:
  - the file-name scheme, manifest read / write, the per-page staging -> committed read
    (`read_page_with_fallback`), `MANIFEST_LOCK` (private, lock order documented there) or the
    `ManifestTxn` transaction itself (checkpoint, rollback, "unchanged" snapshot, deferred cleanup,
    commit) -> `mod.rs`;
  - raster save / load / add / geometry / effects and orphan-PNG pruning -> `rasters.rs`;
  - the text payload writer / loader and rendered-text PNGs -> `text.rs`;
  - band order, grouping, the page's surfaces + bindings (`SurfacesEdit`) and staging seeding
    (`ensure_page_staged`) -> `structural.rs`;
  - the save-to-project layers merge -> `merge.rs`; PNG read / write -> `png.rs`; tests -> `tests.rs`.
  Behaviour by node kind:
  - Raster nodes + groups (PS editor): `save_page_rasters` / `load_page_rasters`, PNG IO, orphan
    pruning. Preserves existing text nodes on rewrite. The PS editor is authoritative only over the
    rasters it actually loaded into its stack: a manifest raster whose uid is **not** in the saved
    `layers` is preserved verbatim (effects + PNGs) — it belongs to another tab (e.g. the typing tab
    added/effected it while the PS stack was stale or never loaded it). Only uids passed in
    `removed_uids` (rasters the PS editor explicitly deleted/merged-away this session) are dropped and
    pruned. This is what stops a "save to project" whole-page flush from wiping the typing tab's
    rasters and their non-destructive effects.
    STAGING SEED + KEEP-PRESENT (same rule as the text writer): `ManifestTxn::save_page_rasters(..,
    fallback_dir)` (used by the saver and `LayerDoc::flush_page*`) first seeds a page staging has no
    record of from the committed manifest, so committed text / unowned rasters are carried and a
    committed deletion is expressible; an emptied page that existed (staged or committed) stays
    PRESENT-but-EMPTY — the explicit "empty" override of committed for loader and merge. Absent keeps
    meaning "fall back to committed", which is why removing an emptied page resurrected deleted rasters
    (and a staged text tombstone's committed text). A seeded page the write leaves unchanged (tree
    compared order-insensitively, no PNG written) is elided. The free `save_page_rasters` has no
    committed dir and never seeds (callers with a staging dir should use the transaction form).
  - Targeted single-raster ops (both tabs, e.g. the typing tab adding/moving/effecting an external
    image as a raster without rewriting the whole page): `add_page_raster` (append one node + PNG on
    top; the node is described by `PageRasterSpec`), `update_raster_geometry` (transform + deform mesh together, no PNG — the ONE targeted
    geometry writer, used by the typing raster perspective transform mode; `deform` is written
    verbatim, so `None` CLEARS an existing mesh and a transform-only edit must pass the node's current
    mesh), and `update_raster_effects`
    (non-destructive: sets the `effects` chain + writes/clears the `rendered_file` PNG, leaving
    `base_file` intact so effects are reversible across restarts). All preserve every other node/group.
    A raster's `mask_clip` flag (typing tab; **rasters default OFF**) round-trips through `LayerRec.mask_clip`
    and `RasterLayerOut`/`RasterLayerIn`; `save_page_rasters` PRESERVES an existing on-disk `mask_clip`
    when the writer passes `None` (e.g. the PS editor, which has no mask-clip), so it is never clobbered.
    `LayerDoc::flush_page_dropping_raster` (sync) / `enqueue_page_save_dropping_raster` (queued) save the
    page DROPPING a removed raster uid (so a deleted raster does not resurrect — `save_page_rasters`
    otherwise preserves an unowned manifest raster). `base_file_name(page, uid)` is public so a tab
    building a doc raster node names its PNG exactly as the writers do.
  - Save-to-project layers merge: `merge_unsaved_layers_into_committed(committed_dir, unsaved_dir,
    owned_text_pages)` merges the unsaved staging `layers.json` INTO the committed one PER PAGE, and
    `ms_project::save_merge::merge_unsaved_into_project` calls it (the binary injects it as the
    `merge_layers` closure) instead of a file-level overwrite of `layers.json`.
    OWNERSHIP, two axes: (1) a committed-only page (absent from unsaved) is PRESERVED entirely (**ВВД/13
    truncation fix** — the doc session's unsaved manifest only holds the pages the user visited, while
    the committed manifest may carry MORE pages e.g. all of them written by the eager migration; a blind
    overwrite DROPPED the committed-only pages). (2) For a page in BOTH, rasters/groups take the unsaved
    version, but TEXT takes the unsaved version ONLY when the page is in `owned_text_pages` (the doc
    LOADED its text this session, so the unsaved text incl. DELETIONS is authoritative); otherwise the
    committed TEXT nodes + text-group bands are PRESERVED. **Symmetric text-drop fix**: a PS raster-only
    edit (band reorder / grouping / raster delete) on a page whose text was never loaded writes a
    text-less staging page — without the ownership guard the whole-page replace would DROP the committed
    text; a naive "preserve absent text" would RESURRECT a legitimately-deleted text. The owned set
    comes from `TypingTabState::flush_text_layers`, which now flushes text for EVERY doc-resident page
    (`LayerDoc::resident_pages`) — so every owned page's EFFECTIVE text (staging page, else committed
  page) equals the doc's; the saver may elide an owned page's write when it would not change that
  effective page (see the saver below), which leaves the merge result identical — then subtracts pages
    whose latest TEXT saver write FAILED at the merge barrier, so committed text is preserved fail-safe
    without coupling text ownership to raster/effects outcomes.
  - **Non-destructive raster effects model**: a raster keeps `base_file` (original), an `effects`
    chain, and a cached `rendered_file` (the post-effects PNG). `load_page_rasters` returns the
    DISPLAY image (`rendered_file` when effects present, else base) plus the `base_file` name + chain.
    `save_page_rasters` takes a `pixels_dirty` flag per `RasterLayerOut`: a non-dirty raster preserves
    its base PNG + `rendered_file` + `effects` (so a PS whole-page save never wipes another tab's
    effects); a dirty one (PS paint/cut/merge/bake) rewrites the base and drops the chain (bakes it in).
    `RasterLayerOut.image` is `Option`: pixels are load-bearing only for a dirty or not-yet-recorded
    raster, and such a raster WITHOUT pixels fails that page's raster write (the txn guard rolls it back).
  - Text nodes (single writer, schema v3): `write_page_text_payload(layers_dir, fallback_dir, page_idx,
    &[TextPayloadOut])` writes each text node's FULL payload (`render_data` + canonical
    `transform`/`deform` + the rendered PNG name in `rendered_file` + `mask_clip` + the optional
    `overlay_is_image` marker) inline into
    `layers.json`, so the file is self-sufficient for text. Kind-filtered preservation (rasters + PS
    groups + rebuilt text-group bands survive), and it carries each existing node's `layer_idx` +
    PS-owned pin/z/group fields. WRITE-keep-present invariant: a page that already EXISTED (in this
    manifest OR in the committed `fallback_dir`) and is emptied to nothing stays PRESENT-but-EMPTY rather
    than being removed — so a last-text deletion survives the load (per-page primary-else-committed
    fallback sees the empty primary page, no resurrection) and the owned-page merge (present in unsaved →
    whole-page text replace). Only a page that never existed ANYWHERE is omitted. `fallback_dir = None`
    for callers with no committed dir (e.g. migration, which never writes empty payloads). FULLY-MANUAL
    TEXT Z: `write_page_text_payload` now ALWAYS emits text `pinned`-with-explicit-Z and NEVER creates a
    `TextGroup` band (`rebuild_text_groups` retired; legacy groups are dropped on write, their members
    already flattened to per-text bands on read by `layer_doc::ensure_page_loaded`). `merge_preserved_text_fields`
    carries the PS-owned `group_uid` across a typing-side rewrite (the incoming `pinned_by_group` is
    written as given: the doc node owns it, see "PS text pin meta" below), and preserves the
    explicit `z` ONLY from an already-pinned disk node (a PS/typing reorder authority) so a legacy
    unpinned node never clobbers the doc's freshly-flattened per-text Z — that is what makes the per-text
    reorder survive a later text flush and keeps existing chapters' visual order on first save. The reference-only writers
    (`save_page_text_nodes` / `replace_all_text_nodes`) were removed in Phase D; this is the only text
    writer. `load_page_text_nodes` returns
    an optional `TextNodeIn.inline` (`TextInlineIn`) when the node carries inline `render_data`; the
    doc load uses it to build a text node without `text_info.json`. `write_text_image` writes the
    rendered text PNG; `text_image_file_name` is its uid-keyed name. The doc's `flush_page` (whole
    page) and `flush_page_text` (text only, leaving rasters on disk untouched) drive this for every
    `NodeBody::Text`. The doc node carries `text_layer_idx` (the «Группа текста N» axis), authoritative
    so a flush persists it for NEW overlays too. It also carries the two centering-assist values,
    PERSISTED since v4:
    - `extra_centers` (`RenderedTextExtraInfo`, the mean/median centers) — written only by
      `set_text_render`, in the SAME mutation as the pixels, and projected back onto the typing
      runtime by `sync_from_doc`. That single-mutation rule is the invariant that makes persisting
      it safe: the stored centers ALWAYS describe the stored `rendered_file`. It lives on the node
      rather than on the typing runtime because every render routes through the doc and re-projects
      on the same call stack, so a runtime-only copy would be wiped by the projection that follows
      the render. Converted to/from `manifest::TextCentersRec` inside `layer_doc.rs`
      (`text_centers_rec_from` / `extra_centers_from_rec`) — `ms-text-render` has no serde
      dependency and must not gain one.
    - `centering_frame` (`Option<CenteringFrameRec>`, the guide rectangle) — OWNERSHIP is the other
      way round: the typing runtime is the LIVE owner and this is the durable copy. The typing tab
      pushes it here from its placement sync (never per frame), and `sync_from_doc` only SEEDS a
      runtime whose frame is still `None` — a drag in progress must win. Unlike the centers it is
      NOT tied to the pixels: it is an anchor the user placed and survives every re-render.
  - Unified grouping (PS editor): `save_page_grouping(GroupingEdit)` — one locked manifest RMW (no PNG
    IO) that creates/removes `GroupRec`s, sets `group_uid` on raster + text nodes, toggles collapse /
    group visibility/opacity, applies a complete band `order` (reusing `apply_band_order`), records
    group-owned pins (`pinned_by_group`), and prunes emptied text-group bands. A text put into a PS
    group is auto-pinned so it owns a `Band::PinnedText` Z and can sit anywhere in the group's
    contiguous run. A doc-wired caller enqueues it (`LayerDoc::enqueue_page_grouping` /
    `enqueue_page_band_order`) as a saver `StructuralEdit`, which runs after every earlier raster/text
    part of the page, so a freshly added raster already has its node for the edit to land on.
  - PS text pin meta: a TEXT `LayerNode` carries `text_pinned` / `text_pinned_by_group` (always `false`
    on rasters), decoded from the node's record (a legacy `text_info.json` overlay takes them from its
    v2 node when it has one, else `false`), edited by `LayerDoc::set_text_pin_meta` alongside each PS
    band / grouping / pin edit, and `text_pinned_by_group` is written by the text flush. The PS editor
    reads its pin state from the doc, never from disk after the page load. `text_pinned` is not
    written: the text writer always emits `pinned = true`.
  - PS group composite meta: `DocPage::groups` is the ONE in-session source of a group's visibility /
    opacity for every composite consumer (typing canvas + export via `groups_by_page`, PS via
    `sync_view_from_doc`). `LayerDoc::set_group_meta` edits it (page bump on change; non-finite
    opacity refused; `collapsed` untouched), and the page's next doc save writes it through
    `save_page_rasters`' `groups` argument — no dedicated job, format unchanged. `collapsed` is panel-only
    PS view state with the same single owner (`LayerDoc::set_group_collapsed`, same persistence).
- `layer_doc.rs` — `LayerDoc`, the shared in-memory per-page layer document (load, in-memory edits,
  sync flush and the async saver funnel; see the sections above), plus the undo history field and the
  single-bump primitives its ops use (`set_node_geometry`, `node_snapshot`, `z_order_snapshot`,
  `restore_z_order`). Its unit tests live in the child
  file `layer_doc/tests.rs` (the directory holds only that test module, so it has no readme of its own).
- `effects.rs` — the "render type 2" seam: `apply_effects_to_color_image(&ColorImage, effects_json)`
  bridges egui `ColorImage` to the typing tab's pure `apply_effects_to_image`. Straight alpha both
  ways; effects may enlarge the canvas (shadow/glow), so center-placed callers must recenter.
- `saver.rs` — OFF-THREAD coalescing persistence for the doc. `LayerSaver` owns a worker thread
  (`recv` + `try_recv` drain) that BUCKETS jobs per
  `page_idx`, keeping the LATEST data PER KIND (text / per-uid effects) — so a Full + a
  TextOnly job for the same page MERGE without dropping either kind. The raster half merges
  LOSSLESSLY (`merge_raster_parts`): `removed_uids` is the union minus uids the newer job carries, and
  an earlier DIRTY layer keeps its dirty flag + pixels over a newer clean one, so one coalesced write
  equals the jobs written in sequence. The doc's builder carries raster pixels only when
  `pixels_dirty` (bounds a queued job's memory); the sync flush and the PS persist always carry them. A `PageSaveJob` carries OWNED data
  (`OwnedRasterLayer` / `OwnedTextNode` mirror the `persist::RasterLayerOut` / `TextPayloadOut` inputs
  but own their `ColorImage`s; `EffectsSaveItem` mirrors `persist::update_raster_effects`), so the
  worker holds no doc lock. **One manifest commit per drain pass**: the pass's jobs are grouped by
  `layers_dir`; per group, each job's text PNGs are encoded first (outside the lock; a failure fails
  only that page's text), then ONE `ManifestTxn` applies every job in the EXACT `save_page_rasters` →
  `write_page_text_payload` → `update_raster_effects` order of `LayerDoc::flush_page` (a failing or
  panicking job is rolled back and fails alone), then ONE commit. A failed commit reports EVERY job of
  the pass failed for every kind it carried. A text write whose page would come out identical to the
  page effective on disk (staging page, else the committed page it would be seeded from), and that
  wrote no text PNG, is ELIDED — an unchanged save stages nothing; loader and merge resolve pages per
  page, so they see the same page either way.
  - The `effects` half is a TARGETED per-raster effects-only update (`Vec<EffectsSaveItem>`, latest
    wins per uid on coalesce). It never rewrites the page raster set and is the ONLY path that can
    express the CLEAR case (empty chain + `display_image: None`) — the whole-page raster reconcile loop
    skips empty chains. The PS/typing effects polls route through it via
    `LayerDoc::enqueue_raster_effects`, which owns one exception: for a resident raster BOUND to a
    transformation layer the job also carries the page's raster part (and surfaces edit), because
    `set_effects` re-materializes its cached `transform` / `deform` when the drawn size changes and
    the effects writer never writes geometry (no saver: `flush_page` after the effects write).
  - The `structural` half (`Vec<StructuralEdit>`: `BandOrder` / `Grouping` / `Surfaces`, the last a
    full page state the doc attaches to its own page jobs of a page with surface state) is APPENDED on coalesce
    (edits compose, so none is dropped) and applied LAST in the pass's per-job order rasters → text →
    effects → structural, as its own rollback unit, inside the transaction and WITHOUT taking the doc
    lock (lock order stays `MANIFEST_LOCK` → document lock). It is acknowledged as its own
    `SaveKind::Structural` epoch: a raster ack clears the page's raster `pixels_dirty`, which a
    pixel-less structural job must never do. `LayerDoc::enqueue_page_band_order` /
    `enqueue_page_grouping` enqueue it (sync free-fn fallback without a saver);
    `enqueue_page_save_dropping_raster` is the queued raster delete (its `removed_uids` survive
    coalescing).
  - Raster merge keeps a layer the EARLIER job carried that the newer job neither carries nor removes
    (placed before the newer job's layers, matching the writer's preserved-first tree order and its
    new-raster Z order), so a coalesced write is byte-identical to the sequential writes.
  - `Barrier` (via `barrier_blocking`) waits until all prior jobs complete and returns a snapshot of
    pages whose latest TEXT write FAILED; `Shutdown { discard: false }` drains then stops,
    `Shutdown { discard: true }` (`LayerSaver::shutdown_discarding`) drops the queued jobs unwritten. `LayerSaverHandle` is a cheap-clone
    `Sender` wrapper for a merge worker / app-close drain.
  - AUTOSAVE HOLD: `LayerSaver::new(Some(gate))` keeps the bucket across drains (FIFO + coalescing
    unchanged) and writes it only when the `AutosaveGate` epoch — polled BEFORE each drain — moves;
    `Barrier` / `Shutdown { discard: false }` always force it out, discard drops it. While holding, the
    wait is `recv_timeout(min(gate.wait_deadline(), 1 s))`. Every async funnel of the doc (and the PS
    raw-handle page save via `LayerDoc::note_autosave_action`) reports ONE action AFTER its send;
    `bump_dirty_epoch` never does. `None` = write after every drain.
  WIRING: the doc enables the saver via `enable_background_saver(gate)` (called ONCE in `studio.rs` on the
  shared doc at startup) and feeds it through `enqueue_page_save` / `enqueue_page_text_save` /
  `enqueue_raster_effects` (sync-flush fallback when no saver is enabled). A caller saving MANY pages
  at once uses `enqueue_pages_text_save`, which sends them as ONE `SaverMsg::Jobs` message: separate
  sends with work in between can wake the worker into one pass (one commit) per page, a batch cannot. PS per-edit/raster flushes
  and typing text flushes ENQUEUE. Dirty flags clear only after the frame-loop poll consumes a
  successful acknowledgement whose per-kind epoch still matches the latest edit/enqueue; failed or
  stale completions leave that kind dirty for retry, and a FAILED current raster ack re-dirties every
  resident raster of the page (so the retry carries pixels). A current SUCCESSFUL ack retires its epoch
  even for a non-resident page (a disk-targeted structural / effects save must not read as pending forever). `LayerDoc::has_pending_saves` is the
  doc-wide "an unacknowledged save exists" signal. The save-to-project merge worker and the eframe `on_exit` /
  exit-cleanup paths `barrier_blocking` (and shut down) the saver so no enqueued write is lost. The
  barrier reports only latest text-write failures, so raster/effects failures do not revoke text
  ownership. NO
  barrier ever runs on the GUI thread — only in the merge worker and at teardown.

### Text migration gate (lazy, on read)
`ensure_page_loaded` treats a page as MIGRATED once it carries any inline text node (`write_page_text_payload`
always writes the page's FULL text set inline at once, so "any inline node" ⇒ "all text inline"). Inline
image overlays use `is_image: true` with `render_data: Null` and participate in the same gate. A migrated
page IGNORES `text_info.json` entirely, so an overlay deleted/rasterized from the inline set
does not resurrect from the stale legacy file. A page with no inline nodes is pure-legacy and reads
`text_info.json` (migration-on-read), migrating to inline on its first flush. This lazy path stays as
the per-frame safety net.

### Eager one-shot chapter migration (`migrate.rs`)
On chapter open the typing tab runs `migrate::migrate_chapter_to_v3` ONCE in the background (after the
initial overlay load, so it does not race the loader on PNGs). It converts a whole legacy chapter to
v3 persistently:
- `chapter_needs_migration(layers_dir, text_images_dir)` — idempotency is **on the TARGET**: if
  `layers/layers.json` already carries any inline (v3) TEXT node (`render_data`), the chapter is treated
  as MIGRATED and this returns `None` REGARDLESS of a lingering `text_info.json` in EITHER dir. Otherwise
  it needs migration iff a legacy `text_info.json` (committed `layers/` preferred — newer/complete —
  else legacy `text_images/`) carries ≥1 TEXT overlay. **This is the ВВД/13 incident fix**: the old
  predicate keyed only on `text_info.json` presence, so after the primary `layers/text_info.json` was
  migrated and `.bak`'d, a STALE secondary `text_images/text_info.json` re-triggered migration and
  overwrote the good v3 data with the partial stale set. The target-based gate makes a completed
  migration permanent. (Trade-off: a crash mid-migration that left SOME pages inline blocks eager
  completion of the rest; those pages still load via the lazy on-read path — no data loss.)
- For every page: cross-entry-migrate + decode geometry through the SHARED codec with the FULL chapter
  `page_sizes` map (ribbon correctness); for each text or image overlay **RENAME (move)** its original PNG
  into the v3 `text_image_file_name`, PRESERVING the bytes (never re-rendered); build the inline node
  (text render data, or `is_image: true` with `render_data: Null`, plus radians transform/deform,
  mask_clip, and renamed PNG) and write it via
  `write_page_text_payload` (preserving rasters / PS groups / pin-z-group). If the original PNG is
  genuinely missing the overlay is kept WITHOUT an image (logged) — never DROPPED.
- ORDER for rollback safety: the destructive `text_info.json → text_info.json.bak` rename happens LAST,
  only after all pages are written and PNGs renamed, so a crash leaves the legacy file intact and the
  migration re-runs. The rename retires **BOTH** locations (`layers/` AND `text_images/`), not just the
  chosen source, so no stale secondary can re-trigger. An existing `.bak` is never clobbered
  (`.bak.1`, `.bak.2`, …).
- When an unsaved staging `layers.json` already holds a migrated page (uncommitted PS edits), the
  migrated inline text is mirrored into it ADDITIVELY PER UID: every text node already inline in the
  unsaved page is KEPT verbatim (it is either already-v3 or a fresher live edit), and migrated nodes are
  added only for uids NOT already inline there. This is a data-safety requirement — a plain full
  replace would (1) DROP an overlay staged only in `_unsaved` (created, never saved-to-project → no
  `text_info.json` entry) and (2) CLOBBER a fresh edit flushed during the migration window. On
  completion the migrated doc pages are evicted so both tabs re-project the v3 data.
- KNOWN LIMITATION (by design): an overlay whose original PNG was ALREADY missing pre-migration becomes
  an inline node with `rendered_file: None`. The doc build skips imageless text nodes, so after the
  `.bak` rename such an overlay is invisible/uneditable in the tabs. This is NOT new data loss — its
  text + geometry survive in `layers.json`, and the legacy entry survives in `text_info.json.bak`. The
  image re-renders on the next text edit (re-rendering from `render_data` during migration would need
  the typing text-render engine, which the model layer does not have — out of scope).

## Roadmap
Phase 1 (done): persist PS raster layers. Phase A1–A3 (done): schema v3 inlines the text payload into
`layers.json`. Phase A4–A5 (done): the shared doc is the SOLE text writer — the typing tab and PS
editor route every text create/edit/move/rasterize through the doc and persist via `flush_page` /
`flush_page_text`; NOTHING writes `text_info.json` (it is read-only legacy, read only for un-migrated
chapters). Save-to-project flushes resident text pages so viewed legacy chapters migrate. Later:
per-text reorder via the up/down arrows; merge_down by band-Z; rasterize polish; migrate external image
overlays out of `text_images/` into `layers/`.
