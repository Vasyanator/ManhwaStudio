/*
File: tab/raster_tiles_tests.rs

Purpose:
Tests of the typing canvas's read-only PS raster layer draw (`draw_one_raster_layer`,
`tab/doc_layers.rs`) against a windowless `egui::Context`: the shapes a one-texture-sized layer
emits (affine quad, deform mesh, tint, mask-clipped upload source) are pinned against verbatim
copies of the former single-texture draw, and a layer taller than one GPU texture (the
760x18561 crash) is drawn as tiles no larger than the backend limit, uploaded once and only
re-uploaded after an invalidation.

Notes:
Draws are observed through `FullOutput::shapes`, uploads through `FullOutput::textures_delta`
(egui's font atlas, `TextureId::default()`, is excluded). No file is read or written.
*/

use super::doc_layers::composite_step_tint;
use super::*;
use egui::Mesh;
use ms_models::layer_model::manifest::{DeformRec, TransformRec};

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

/// Runs one frame with the given backend texture limit.
fn frame(ctx: &egui::Context, max_texture_side: usize, mut run: impl FnMut(&mut egui::Ui)) -> Frame {
    let input = egui::RawInput { screen_rect: Some(SCREEN), max_texture_side: Some(max_texture_side), ..Default::default() };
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

/// Every image uploaded in a frame (font atlas excluded), as `(texture, whole?, image)`.
fn uploads(output: &Frame) -> Vec<(egui::TextureId, bool, Arc<ColorImage>)> {
    let mut out: Vec<_> = output
        .0
        .textures_delta
        .set
        .iter()
        .filter(|(id, _)| **id != egui::TextureId::default())
        .flat_map(|(id, deltas)| {
            deltas.iter().map(move |delta| {
                let egui::ImageData::Color(image) = &delta.image;
                (*id, delta.pos.is_none(), Arc::clone(image))
            })
        })
        .collect();
    out.sort_by_key(|(id, _, _)| *id);
    out
}

/// A visible, opaque raster layer of `size` px with every pixel `fill`, placed by `transform`
/// (deformed by `deform` when given), with no texture yet.
fn raster(size: [usize; 2], fill: Color32, transform: TransformRec, deform: Option<DeformRec>) -> TypingRasterLayer {
    TypingRasterLayer {
        uid: "r".into(),
        name: "r".into(),
        visible: true,
        opacity: 1.0,
        transform,
        image: ColorImage::filled(size, fill),
        base_file: String::new(),
        effects: Vec::new(),
        deform,
        mask_clip_enabled: false,
        group_uid: None,
        surface_binding: None,
        clipped_image: None,
        clip_stale: false,
        texture: None,
    }
}

/// A tab state whose page 0 holds exactly `layer`.
fn layer_state(layer: TypingRasterLayer) -> TypingTextOverlayLayer {
    let mut state = TypingTextOverlayLayer::default();
    state.raster_layers_by_page.insert(0, vec![layer]);
    state
}

/// Page 0 of `page_px` page pixels shown at `zoom` with its top-left at scene (5, 7).
fn view(page_px: [f32; 2], zoom: f32) -> PageView {
    PageView { page_idx: 0, image_rect: Rect::from_min_size(Pos2::new(5.0, 7.0), Vec2::new(page_px[0], page_px[1]) * zoom), zoom }
}

/// Draws raster 0 of page 0 in one frame with backend limit `max_side`.
fn draw(ctx: &egui::Context, state: &mut TypingTextOverlayLayer, view: PageView, opacity: f32, max_side: usize) -> Frame {
    frame(ctx, max_side, |ui| state.draw_one_raster_layer(ui.ctx(), ui.painter(), view, 0, opacity))
}

/// Verbatim copy of the former single-texture affine corner math of `draw_one_raster_layer`
/// (top-left, top-right, bottom-right, bottom-left, scene space).
fn former_affine_quad(transform: &TransformRec, size: [usize; 2], view: PageView) -> [Pos2; 4] {
    let (sin_a, cos_a) = transform.rotation.sin_cos();
    let hw = size[0] as f32 * 0.5 * transform.scale;
    let hh = size[1] as f32 * 0.5 * transform.scale;
    let corners = [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)];
    let mut quad = [Pos2::ZERO; 4];
    for (i, (dx, dy)) in corners.iter().enumerate() {
        let rx = dx * cos_a - dy * sin_a;
        let ry = dx * sin_a + dy * cos_a;
        quad[i] = view.scene_from_page_px([transform.cx + rx, transform.cy + ry]);
    }
    quad
}

