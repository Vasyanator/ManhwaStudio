/*
File: crates/ms-tab-typing/src/gpu_tiles.rs

Purpose:
The typing crate's one GPU-texture holder for images that can exceed the backend's maximum
texture side: raster layers, text / image overlays, the vector-transform base, «Векторный»
products and the text-render previews (create panel, shape variants, hybrid font). It wraps the
application owner `ms_widgets::tiled_image::TiledImage` (tile side `EDIT_TILE_SIDE`, capped at
`max_texture_side`, LINEAR sampling) and adds the two scene draws that need `ms-models`
geometry, so no call site uploads a layer-sized image as one texture (a 760x18561 raster crashed
egui_glow's size assert). UI-rect draws go straight to the owner through `GpuTiles::image_mut`
(`paint_fitted_clipped` / `show`).

Key items:
- `GpuTiles`: sync / upload / invalidate under the owner's logged error policy, and the draws
  `paint_scene_mesh` (a control-point mesh already in scene space) and `paint_scene_quad` (an
  affine quad).

Notes:
GUI thread only. Uploads are unbudgeted (the former single textures were uploaded whole): a
budget would show a partly drawn layer. A grid that cannot be built is handled by the owner's
logged policy (`TiledImage::sync_logged`: one error line, textures dropped, the failing geometry
latched until `clear` or a different size) and nothing is drawn — no fallback single texture. One-tile draws are bit-identical to the
former single-texture meshes (`paint_scene_mesh` == the former `build_textured_deform_mesh`,
`paint_scene_quad` == the former affine quad); multi-tile deform draws add vertices on tile
borders (a sub-pixel difference inside cut cells, seams coincide).
*/

use eframe::egui;
use egui::{Color32, ColorImage, Pos2, TextureOptions};
use ms_models::layer_model::geometry::MeshGrid;
use ms_widgets::tiled_image::{DeformSubdivision, EDIT_TILE_SIDE, TiledImage, UploadBudget, control_line_index};

/// One image's GPU tiles plus their log label. Holds no pixels: each sync hands the current image
/// in and only pending tiles are cropped from it. Not `Clone` (it owns GPU textures).
#[derive(Debug)]
pub(crate) struct GpuTiles {
    /// The tiles; grid, dirty state, upload and paint are the owner's contract.
    tiles: TiledImage,
    /// Texture-name prefix, also the name of the image in the owner's grid-error log line.
    label: String,
}

impl GpuTiles {
    /// An empty tile set named `label` (texture names `"{label}-{tile}"`); no GPU work yet.
    #[must_use]
    pub(crate) fn new(label: impl Into<String>) -> Self {
        let label = label.into();
        Self { tiles: TiledImage::new(label.clone(), TextureOptions::LINEAR, EDIT_TILE_SIDE), label }
    }

    /// A tile set named `label` with `image` already uploaded; `None` when `image` is zero-sized or
    /// cannot be tiled (logged).
    #[must_use]
    pub(crate) fn uploaded(ctx: &egui::Context, label: impl Into<String>, image: &ColorImage) -> Option<Self> {
        let mut tiles = Self::new(label);
        (tiles.sync(ctx, image) && tiles.size().is_some()).then_some(tiles)
    }

    /// Uploads every pending tile of `image` (all of them after a size change or an invalidation,
    /// none while resident). Returns `false` when the image is not shown: its grid cannot be built
    /// (logged once by the owner, textures dropped) or that geometry already failed
    /// (`TiledImage::sync_logged`; a different size is tried afresh).
    pub(crate) fn sync(&mut self, ctx: &egui::Context, image: &ColorImage) -> bool {
        let label = &self.label;
        self.tiles.sync_logged(ctx, image, &mut UploadBudget::unlimited(), || format!("typing image {label}")).is_some()
    }

    /// Replaces the shown pixels with `image`: every tile re-uploaded now (in place when the size
    /// is unchanged). Same result as [`GpuTiles::sync`].
    pub(crate) fn upload(&mut self, ctx: &egui::Context, image: &ColorImage) -> bool {
        self.tiles.mark_all_dirty();
        self.sync(ctx, image)
    }

