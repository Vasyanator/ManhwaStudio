/*
File: crates/ms-tab-typing/src/gpu_tiles_tests.rs

Purpose:
Contract tests of `gpu_tiles::GpuTiles` against a windowless `egui::Context`: one-tile draws equal
verbatim copies of the former single-texture code (`tab/mesh_geometry.rs`
`build_textured_deform_mesh`, the overlay / raster / vector-product mesh draw), an image taller
than one texture (a 100x20000 image overlay) is uploaded as tiles within the backend limit with
coinciding seams, and uploads happen only on a first sync, an `upload` or an invalidation.

Notes:
Draws are observed through `FullOutput::shapes`, uploads through `FullOutput::textures_delta`
(egui's font atlas, `TextureId::default()`, is excluded). No file is read or written.
*/

use super::GpuTiles;
use eframe::egui;
use egui::{Color32, ColorImage, Mesh, Pos2, Rect, Vec2};
use ms_widgets::tiled_image::EDIT_TILE_SIDE;

/// Screen of every test frame, in points.
const SCREEN: Rect = Rect { min: Pos2::ZERO, max: Pos2 { x: 800.0, y: 600.0 } };

/// A frame's output whose texture deltas are discarded on drop (egui debug-asserts that deltas
/// are applied; there is no renderer here, and a failing assert must not abort while unwinding).
struct Frame(egui::FullOutput);

impl Drop for Frame {
    fn drop(&mut self) {
        self.0.textures_delta.clear();
    }
}

/// Runs one frame with a 2048 backend texture limit.
fn frame(ctx: &egui::Context, mut run: impl FnMut(&mut egui::Ui)) -> Frame {
    let input = egui::RawInput { screen_rect: Some(SCREEN), max_texture_side: Some(2048), ..Default::default() };
    Frame(ctx.run_ui(input, |ui| run(ui)))
}

/// The textured meshes of a frame (font atlas excluded), in paint order.
fn meshes(output: &Frame) -> Vec<Mesh> {
    output
        .0
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Mesh(mesh) if mesh.texture_id != egui::TextureId::default() => Some((**mesh).clone()),
            _ => None,
        })
        .collect()
}

/// `(texture, whole?, size)` of every upload in a frame (font atlas excluded), sorted.
fn uploads(output: &Frame) -> Vec<(egui::TextureId, bool, [usize; 2])> {
    let mut out: Vec<_> = output
        .0
        .textures_delta
        .set
        .iter()
        .filter(|(id, _)| **id != egui::TextureId::default())
        .flat_map(|(id, deltas)| deltas.iter().map(move |delta| (*id, delta.pos.is_none(), delta.image.size())))
        .collect();
    out.sort_by_key(|(id, _, _)| *id);
    out
}

/// Verbatim copy of the former `build_textured_deform_mesh` (`tab/mesh_geometry.rs`), the single-
/// texture mesh every overlay, deformed raster and vector product was drawn with.
fn former_mesh(texture_id: egui::TextureId, mesh_scene: &[Pos2], cols: usize, rows: usize, tint: Color32) -> Option<Mesh> {
    if cols < 2 || rows < 2 || mesh_scene.len() != cols.saturating_mul(rows) {
        return None;
    }
    let mut mesh = Mesh::with_texture(texture_id);
    for row in 0..rows {
        let t = row as f32 / (rows - 1) as f32;
        for col in 0..cols {
            let s = col as f32 / (cols - 1) as f32;
            mesh.vertices.push(egui::epaint::Vertex { pos: mesh_scene[row * cols + col], uv: Pos2::new(s, t), color: tint });
        }
    }
    for row in 0..(rows - 1) {
        for col in 0..(cols - 1) {
            let i0 = (row * cols + col) as u32;
            let i1 = i0 + 1;
            let i2 = ((row + 1) * cols + col) as u32;
            let i3 = i2 + 1;
            mesh.add_triangle(i0, i1, i2);
            mesh.add_triangle(i2, i1, i3);
        }
    }
    Some(mesh)
}

/// A `cols x rows` scene grid over `origin + size`, bowed downward in the middle; every coordinate
/// a multiple of 1/64 (exact in f32).
fn bowed_scene(cols: usize, rows: usize, origin: [f32; 2], size: [f32; 2]) -> Vec<Pos2> {
    let mut points = Vec::with_capacity(cols * rows);
    for row in 0..rows {
        for col in 0..cols {
            let tu = col as f32 / (cols - 1) as f32;
            let tv = row as f32 / (rows - 1) as f32;
            let bow = 4.0 * tu * (1.0 - tu) * size[1] * 0.25;
            let quantize = |v: f32| (v * 64.0).round() / 64.0;
            points.push(Pos2::new(quantize(origin[0] + size[0] * tu), quantize(origin[1] + size[1] * tv + bow)));
        }
    }
    points
}