/// Verbatim copy of the former deform draw (`build_textured_deform_mesh` over the scene-mapped
/// control points): `(position, uv)` of every vertex, row-major, and the index list.
fn former_deform_mesh(deform: &DeformRec, view: PageView) -> (Vec<(Pos2, Pos2)>, Vec<u32>) {
    let (cols, rows) = (deform.cols, deform.rows);
    let mut vertices = Vec::new();
    for row in 0..rows {
        let t = row as f32 / (rows - 1) as f32;
        for col in 0..cols {
            let s = col as f32 / (cols - 1) as f32;
            vertices.push((view.scene_from_page_px(deform.points_px[row * cols + col]), Pos2::new(s, t)));
        }
    }
    let mut indices = Vec::new();
    for row in 0..(rows - 1) {
        for col in 0..(cols - 1) {
            let i0 = (row * cols + col) as u32;
            let i2 = ((row + 1) * cols + col) as u32;
            indices.extend([i0, i0 + 1, i2, i2, i0 + 1, i2 + 1]);
        }
    }
    (vertices, indices)
}

/// A `cols x rows` control grid over `origin + size` (page px), bowed downward in the middle;
/// every coordinate a multiple of 1/64 (exact in f32).
fn bowed_deform(cols: usize, rows: usize, origin: [f32; 2], size: [f32; 2]) -> DeformRec {
    DeformRec { cols, rows, points_px: bowed_grid_points(cols, rows, origin, size) }
}

fn transform(cx: f32, cy: f32, rotation: f32, scale: f32) -> TransformRec {
    TransformRec { cx, cy, rotation, scale }
}

fn bits(pos: Pos2) -> [u32; 2] {
    [pos.x.to_bits(), pos.y.to_bits()]
}

/// An unrotated layer that fits one texture draws the former quad bit for bit: corners TL, TR,
/// BR, BL, uv `(0,0)(1,0)(1,1)(0,1)`, triangles `(0,1,2)(0,2,3)`, every vertex tinted.
#[test]
fn unrotated_affine_layer_draws_the_former_quad_exactly() {
    let ctx = egui::Context::default();
    let place = transform(60.25, 80.5, 0.0, 1.5);
    let mut state = layer_state(raster([40, 30], Color32::WHITE, place, None));
    let view = view([200.0, 300.0], 0.75);
    let output = draw(&ctx, &mut state, view, 1.0, 2048);
    let meshes = meshes(&output);
    assert_eq!(meshes.len(), 1, "a 40x30 layer is one texture");
    let mesh = &meshes[0];
    let expected = former_affine_quad(&place, [40, 30], view);
    assert_eq!(mesh.vertices.iter().map(|v| bits(v.pos)).collect::<Vec<_>>(), expected.map(bits).to_vec());
    let uvs: Vec<Pos2> = mesh.vertices.iter().map(|v| v.uv).collect();
    assert_eq!(uvs, vec![Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0), Pos2::new(1.0, 1.0), Pos2::new(0.0, 1.0)]);
    assert_eq!(mesh.indices, vec![0, 1, 2, 0, 2, 3]);
    assert!(mesh.vertices.iter().all(|v| v.color == Color32::WHITE));
}

/// A rotated layer draws the former quad's footprint within float rounding (the corners now come
/// from the effective-geometry owner `affine_footprint_quad`, whose evaluation order differs from
/// the former private formula in the last bits).
#[test]
fn rotated_affine_layer_draws_the_former_footprint() {
    let ctx = egui::Context::default();
    let place = transform(100.0, 120.0, 0.3, 0.8);
    let mut state = layer_state(raster([50, 70], Color32::WHITE, place, None));
    let view = view([200.0, 300.0], 1.25);
    let output = draw(&ctx, &mut state, view, 1.0, 2048);
    let meshes = meshes(&output);
    assert_eq!(meshes.len(), 1);
    let expected = former_affine_quad(&place, [50, 70], view);
    for (vertex, corner) in meshes[0].vertices.iter().zip(expected) {
        assert!((vertex.pos - corner).length() < 1e-3, "{:?} vs {corner:?}", vertex.pos);
    }
    assert_eq!(meshes[0].indices, vec![0, 1, 2, 0, 2, 3]);
}

