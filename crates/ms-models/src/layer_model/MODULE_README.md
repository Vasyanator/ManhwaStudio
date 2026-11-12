# Module: crates/ms-models/src/layer_model

## Purpose
The chapter's unified layer model shared by the PS editor and the typing tab: one notion of
"layer" for both, an in-memory per-page document (`LayerDoc`) that is the SOLE writer of their text
and raster layers, its on-disk `layers.json` manifest, the one composite order, the one effective
geometry, transformation layers and the one layer undo history. GUI-free apart from egui data types
(`ColorImage`); no `Ui` / `Painter`.

## Model
- **Raster** — pixels from any source (pasted, cut, rasterized text): paint, deform, cut, merge,
  transform, effects.
- **Text** — re-renderable from its text params (render type 1), editable as text: deform,
  transform, effects; painting / cutting / merging needs rasterizing first (a later text render
  would discard those edits). Rasterizing freezes the current render into a raster base, drops the
  text params, keeps effects and deform.
- **Group** — `GroupRec` (`LayerRec.group_uid`); a PS group may mix raster and text nodes and is
  orthogonal to a text node's `layer_idx` (the typing tab's «Группа текста N» axis). The PS unified
  panel tree consuming it: `crates/ms-tab-ps-editor/src/tree.rs`.
- **Transformation layer** (surface) — a node with a Z that renders nothing but warps the raster /
  text layers bound to it (schema v5, `surface/`).
- Render type 2 (**effects**) applies a post-effects chain over a PRESERVED base on any non-group
  layer, so every effected layer stores its pre-effects base separately (`effects.rs` bridge).
- Per-kind capability gating is done inline by the tabs against `LayerKind`.

## On disk
`{chapter}/layers/` (staged in `{chapter}_unsaved/layers/`, merged per page on save-to-project):
`layers.json` (`LayersManifest`, explicit `schema_version`, currently 5; per-version fields in the
`manifest.rs` header), `ps_p{page:04}_{uid}.png` (raster base), `_fx.png` (raster post-effects
render), `_text.png` (a text node's rendered image; written by the doc text flush only when the
render is dirty or the file is missing). `text_info.json` is read-only legacy input: nothing writes
it. A TEXT node stores geometry in the canonical `transform` / `deform` (radians), never the legacy
degree encoding.

## Contracts (one owner each)
- **Format compatibility** — every manifest read goes through `compat::read_manifest` (the single
  home of old formats: forward migration chain `migrate_value`, re-stamp to the current version,
  best-effort + warning for a newer file); the canonical structs carry no compat-only concerns.
  Adding a version: bump `LAYERS_SCHEMA_VERSION`, add and chain `migrate_vN_to_vN1`, then drop the
  retired `#[serde(default)]`.
- **Persistence** — only through `persist/` (`ms-docstore` ownership, lock order
  `MANIFEST_LOCK` -> document lock, `ManifestTxn`, absent-vs-empty staging, merge ownership):
  `persist/MODULE_README.md`. Never open `layers.json` with `std::fs`.
- **Legacy text geometry** — `text_payload.rs` is the SINGLE codec (read, cross-entry migration,
  write) for both tabs, the doc and the migration; legacy decodes need the FULL chapter page-size map
  (`&HashMap<usize, [usize; 2]>`), a partial one corrupts geometry permanently.
- **Page load off the GUI thread** — `LayerDoc::ensure_page_loaded` = pure `decode_page_payload`
  (worker, no lock) + `insert_decoded_page` (brief lock, memoized, bumps only a real insert).
  Legacy-dir gate, lazy per-page migration gate, change tracking (`bump_page`,
  `mark_page_changed`) and the centering-assist ownership: `layer_doc.rs` header. Revision contract:
  `../MODULE_README.md` "Model revisions".
- **Composite order, visibility, group fold** — `ordering.rs` (`doc_page_bands` / `page_bands`,
  `band_z`, `composite_rank`: Raster below Text below Surface at equal Z, `composite_plan`). Consumers:
  typing canvas draw / hit-test, typing flatten / export, PS GPU composite; each builds
  `CompositeItem`s and draws the returned `CompositeStep`s, none re-implements a band lookup or sort.
  Equal ranks keep INPUT order (rasters in stack order, texts in creation order); no page-Y tie-break.
  The doc's page-load re-rank (`LayerDoc::decode_page_payload`) orders equal-Z nodes by
  `composite_rank` too, so a reloaded page agrees with the disk-side composites.