/// `(pos bits, uv bits, colour)` of every vertex, in order.
fn vertex_bits(mesh: &Mesh) -> Vec<([u32; 2], [u32; 2], Color32)> {
    mesh.vertices.iter().map(|v| ([v.pos.x.to_bits(), v.pos.y.to_bits()], [v.uv.x.to_bits(), v.uv.y.to_bits()], v.color)).collect()
}

/// A dense 33x33 mesh on a one-tile image draws the former mesh bit for bit (positions, uv,
/// triangle order, tint on every vertex) — the stored density is drawn as stored.
#[test]
fn one_tile_scene_mesh_equals_the_former_mesh() {
    let ctx = egui::Context::default();
    let mut tiles = GpuTiles::new("t");
    let scene = bowed_scene(33, 33, [10.0, 20.0], [320.0, 160.0]);
    let tint = Color32::from_white_alpha(128);
    let output = frame(&ctx, |ui| {
        assert!(tiles.sync(ui.ctx(), &ColorImage::filled([64, 48], Color32::WHITE)));
        assert!(tiles.paint_scene_mesh(ui.painter(), &scene, 33, 33, tint));
    });
    let meshes = meshes(&output);
    assert_eq!(meshes.len(), 1);
    let expected = former_mesh(meshes[0].texture_id, &scene, 33, 33, tint).expect("a 33x33 grid is valid");
    assert_eq!(vertex_bits(&meshes[0]), vertex_bits(&expected));
    assert_eq!(meshes[0].indices, expected.indices);
}

/// The 2x2 rectangle mesh of a vector product (TL, TR, BL, BR) on one tile equals the former draw.
#[test]
fn one_tile_rectangle_mesh_equals_the_former_mesh() {
    let ctx = egui::Context::default();
    let mut tiles = GpuTiles::new("t");
    let rect = [Pos2::new(12.5, 30.25), Pos2::new(140.0, 30.25), Pos2::new(12.5, 99.0), Pos2::new(140.0, 99.0)];
    let output = frame(&ctx, |ui| {
        assert!(tiles.sync(ui.ctx(), &ColorImage::filled([30, 20], Color32::WHITE)));
        assert!(tiles.paint_scene_mesh(ui.painter(), &rect, 2, 2, Color32::WHITE));
    });
    let meshes = meshes(&output);
    assert_eq!(meshes.len(), 1);
    let expected = former_mesh(meshes[0].texture_id, &rect, 2, 2, Color32::WHITE).expect("2x2 is valid");
    assert_eq!(vertex_bits(&meshes[0]), vertex_bits(&expected));
    assert_eq!(meshes[0].indices, expected.indices);
}

/// A degenerate mesh draws nothing and reports it (the caller then falls back, as before).
#[test]
fn degenerate_scene_mesh_draws_nothing() {
    let ctx = egui::Context::default();
    let mut tiles = GpuTiles::new("t");
    let output = frame(&ctx, |ui| {
        assert!(tiles.sync(ui.ctx(), &ColorImage::filled([4, 4], Color32::WHITE)));
        assert!(!tiles.paint_scene_mesh(ui.painter(), &[Pos2::ZERO], 1, 1, Color32::WHITE));
        assert!(!tiles.paint_scene_mesh(ui.painter(), &[Pos2::ZERO; 5], 2, 2, Color32::WHITE));
    });
    assert!(meshes(&output).is_empty());
}

/// A one-tile affine quad draws the corner quad itself: TL, TR, BR, BL, uv `(0,0)(1,0)(1,1)(0,1)`,
/// triangles `(0,1,2)(0,2,3)`.
#[test]
fn one_tile_scene_quad_is_the_corner_quad() {
    let ctx = egui::Context::default();
    let mut tiles = GpuTiles::new("t");
    let [tl, tr, bl, br] = [Pos2::new(10.1, 20.3), Pos2::new(90.7, 31.9), Pos2::new(1.3, 80.2), Pos2::new(81.9, 91.8)];
    let output = frame(&ctx, |ui| {
        assert!(tiles.sync(ui.ctx(), &ColorImage::filled([50, 40], Color32::WHITE)));
        tiles.paint_scene_quad(ui.painter(), [tl, tr, bl, br], Color32::WHITE);
    });
    let meshes = meshes(&output);
    assert_eq!(meshes.len(), 1);
    let positions: Vec<[u32; 2]> = meshes[0].vertices.iter().map(|v| [v.pos.x.to_bits(), v.pos.y.to_bits()]).collect();
    assert_eq!(positions, [tl, tr, br, bl].map(|p| [p.x.to_bits(), p.y.to_bits()]).to_vec());
    let uvs: Vec<Pos2> = meshes[0].vertices.iter().map(|v| v.uv).collect();
    assert_eq!(uvs, vec![Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0), Pos2::new(1.0, 1.0), Pos2::new(0.0, 1.0)]);
    assert_eq!(meshes[0].indices, vec![0, 1, 2, 0, 2, 3]);
}