/// A deformed layer that fits one texture draws the former control-point mesh bit for bit
/// (positions, uv, triangle order).
#[test]
fn deformed_layer_on_one_texture_draws_the_former_mesh_exactly() {
    let ctx = egui::Context::default();
    let deform = bowed_deform(4, 3, [20.0, 30.0], [120.0, 90.0]);
    let mut state = layer_state(raster([64, 48], Color32::WHITE, transform(80.0, 75.0, 0.0, 1.0), Some(deform.clone())));
    let view = view([200.0, 300.0], 1.5);
    let output = draw(&ctx, &mut state, view, 1.0, 2048);
    let meshes = meshes(&output);
    assert_eq!(meshes.len(), 1);
    let (expected_vertices, expected_indices) = former_deform_mesh(&deform, view);
    let actual: Vec<([u32; 2], [u32; 2])> = meshes[0].vertices.iter().map(|v| (bits(v.pos), bits(v.uv))).collect();
    let expected: Vec<([u32; 2], [u32; 2])> = expected_vertices.iter().map(|(pos, uv)| (bits(*pos), bits(*uv))).collect();
    assert_eq!(actual, expected);
    assert_eq!(meshes[0].indices, expected_indices);
}

/// The composite-step opacity tints every vertex of the affine quad and of the deform mesh.
#[test]
fn step_opacity_tints_every_vertex() {
    let ctx = egui::Context::default();
    let tint = composite_step_tint(0.5);
    let mut affine = layer_state(raster([16, 16], Color32::WHITE, transform(50.0, 50.0, 0.0, 1.0), None));
    let deform = bowed_deform(3, 3, [10.0, 10.0], [60.0, 60.0]);
    let mut deformed = layer_state(raster([16, 16], Color32::WHITE, transform(50.0, 50.0, 0.0, 1.0), Some(deform)));
    let view = view([200.0, 300.0], 1.0);
    for state in [&mut affine, &mut deformed] {
        let output = draw(&ctx, state, view, 0.5, 2048);
        let meshes = meshes(&output);
        assert_eq!(meshes.len(), 1);
        assert!(meshes[0].vertices.iter().all(|v| v.color == tint));
    }
}

/// While a clip applies, the uploaded pixels are the clipped image's, not the display image's.
#[test]
fn a_clipped_layer_uploads_the_clipped_pixels() {
    let ctx = egui::Context::default();
    let mut layer = raster([12, 9], Color32::WHITE, transform(50.0, 50.0, 0.0, 1.0), None);
    layer.clipped_image = Some(ColorImage::filled([12, 9], Color32::RED));
    let mut state = layer_state(layer);
    let output = draw(&ctx, &mut state, view([200.0, 300.0], 1.0), 1.0, 2048);
    let uploads = uploads(&output);
    assert_eq!(uploads.len(), 1);
    let (_, whole, image) = &uploads[0];
    assert!(*whole);
    assert_eq!(image.size, [12, 9]);
    assert!(image.pixels.iter().all(|px| *px == Color32::RED));
}

/// The crash case: a 760x18561 raster (taller than a 16384 GPU texture) under a 2048 backend
/// limit is uploaded as several tiles, none above `EDIT_TILE_SIDE` nor the limit, one mesh each.
#[test]
fn a_layer_taller_than_one_texture_is_drawn_as_tiles_within_the_limit() {
    let ctx = egui::Context::default();
    let mut state = layer_state(raster([760, 18561], Color32::WHITE, transform(400.0, 9300.5, 0.0, 1.0), None));
    let view = view([800.0, 20000.0], 0.03);
    let output = draw(&ctx, &mut state, view, 1.0, 2048);
    let uploads = uploads(&output);
    assert!(uploads.len() > 1, "{} uploads", uploads.len());
    for (_, whole, image) in &uploads {
        assert!(*whole);
        assert!(image.size[0] <= ms_widgets::tiled_image::EDIT_TILE_SIDE && image.size[1] <= ms_widgets::tiled_image::EDIT_TILE_SIDE, "{:?}", image.size);
    }
    let tiles = state.raster_layers_by_page[&0][0].texture.as_ref().map(|tiles| tiles.image().texture().map(|t| t.grid().len()));
    assert_eq!(tiles, Some(Some(uploads.len())), "every tile uploaded once");
    assert_eq!(meshes(&output).len(), uploads.len(), "one quad per tile");
    assert_eq!(state.raster_layers_by_page[&0][0].texture.as_ref().and_then(|tiles| tiles.size()), Some([760, 18561]));
}