    /// Queues every tile for re-upload on the next [`GpuTiles::sync`]; the old textures keep
    /// drawing until then.
    pub(crate) fn mark_all_dirty(&mut self) {
        self.tiles.mark_all_dirty();
    }

    /// The image size of the current grid, `None` before the first sync or for a zero-sized image.
    #[must_use]
    pub(crate) fn size(&self) -> Option<[usize; 2]> {
        self.tiles.size()
    }

    /// The owner's tile set, for tests inspecting the grid.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn image(&self) -> &TiledImage {
        &self.tiles
    }

    /// The owner's tile set, for the UI-rect draws it owns (`TiledImage::paint_fitted_clipped`,
    /// `TiledImage::show`). Syncing through it bypasses this wrapper's label and logged policy:
    /// use [`GpuTiles::sync`] / [`GpuTiles::upload`] for that.
    pub(crate) fn image_mut(&mut self) -> &mut TiledImage {
        &mut self.tiles
    }

    /// Draws the image warped through a `cols x rows` control mesh given in SCENE points (row-major,
    /// the image's `[0,1]^2` uv spread evenly over the control lines), tinted by `tint`
    /// (premultiplied). Each tile is a sub-mesh with a vertex on every control line inside it
    /// (`DeformSubdivision::ControlLines`); vertices on control lines are the control points
    /// themselves, others are bilinear in the mesh, so a one-tile image draws exactly the former
    /// single-texture mesh. Returns `false` (nothing drawn) for a degenerate mesh (`cols < 2`,
    /// `rows < 2`, or a point count other than `cols * rows`).
    pub(crate) fn paint_scene_mesh(&mut self, painter: &egui::Painter, mesh_scene: &[Pos2], cols: usize, rows: usize, tint: Color32) -> bool {
        let points: Vec<[f32; 2]> = mesh_scene.iter().map(|p| [p.x, p.y]).collect();
        let Some(mesh) = MeshGrid::new(cols, rows, &points) else {
            return false;
        };
        // On an exact control-line pair return the control point itself: a bilinear evaluation may
        // miss it by one ULP (`control_line_index`).
        let sample = |u: f32, v: f32| {
            let exact = control_line_index(u, cols).zip(control_line_index(v, rows)).and_then(|(col, row)| points.get(row * cols + col).copied());
            let [x, y] = exact.unwrap_or_else(|| mesh.sample(u, v));
            Pos2::new(x, y)
        };
        self.tiles.paint_deformed(painter, DeformSubdivision::ControlLines { counts: [cols, rows] }, sample, None, tint);
        true
    }

    /// Draws the image over the parallelogram `quad` (SCENE points, row-major TL, TR, BL, BR — the
    /// order of `geometry::affine_footprint_quad`), tinted by `tint` (premultiplied). Each tile is one
    /// quad (`paint_mapped`); a tile pixel maps by bilinear interpolation of the four corners with the
    /// image edges pinned to them, so a one-tile image draws the corner quad itself (TL, TR, BR, BL;
    /// uv `(0,0)(1,0)(1,1)(0,1)`; triangles `(0,1,2)(0,2,3)`). Nothing before the first sync.
    pub(crate) fn paint_scene_quad(&mut self, painter: &egui::Painter, quad: [Pos2; 4], tint: Color32) {
        let Some([width, height]) = self.size() else { return };
        let [tl, tr, bl, br] = quad;
        // Image sides are far below f32's 2^24 integer-exact range, so `usize as f32` is lossless.
        let (width, height) = (width as f32, height as f32);
        let map = |px: Pos2| {
            let u = px.x / width;
            lerp_pinned(lerp_pinned(tl, tr, u), lerp_pinned(bl, br, u), px.y / height)
        };
        self.tiles.paint_mapped(painter, map, None, tint);
    }
}

/// `a` → `b` at `t`, pinned to exactly `a` for `t <= 0` and exactly `b` for `t >= 1`, so mapped
/// image edges land bit-exactly on the corners they interpolate between.
fn lerp_pinned(a: Pos2, b: Pos2, t: f32) -> Pos2 {
    if t <= 0.0 {
        a
    } else if t >= 1.0 {
        b
    } else {
        a.lerp(b, t)
    }
}

#[cfg(test)]
#[path = "gpu_tiles_tests.rs"]
mod tests;