/// A never-resized 100x20000 image overlay is uploaded as tiles no larger than `EDIT_TILE_SIDE`
/// (and the 2048 limit), drawn one mesh per tile whose seam rows coincide.
#[test]
fn a_tall_image_is_tiled_and_its_mesh_seams_coincide() {
    let ctx = egui::Context::default();
    let mut tiles = GpuTiles::new("t");
    let rect = [Pos2::new(10.0, 5.0), Pos2::new(20.0, 5.0), Pos2::new(10.0, 2005.0), Pos2::new(20.0, 2005.0)];
    let output = frame(&ctx, |ui| {
        assert!(tiles.sync(ui.ctx(), &ColorImage::filled([100, 20000], Color32::WHITE)));
        assert!(tiles.paint_scene_mesh(ui.painter(), &rect, 2, 2, Color32::WHITE));
    });
    let uploads = uploads(&output);
    assert_eq!(uploads.len(), 20, "20000 px at 1024 per tile");
    assert!(uploads.iter().all(|(_, whole, [w, h])| *whole && *w <= EDIT_TILE_SIDE && *h <= EDIT_TILE_SIDE));
    let meshes = meshes(&output);
    assert_eq!(meshes.len(), 20);
    for pair in meshes.windows(2) {
        let upper = &pair[0].vertices[pair[0].vertices.len() - 2..];
        let lower = &pair[1].vertices[..2];
        assert_eq!(upper.iter().map(|v| v.pos).collect::<Vec<_>>(), lower.iter().map(|v| v.pos).collect::<Vec<_>>(), "seam rows coincide");
    }
}

/// Uploads happen on the first sync, on `upload` (new pixels, in place: same texture ids) and after
/// `mark_all_dirty`; a resident image syncs without cropping or uploading anything.
#[test]
fn uploads_only_on_first_sync_upload_or_invalidation() {
    let ctx = egui::Context::default();
    let mut tiles = GpuTiles::new("t");
    let image = ColorImage::filled([30, 2100], Color32::WHITE);
    let first = uploads(&frame(&ctx, |ui| assert!(tiles.sync(ui.ctx(), &image))));
    assert_eq!(first.len(), 3);
    assert!(uploads(&frame(&ctx, |ui| assert!(tiles.sync(ui.ctx(), &image)))).is_empty(), "resident: nothing uploaded");
    let replaced = uploads(&frame(&ctx, |ui| assert!(tiles.upload(ui.ctx(), &ColorImage::filled([30, 2100], Color32::RED)))));
    assert_eq!(replaced.iter().map(|(id, _, _)| *id).collect::<Vec<_>>(), first.iter().map(|(id, _, _)| *id).collect::<Vec<_>>(), "re-uploaded in place");
    tiles.mark_all_dirty();
    assert_eq!(uploads(&frame(&ctx, |ui| assert!(tiles.sync(ui.ctx(), &image)))).len(), 3);
    assert_eq!(tiles.size(), Some([30, 2100]));
}

/// The owner's `paint_fitted_clipped` through `image_mut` covers exactly the target rect with the
/// tiles (a UI preview box).
#[test]
fn paint_fitted_clipped_covers_the_rect() {
    let ctx = egui::Context::default();
    let mut tiles = GpuTiles::new("t");
    let target = Rect::from_min_size(Pos2::new(20.0, 30.0), Vec2::new(40.0, 400.0));
    let output = frame(&ctx, |ui| {
        assert!(tiles.sync(ui.ctx(), &ColorImage::filled([100, 3000], Color32::WHITE)));
        tiles.image_mut().paint_fitted_clipped(ui.painter(), target, Color32::WHITE);
    });
    let meshes = meshes(&output);
    assert_eq!(meshes.len(), 3);
    let bounds = meshes.iter().flat_map(|mesh| mesh.vertices.iter().map(|v| v.pos)).fold(Rect::NOTHING, |acc, p| acc.union(Rect::from_min_max(p, p)));
    assert_eq!(bounds, target);
}

/// `uploaded` answers `None` for a zero-sized image and a resident tile set otherwise.
#[test]
fn uploaded_rejects_an_empty_image() {
    let ctx = egui::Context::default();
    assert!(GpuTiles::uploaded(&ctx, "t", &ColorImage::filled([0, 5], Color32::WHITE)).is_none());
    let tiles = GpuTiles::uploaded(&ctx, "t", &ColorImage::filled([3, 5], Color32::WHITE));
    assert_eq!(tiles.as_ref().and_then(GpuTiles::size), Some([3, 5]));
    ctx.tex_manager().write().take_delta().clear();
}