/// A resident layer crops and uploads nothing on later draws (no full-image copy per frame);
/// `invalidate_texture` re-uploads every tile on the next draw.
#[test]
fn a_resident_layer_uploads_nothing_until_invalidated() {
    let ctx = egui::Context::default();
    let mut state = layer_state(raster([300, 2500], Color32::WHITE, transform(150.0, 1250.0, 0.0, 1.0), None));
    let view = view([400.0, 3000.0], 0.2);
    let first = uploads(&draw(&ctx, &mut state, view, 1.0, 2048)).len();
    assert_eq!(first, 3, "2500 px tall at 1024 per tile");
    let second = draw(&ctx, &mut state, view, 1.0, 2048);
    assert!(uploads(&second).is_empty(), "nothing cropped or uploaded while resident");
    assert_eq!(meshes(&second).len(), 3, "still drawn");
    if let Some(layer) = state.raster_layers_by_page.get_mut(&0).and_then(|layers| layers.first_mut()) {
        layer.invalidate_texture();
    }
    assert_eq!(uploads(&draw(&ctx, &mut state, view, 1.0, 2048)).len(), 3, "an invalidation re-uploads every tile");
}

/// Neighbouring tiles of an affine layer share their seam corners exactly.
#[test]
fn affine_tiles_meet_at_their_seams() {
    let ctx = egui::Context::default();
    let mut state = layer_state(raster([300, 2500], Color32::WHITE, transform(200.0, 1300.0, 0.4, 0.9), None));
    let output = draw(&ctx, &mut state, view([400.0, 3000.0], 0.2), 1.0, 2048);
    let meshes = meshes(&output);
    assert_eq!(meshes.len(), 3);
    for pair in meshes.windows(2) {
        // Bottom-left / bottom-right of the upper tile are top-left / top-right of the lower one.
        assert_eq!(bits(pair[0].vertices[3].pos), bits(pair[1].vertices[0].pos));
        assert_eq!(bits(pair[0].vertices[2].pos), bits(pair[1].vertices[1].pos));
    }
}

/// A deformed layer spanning several tiles: the seam vertex rows of neighbouring tiles coincide,
/// and every control point is a vertex of some tile.
#[test]
fn deformed_tiles_share_seam_vertices_and_keep_control_points() {
    let ctx = egui::Context::default();
    let deform = bowed_deform(3, 5, [50.0, 100.0], [250.0, 2400.0]);
    let mut state = layer_state(raster([300, 2500], Color32::WHITE, transform(175.0, 1300.0, 0.0, 1.0), Some(deform.clone())));
    let view = view([400.0, 3000.0], 0.25);
    let output = draw(&ctx, &mut state, view, 1.0, 2048);
    let meshes = meshes(&output);
    assert_eq!(meshes.len(), 3);
    for pair in meshes.windows(2) {
        // One tile column spans the whole width, so every vertex row holds the 3 control columns.
        let cols = 3;
        let upper: Vec<[u32; 2]> = pair[0].vertices[pair[0].vertices.len() - cols..].iter().map(|v| bits(v.pos)).collect();
        let lower: Vec<[u32; 2]> = pair[1].vertices[..cols].iter().map(|v| bits(v.pos)).collect();
        assert_eq!(upper, lower, "seam rows coincide");
    }
    let all: Vec<[u32; 2]> = meshes.iter().flat_map(|mesh| mesh.vertices.iter().map(|v| bits(v.pos))).collect();
    for point in &deform.points_px {
        assert!(all.contains(&bits(view.scene_from_page_px(*point))), "control point {point:?} is a vertex");
    }
}

/// The hit-test quad of a raster (`raster_quad_scene`, clockwise) is exactly the drawn quad, for an
/// unrotated and a rotated layer.
#[test]
fn the_hit_test_quad_is_the_drawn_quad() {
    let ctx = egui::Context::default();
    let view = view([200.0, 300.0], 1.25);
    for place in [transform(60.25, 80.5, 0.0, 1.5), transform(100.0, 120.0, 0.3, 0.8)] {
        let mut state = layer_state(raster([50, 70], Color32::WHITE, place, None));
        let output = draw(&ctx, &mut state, view, 1.0, 2048);
        let meshes = meshes(&output);
        assert_eq!(meshes.len(), 1);
        let drawn: Vec<[u32; 2]> = meshes[0].vertices.iter().map(|v| bits(v.pos)).collect();
        assert_eq!(drawn, raster_quad_scene(&place, [50, 70], view).map(bits).to_vec());
    }
}