- **Effective geometry** — `geometry.rs`: footprint quad (page px / UV), quad homography
  (`QuadHomography`, also under the surface mapping) and mesh expansion, `effective_mesh`, THE
  bilinear sampler (`MeshGrid::sample`), `mesh_bounds`, and the two shared policy values
  `DEFORM_EDIT_GRID` (13x13) and `MAX_OUT_OF_BOUNDS_UV` (0.90). Pure, no policy: callers pass theirs
  in. Mesh density is an EDIT-mode property (a stored mesh of any valid density is drawn as stored;
  only entering transform mode resamples). The float evaluation order is pinned bit-exactly by tests
  here and next to each caller.
- **Transformation layers** — `surface/`: a GRID (mapping) plus a flat SOURCE polygon whose box maps
  onto it; `LayerDoc::set_layer_placement` is the one placement entry point of a raster / text layer
  (binds by intersection, stores `surface_binding`, MATERIALIZES the warp into `transform` /
  `deform`, so renderers and page ops stay surface-agnostic). Contracts: `surface/MODULE_README.md`.
- **Undo** — `history/`: ONE history per chapter held by `LayerDoc`, surviving page switches; tabs
  record after their live doc mutation and re-project from the page revision. A tab's runtime writes
  placement into the doc only while its projection of that page is current (projected revision ==
  `page_revision(page)`); otherwise the doc wins. Contracts: `history/MODULE_README.md`.
- **Background saving** — `saver.rs`: owned, coalescing per-page jobs, one manifest commit per drain
  pass, autosave hold behind the project's `AutosaveGate`, per-kind acknowledgement epochs, a
  `Barrier` that reports failed text writes. Enabled once by the studio; every barrier runs in the
  merge worker or at teardown, NEVER on the GUI thread. Contracts: `saver.rs` header.
- **Migration** — lazy per page on read (`layer_doc.rs`) plus the eager one-shot chapter migration
  `migrate::migrate_chapter_to_v3`, gated on the TARGET (`migrate.rs` header).

## Files
- `mod.rs` — module root and re-exports.
- `manifest.rs` — serde schema (`LayersManifest`, `PageLayers`, `LayerRec`, `LayerKindRec`,
  `TransformRec`, `DeformRec`, `TextCentersRec`, `CenteringFrameRec`, `GroupRec`, `PayloadRef`, v5
  `SurfaceRec`, `SurfaceBindingRec`, `SurfaceMappingRec` / `HomographyRec` / `MeshRec`,
  `SurfaceTransformKind` with verbatim-unknown serde).
- `compat.rs` — `read_manifest` and the `migrate_value` forward chain.
- `layer_doc.rs` — `LayerDoc`: load, in-memory edits, sync flush and the saver funnel, the history
  field and single-bump primitives (`set_node_geometry`, `node_snapshot`, `z_order_snapshot`,
  `restore_z_order`), group / pin meta. Unit tests in `layer_doc/tests.rs` (test-only directory, no
  readme).
- `saver.rs` — `LayerSaver`, `PageSaveJob`, `StructuralEdit`, `LayerSaverHandle`.
- `persist/` — disk IO of the manifest and PNGs (own readme).
- `text_payload.rs` — legacy overlay geometry codec, `stable_overlay_uid`.
- `migrate.rs` — eager chapter migration, `manifest_has_inline_text`.
- `ordering.rs` — bands and the composite plan.
- `geometry.rs` — effective layer geometry.
- `effects.rs` — `apply_effects_to_color_image` (straight alpha both ways; effects may enlarge the
  canvas, so center-placed callers recenter).
- `history/`, `surface/` — see their readmes.

## Editing map
- JSON shape or a new schema version: `manifest.rs` + `compat.rs`.
- Write / read rules, staging, merge: `persist/`.
- In-memory edits, page load, saver wiring, acks: `layer_doc.rs`; coalescing and passes: `saver.rs`.
- Legacy overlay geometry: `text_payload.rs`; eager migration: `migrate.rs`.
- Draw order / visibility: `ordering.rs`; footprint, mesh, sampler: `geometry.rs`.
- Transformation layers: `surface/`; undo ops and driver: `history/`.
