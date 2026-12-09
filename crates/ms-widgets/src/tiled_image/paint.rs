/*
File: crates/ms-widgets/src/tiled_image/paint.rs

Purpose:
Painting a `TiledTexture` through mappings `egui-large-image` does not have: an arbitrary
pixel -> screen map (exact for affine transforms: rotated / scaled layers) and a deform sampler
(mesh-warped layers), one textured mesh per resident tile.

Key functions:
- `paint_mapped`: one 4-vertex quad per resident tile, corners through `map_px`
- `paint_deformed`: one `DeformPatch` sub-mesh per resident tile over the tile's UV sub-range

Notes:
Tiles are visited row-major. Culling is optional and tests the screen bounding box of each tile's
mapped vertices against the cull rect (edge-inclusive `Rect::intersects`, like the crate's own
paint). The crate keeps "known empty" private, so `PaintReport::missing` here counts every tile
in the cull rect without a texture, empty ones included.
*/

use egui::epaint::Vertex;
use egui::{Color32, Mesh, Pos2, Rect, Shape};

use super::deform::{DeformPatch, DeformSubdivision};
use super::{PaintReport, PxRect, TiledTexture};

/// Draws every resident tile of `texture` as one textured quad: the corners of the tile's pixel
/// rect (top-left, top-right, bottom-right, bottom-left, as `usize as f32`) through `map_px`
/// (image px -> screen points), uv `(0,0) (1,0) (1,1) (0,1)`, triangles `(0,1,2) (0,2,3)`,
/// every vertex coloured `tint` (PREMULTIPLIED). Exact for affine maps only: a projective map is
/// drawn as two affine triangles per tile. `cull: None` draws every resident tile; `Some(rect)`
/// skips tiles whose mapped bounding box misses it. Records the painted frame when anything was
/// drawn (`TiledTexture::last_painted_frame`).
pub fn paint_mapped(
    texture: &mut TiledTexture,
    painter: &egui::Painter,
    map_px: impl Fn(Pos2) -> Pos2,
    cull: Option<Rect>,
    tint: Color32,
) -> PaintReport {
    let mut report = PaintReport::default();
    // `TileGrid` is `Copy`: iterate a copy so `texture` stays borrowable inside the loop.
    let grid = *texture.grid();
    for (index, rect) in grid.tiles() {
        let corners = tile_corners(rect).map(&map_px);
        if let Some(cull) = cull
            && !Rect::from_points(&corners).intersects(cull)
        {
            continue;
        }
        let Some(handle) = texture.texture(index) else {
            report.missing += 1;
            continue;
        };
        let uvs = [Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0), Pos2::new(1.0, 1.0), Pos2::new(0.0, 1.0)];
        let mut mesh = Mesh::with_texture(handle.id());
        mesh.vertices.extend(corners.into_iter().zip(uvs).map(|(pos, uv)| Vertex { pos, uv, color: tint }));
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        painter.add(Shape::mesh(mesh));
        report.drawn += 1;
    }
    if report.drawn > 0 {
        texture.mark_painted(painter.ctx());
    }
    report
}

/// Draws every resident tile of `texture` warped by a deform: each tile covers the full-image UV
/// sub-range of its pixel rect (`x / width .. (x + w) / width`, likewise for v), triangulated by a
/// [`DeformPatch`] under `subdivision`; vertex positions come from `sample_uv` (full-image uv ->
/// screen points), vertex uv is the patch-local uv inside the tile texture, colour `tint`
/// (PREMULTIPLIED). Neighbouring tiles sample their shared border at the same parameters, so seams
/// have no gaps. A tile whose patch cannot be built (see [`DeformPatch::new`]: zero density, count
/// below 2) is skipped and not counted. `cull` as in [`paint_mapped`], tested against each patch's
/// vertex bounding box.
pub fn paint_deformed(
    texture: &mut TiledTexture,
    painter: &egui::Painter,
    subdivision: DeformSubdivision,
    sample_uv: impl Fn(f32, f32) -> Pos2,
    cull: Option<Rect>,
    tint: Color32,
) -> PaintReport {
    let mut report = PaintReport::default();
    let grid = *texture.grid();
    let [width, height] = grid.image_size().map(px_to_f32);
    for (index, rect) in grid.tiles() {
        // Operation order of the PS editor's `draw_deform`: `x0 / w` and `(x0 + tw) / w`.
        let (x0, y0) = (px_to_f32(rect.x), px_to_f32(rect.y));
        let u_range = [x0 / width, (x0 + px_to_f32(rect.width)) / width];
        let v_range = [y0 / height, (y0 + px_to_f32(rect.height)) / height];
        let Some(patch) = DeformPatch::new(subdivision, u_range, v_range, |u, v| {
            let pos = sample_uv(u, v);
            [pos.x, pos.y]
        }) else {
            continue;
        };
        if let Some(cull) = cull {
            let points: Vec<Pos2> = patch.vertices().iter().map(|(pos, _)| Pos2::new(pos[0], pos[1])).collect();
            if !Rect::from_points(&points).intersects(cull) {
                continue;
            }
        }
        let Some(handle) = texture.texture(index) else {
            report.missing += 1;
            continue;
        };
        painter.add(Shape::mesh(patch_mesh(&patch, handle.id(), tint)));
        report.drawn += 1;
    }
    if report.drawn > 0 {
        texture.mark_painted(painter.ctx());
    }
    report
}

/// The textured mesh of `patch`: vertex `i` at the patch's sampled point with its local uv.
fn patch_mesh(patch: &DeformPatch, texture_id: egui::TextureId, tint: Color32) -> Mesh {
    let mut mesh = Mesh::with_texture(texture_id);
    mesh.reserve_vertices(patch.vertices().len());
    mesh.reserve_triangles((patch.cols() - 1) * (patch.rows() - 1) * 2);
    for (index, (pos, _)) in patch.vertices().iter().enumerate() {
        // Every index of `vertices()` is in range, so `local_uv` always answers.
        let [u, v] = patch.local_uv(index).unwrap_or([0.0, 0.0]);
        mesh.vertices.push(Vertex { pos: Pos2::new(pos[0], pos[1]), uv: Pos2::new(u, v), color: tint });
    }
    for [a, b, c] in patch.triangles() {
        // A patch holds at most `MAX_PATCH_VERTICES` (2^20) vertices, far below `u32::MAX`.
        let (Ok(a), Ok(b), Ok(c)) = (u32::try_from(a), u32::try_from(b), u32::try_from(c)) else {
            continue;
        };
        mesh.add_triangle(a, b, c);
    }
    mesh
}

/// The four corners of `rect` in image pixels: top-left, top-right, bottom-right, bottom-left.
fn tile_corners(rect: PxRect) -> [Pos2; 4] {
    let [max_x, max_y] = rect.max_exclusive().map(px_to_f32);
    let (x0, y0) = (px_to_f32(rect.x), px_to_f32(rect.y));
    [Pos2::new(x0, y0), Pos2::new(max_x, y0), Pos2::new(max_x, max_y), Pos2::new(x0, max_y)]
}

/// A pixel coordinate as `f32`: the plain `as` conversion `egui-large-image` and every replaced
/// tile loop use (exact below 2^24 px per axis), so mapped corners match them bit for bit.
fn px_to_f32(value: usize) -> f32 {
    value as f32
}
