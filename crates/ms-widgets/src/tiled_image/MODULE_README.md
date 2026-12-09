# Module: crates/ms-widgets/src/tiled_image

## Purpose
The one owner of "an image larger than one GPU texture". egui's glow backend asserts that every
texture side is at most `max_texture_side` (16384 on common GPUs, 2048 guaranteed); any image
that can exceed it (raster layers, masks, pages, previews) is shown through this module as a grid
of tiles. The engine is the external crate `egui-large-image` (grid, CPU split, budgeted
dirty-aware uploads, culled axis-aligned paint), re-exported here unchanged so consumers need no
manifest edge of their own; this module adds what the crate lacks.

## Architecture
```text
caller (GUI thread)                       tiled_image
───────────────────                       ───────────
ColorImage / PreparedTiles / TileSource ─► TiledImage::sync*  ─► TiledTexture::upload (crate)
brush stroke on a resident area          ─► TiledImage::patch  ─► TextureHandle::set_partial per tile
draw: rect (cull = painter clip / given) ─► paint_fitted(_clipped) ─► TiledTexture::paint (crate)
widget: size + sense                     ─► show                ─► allocate_exact_size + fitted paint
draw: affine map px -> screen            ─► paint_mapped        ─► one quad mesh per tile
draw: deform sampler uv -> screen        ─► paint_deformed      ─► DeformPatch mesh per tile
```
- `TiledTexture` (crate) stays the GPU-state owner; `TiledImage` holds at most one and rebuilds
  it when the image size or the backend tile side changes.
- Mappings are closures, so this crate never depends on `ms-models`: callers pass
  `ms_models::layer_model::geometry` results in.

## Files and submodules
- `mod.rs` — re-exports of `egui_large_image`, `EDIT_TILE_SIDE`, wiring.
- `paint.rs` — `paint_mapped`, `paint_deformed` over a `TiledTexture`.
- `deform.rs` — `DeformSubdivision` (`Uniform` = PS editor rule, `ControlLines` = typing rule),
  `DeformPatch` (vertices, patch-local uv, triangles; pure data, also the PS CPU composite's
  triangulation), `control_line_index`, `MAX_PATCH_VERTICES`.
- `image.rs` — `TiledImage` (sync / patch / paint / `show`, and the logged variants with the
  failure latch), `PatchError`.
- `fit.rs` — `fit_within`, the bounded preview size of an image (here, not in `ms-raster`: its
  callers reach `ms-widgets` but not `ms-raster`).
- `tests.rs` — headless contract tests, including verbatim oracles of the PS editor's
  `DeformPatch::new` and the typing tab's `build_textured_deform_mesh`.

## Contracts and invariants
- **Tile side** = `min(preferred, max_texture_side)` through `TileGrid::for_context`; prefer
  `EDIT_TILE_SIDE` (1024) for edited content, `PORTABLE_TILE_SIDE` (2048) for static pages.
  `sync_prepared` uses the worker's grid as is; oversized tiles are rejected by the crate.
- **No panics on input.** The plain `sync*` / `patch` return `GridError` / `PatchError`; tiles the
  crate rejects are logged by the crate (`log`). No fallback single texture, ever.
- **Error policy (one owner).** Callers that only want "log once, draw nothing" use
  `sync_logged` / `sync_with_logged` / `sync_prepared_logged` / `patch_logged` and keep NO latch
  of their own: a failure is logged once through `ms_log` (`what()` names the image), the textures
  are dropped and the failing geometry (image size + effective tile side) is latched
  (`is_failed`). Reset rule: the latch clears on `clear()` or when a logged sync gets a different
  geometry; a logged operation on the latched geometry is skipped silently (a grid error is a pure
  function of the geometry). A patch refusal latches the current grid. The plain methods neither
  read nor set the latch; do not mix the two families on one image. `DeformPatch::new` answers `None` for a zero density,
  a count below 2, a non-finite or empty range, or more than `MAX_PATCH_VERTICES` vertices.
- **Bit-exact formulas.** `paint_mapped` emits the PS editor's former `layer_render::draw` quad (corners TL, TR,
  BR, BL as `usize as f32`, uv `(0,0)(1,0)(1,1)(0,1)`, triangles `(0,1,2)(0,2,3)`).
  `Uniform` reproduces the PS editor's former private `DeformPatch::new` (now this module's); on a one-tile image `ControlLines` reproduces typing's
  `build_textured_deform_mesh` provided the sampler returns control point `k` exactly at
  `k as f32 / (count - 1) as f32` (snap with `control_line_index`: a bilinear
  `a + (b - a) * t` may miss it by one ULP). The tests pin all three.
- **Seams.** Neighbouring tiles sample their shared border at identical parameters, so deformed
  seams have no gaps; a multi-tile `ControlLines` draw adds vertices on tile borders, a sub-pixel
  difference from the one-texture warp inside cut cells.
- **Patch.** `patch` uploads into RESIDENT tiles (a cloned, refcounted handle) and marks every
  touched tile without a texture (pending, known empty, rejected) dirty, so the next sync crops it
  whole. All crops happen before the first upload or mark, so an error changes nothing.
- **Bounded previews.** `fit_within(width, height, max_side)`: never upscales, keeps the aspect
  (sides rounded to nearest), never a zero side for a non-empty image.
- `PaintReport::missing` counts every non-resident tile in the cull rect (the crate keeps "known
  empty" private), unlike the crate's own `paint`.
- Threading: everything taking a `Context` / `Painter` runs on the GUI thread; `DeformPatch` and
  `PreparedTiles` are plain data. No literal user-facing strings, no i18n.

## Editing map
- New pixel -> screen mapping with exact culling: `paint.rs` (or a new `Placement` kind upstream).
- Deform triangulation rules: `deform.rs` and its oracles in `tests.rs`.
- Sync / rebuild / patch policy, the logged error policy, `show`: `image.rs`.
- Bounded preview size: `fit.rs`.
- Grid, budget, split, upload state: the `egui-large-image` crate, never here.
