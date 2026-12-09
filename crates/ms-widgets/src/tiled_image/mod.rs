/*
File: crates/ms-widgets/src/tiled_image/mod.rs

Purpose:
The one import path of "an image larger than one GPU texture" for the whole application. The
tiling itself (grid, CPU split, budgeted dirty-aware uploads, culled axis-aligned paint) is the
external crate `egui-large-image`, re-exported here unchanged; this module adds what that crate
lacks: affine / arbitrary-mapped tile paint, deform-mesh paint split per tile, a whole-`ColorImage`
convenience owner and partial (`set_partial`) patch uploads.

Key items:
- re-exports of `egui_large_image` (`TiledTexture`, `TileGrid`, `UploadBudget`, ...)
- `EDIT_TILE_SIDE`: the preferred tile side for content re-uploaded while it is edited
- `paint_mapped` / `paint_deformed` (paint.rs): one mesh per resident tile
- `DeformSubdivision`, `DeformPatch`, `control_line_index` (deform.rs): per-tile triangulation
- `TiledImage`, `PatchError` (image.rs): a whole `ColorImage` as a tiled texture, with the one
  "tiling failed -> log once, draw nothing" policy (`*_logged`, `is_failed`) and the `show` widget
- `fit_within` (fit.rs): the bounded preview size of an image (aspect kept, never upscaled)

Notes:
No function panics on input; grid / split failures are returned by the plain API, or logged once
and latched by `TiledImage`'s `*_logged` variants; either way nothing is drawn. Tiles the
crate rejects (wrong size, over the backend limit) are logged by the crate itself. Everything that takes a `Context` / `Painter` runs on the GUI thread;
`DeformPatch` and the re-exported `PreparedTiles` are plain data usable on workers.
*/

mod deform;
mod fit;
mod image;
mod paint;
#[cfg(test)]
mod tests;

pub use deform::{DeformPatch, DeformSubdivision, MAX_PATCH_VERTICES, control_line_index};
pub use egui_large_image::{
    Alpha, GridError, MAX_TILES, PORTABLE_TILE_SIDE, PaintReport, Placement, PreparedTiles, PxRect, SplitError, TileContent, TileGrid,
    TileSource, TiledTexture, UploadBudget, UploadReport, UploadScope, VisibleScope, crop_color_image, crop_rgba, max_texture_side,
    tile_side_for,
};
pub use fit::fit_within;
pub use image::{PatchError, TiledImage};
pub use paint::{paint_deformed, paint_mapped};

/// Preferred tile side, in pixels, for content that is re-uploaded while it is edited (masks,
/// raster layers, previews): small enough that a brush stroke re-uploads little, and at most
/// [`PORTABLE_TILE_SIDE`], so every egui backend accepts it. Pass it as the preferred side; the
/// grid caps it at the backend's `max_texture_side` (`TileGrid::for_context`).
pub const EDIT_TILE_SIDE: usize = 1024;
