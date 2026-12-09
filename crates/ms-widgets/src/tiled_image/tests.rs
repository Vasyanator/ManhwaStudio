/*
File: crates/ms-widgets/src/tiled_image/tests.rs

Purpose:
Contract tests of `tiled_image` against a windowless `egui::Context` (pattern of
`egui-large-image/tests/headless.rs`): mapped paint vs the crate's own paint, the two deform
subdivisions against verbatim copies of the code they replace (PS editor `DeformPatch::new`,
typing `build_textured_deform_mesh`), `TiledImage` sync / rebuild / side cap, and patch uploads
observed as texture deltas. Uploads are observed through `FullOutput::textures_delta` or the
texture manager's pending delta, draws through `FullOutput::shapes`.
*/

use std::cell::Cell;
use std::sync::Arc;

use egui::epaint::Vertex;
use egui::{Color32, ColorImage, Mesh, Pos2, Rect, TextureOptions};

use super::{
    DeformPatch, DeformSubdivision, MAX_PATCH_VERTICES, PatchError, Placement, PreparedTiles, PxRect, SplitError, TileContent, TileGrid,
    TiledImage, TiledTexture, UploadBudget, control_line_index, paint_deformed, paint_mapped,
};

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

/// The textured meshes of a frame (egui's font atlas excluded), in paint order.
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

/// Texture ids that received an upload in a frame, font atlas excluded.
fn uploaded_ids(output: &Frame) -> Vec<egui::TextureId> {
    let mut ids: Vec<_> = output.0.textures_delta.set.keys().copied().filter(|id| *id != egui::TextureId::default()).collect();
    ids.sort();
    ids
}

/// The deltas queued outside a frame since the last call, as `(texture, patch pos, patch size)`;
/// `pos` is `None` for a whole upload. The deltas are discarded (no renderer applies them).
fn queued_deltas(ctx: &egui::Context) -> Vec<(egui::TextureId, Option<[usize; 2]>, [usize; 2])> {
    let mut delta = ctx.tex_manager().write().take_delta();
    let mut out: Vec<_> = delta
        .set
        .iter()
        .filter(|(id, _)| **id != egui::TextureId::default())
        .flat_map(|(id, deltas)| deltas.iter().map(move |d| (*id, d.pos, d.image.size())))
        .collect();
    out.sort_by_key(|(id, pos, _)| (*id, *pos));
    delta.clear();
    out
}

fn grid(size: [usize; 2], side: usize) -> TileGrid {
    match TileGrid::new(size, side) {
        Ok(grid) => grid,
        Err(error) => panic!("test grid {size:?}/{side}: {error}"),
    }
}

/// A `TiledTexture` over `size` at `side` with every tile uploaded (solid white), inside a frame.
fn uploaded_texture(ctx: &egui::Context, size: [usize; 2], side: usize) -> TiledTexture {
    let mut texture = match TiledTexture::new(grid(size, side), "tiled_image_test", TextureOptions::LINEAR) {
        Ok(texture) => texture,
        Err(error) => panic!("test texture: {error}"),
    };
    let mut source = |_: &TileGrid, _: usize, rect: PxRect| {
        TileContent::Image(Arc::new(ColorImage::filled([rect.width, rect.height], Color32::WHITE)))
    };
    let _frame = frame(ctx, 2048, |_| {
        let report = texture.upload(ctx, &mut source, &mut UploadBudget::unlimited(), super::UploadScope::All);
        assert_eq!(report.uploaded, texture.grid().len());
    });
    texture
}

/// `(pos, uv)` of a mesh's vertices, sorted, for order-independent geometry comparison.
fn sorted_vertices(mesh: &Mesh) -> Vec<[u32; 4]> {
    let mut out: Vec<_> = mesh.vertices.iter().map(|v| [v.pos.x.to_bits(), v.pos.y.to_bits(), v.uv.x.to_bits(), v.uv.y.to_bits()]).collect();
    out.sort_unstable();
    out
}

// ---------------------------------------------------------------------------------------------
// paint_mapped
// ---------------------------------------------------------------------------------------------

/// With the scaled map written out (exact arithmetic: integer pixels, scale 2), `paint_mapped`
/// draws the same tiles, with the same textures and the same corner positions and uvs, as the
/// crate's axis-aligned `paint`.
#[test]
fn paint_mapped_with_a_scaled_map_matches_the_crate_paint() {
    let ctx = egui::Context::default();
    let mut texture = uploaded_texture(&ctx, [10, 7], 4); // 3 x 2 tiles
    let placement = Placement::scaled(Pos2::new(10.0, 20.0), 2.0);
    let reference = frame(&ctx, 2048, |ui| {
        texture.paint(ui.painter(), placement, SCREEN, Color32::WHITE);
    });
    let mapped = frame(&ctx, 2048, |ui| {
        let report = paint_mapped(&mut texture, ui.painter(), |p| Pos2::new(10.0 + p.x * 2.0, 20.0 + p.y * 2.0), Some(SCREEN), Color32::WHITE);
        assert_eq!((report.drawn, report.missing), (6, 0));
    });
    let (reference, mapped) = (meshes(&reference), meshes(&mapped));
    assert_eq!(reference.len(), 6);
    assert_eq!(mapped.len(), reference.len());
    for (a, b) in reference.iter().zip(&mapped) {
        assert_eq!(a.texture_id, b.texture_id, "same tile order");
        assert_eq!(sorted_vertices(a), sorted_vertices(b));
        assert_eq!(b.indices, vec![0, 1, 2, 0, 2, 3], "PS editor quad triangulation");
    }
    assert!(texture.last_painted_frame().is_some());
}

/// `cull: None` draws every resident tile even off screen; a cull rect missing every tile draws
/// nothing; a tile without a texture is counted missing.
#[test]
fn paint_mapped_culls_and_counts_missing_tiles() {
    let ctx = egui::Context::default();
    let mut texture = uploaded_texture(&ctx, [8, 4], 4); // 2 tiles
    let far = |p: Pos2| Pos2::new(p.x + 5000.0, p.y);
    let all = frame(&ctx, 2048, |ui| {
        assert_eq!(paint_mapped(&mut texture, ui.painter(), far, None, Color32::WHITE).drawn, 2);
    });
    assert_eq!(meshes(&all).len(), 2);
    let none = frame(&ctx, 2048, |ui| {
        assert_eq!(paint_mapped(&mut texture, ui.painter(), far, Some(SCREEN), Color32::WHITE).drawn, 0);
    });
    assert!(meshes(&none).is_empty());
    texture.drop_tile(1);
    let _partial = frame(&ctx, 2048, |ui| {
        let report = paint_mapped(&mut texture, ui.painter(), |p| p, Some(SCREEN), Color32::WHITE);
        assert_eq!((report.drawn, report.missing), (1, 1));
    });
}

// ---------------------------------------------------------------------------------------------
// Deform: shared test sampler
// ---------------------------------------------------------------------------------------------

/// The typing fixture `bowed_grid_points` (copied verbatim from `ms-tab-typing`
/// `tab/mesh_geometry.rs`): a control grid bowed downward in the middle, multiples of 1/64.
fn bowed_grid_points(cols: usize, rows: usize, origin: [f32; 2], size: [f32; 2]) -> Vec<[f32; 2]> {
    let mut points = Vec::with_capacity(cols * rows);
    for row in 0..rows {
        for col in 0..cols {
            let tu = col as f32 / (cols - 1) as f32;
            let tv = row as f32 / (rows - 1) as f32;
            let bow = 4.0 * tu * (1.0 - tu) * size[1] * 0.25;
            let quantize = |v: f32| (v * 64.0).round() / 64.0;
            points.push([quantize(origin[0] + size[0] * tu), quantize(origin[1] + size[1] * tv + bow)]);
        }
    }
    points
}

/// Bilinear sample of a control grid, operation for operation `ms_models` `MeshGrid::sample`.
fn bilinear(points: &[[f32; 2]], cols: usize, rows: usize, tu: f32, tv: f32) -> [f32; 2] {
    let u = tu.clamp(0.0, 1.0) * (cols - 1) as f32;
    let v = tv.clamp(0.0, 1.0) * (rows - 1) as f32;
    let col0 = u.floor().clamp(0.0, (cols - 2) as f32) as usize;
    let row0 = v.floor().clamp(0.0, (rows - 2) as f32) as usize;
    let col1 = (col0 + 1).min(cols - 1);
    let row1 = (row0 + 1).min(rows - 1);
    let local_u = (u - col0 as f32).clamp(0.0, 1.0);
    let local_v = (v - row0 as f32).clamp(0.0, 1.0);
    let at = |col: usize, row: usize| points[row * cols + col];
    let (p00, p10, p11, p01) = (at(col0, row0), at(col1, row0), at(col1, row1), at(col0, row1));
    let top = [p00[0] + (p10[0] - p00[0]) * local_u, p00[1] + (p10[1] - p00[1]) * local_u];
    let bottom = [p01[0] + (p11[0] - p01[0]) * local_u, p01[1] + (p11[1] - p01[1]) * local_u];
    [top[0] + (bottom[0] - top[0]) * local_v, top[1] + (bottom[1] - top[1]) * local_v]
}

/// The bilinear sampler snapped to the control points on exact control lines (what a typing
/// consumer passes to stay bit-identical to drawing the control grid).
fn snapped(points: &[[f32; 2]], cols: usize, rows: usize, u: f32, v: f32) -> [f32; 2] {
    match (control_line_index(u, cols), control_line_index(v, rows)) {
        (Some(col), Some(row)) => points[row * cols + col],
        _ => bilinear(points, cols, rows, u, v),
    }
}

// ---------------------------------------------------------------------------------------------
// Deform: Uniform == PS editor
// ---------------------------------------------------------------------------------------------

/// The PS editor's former private `DeformPatch` (formerly `ms-tab-ps-editor/src/layer_render.rs`,
/// replaced by this module), copied verbatim with
/// the `MeshGrid` replaced by a sampler closure: `(cols, rows, vertices, local uvs, triangles)`.
#[allow(clippy::type_complexity)] // A test oracle's flat tuple, compared field by field.
fn ps_oracle(
    sample: impl Fn(f32, f32) -> [f32; 2],
    grid_size: [usize; 2],
    u_range: [f32; 2],
    v_range: [f32; 2],
) -> (usize, usize, Vec<([f32; 2], [f32; 2])>, Vec<[f32; 2]>, Vec<[usize; 3]>) {
    fn uu_lerp(a: f32, b: f32, t: f32) -> f32 {
        a + (b - a) * t
    }
    let [gc, gr] = grid_size;
    let cols = ((gc as f32 * (u_range[1] - u_range[0])).ceil() as usize).max(1) + 1;
    let rows = ((gr as f32 * (v_range[1] - v_range[0])).ceil() as usize).max(1) + 1;
    let mut vertices = Vec::with_capacity(cols * rows);
    for ir in 0..rows {
        let v = uu_lerp(v_range[0], v_range[1], ir as f32 / (rows - 1) as f32);
        for ic in 0..cols {
            let u = uu_lerp(u_range[0], u_range[1], ic as f32 / (cols - 1) as f32);
            vertices.push((sample(u, v), [u, v]));
        }
    }
    let local = (0..cols * rows).map(|index| {
        let (ic, ir) = (index % cols, index / cols);
        [ic as f32 / (cols - 1) as f32, ir as f32 / (rows - 1) as f32]
    });
    let triangles = (0..rows - 1).flat_map(|ir| {
        (0..cols - 1).flat_map(move |ic| {
            let i0 = ir * cols + ic;
            let i2 = (ir + 1) * cols + ic;
            [[i0, i0 + 1, i2], [i2, i0 + 1, i2 + 1]]
        })
    });
    (cols, rows, vertices, local.collect(), triangles.collect())
}

/// `Uniform` reproduces the PS editor's patch bit for bit over whole and partial (tile) ranges.
#[test]
fn uniform_subdivision_reproduces_the_ps_editor_patch() {
    let points = [[10.5, 20.25], [40.0, 18.0], [80.75, 15.0], [5.0, 60.5], [41.0, 66.0], [90.0, 70.0]];
    let sample = |u: f32, v: f32| bilinear(&points, 3, 2, u, v);
    let ranges: [([f32; 2], [f32; 2]); 4] = [
        ([0.0, 1.0], [0.0, 1.0]),
        ([0.0, 0.5], [0.25, 1.0]),
        ([1024.0 / 2500.0, 2048.0 / 2500.0], [0.0, 1024.0 / 18561.0]),
        ([2048.0 / 2500.0, 1.0], [18432.0 / 18561.0, 1.0]),
    ];
    for density in [[3, 2], [7, 5], [1, 1]] {
        for (u_range, v_range) in ranges {
            let (cols, rows, vertices, local, triangles) = ps_oracle(sample, density, u_range, v_range);
            let patch = DeformPatch::new(DeformSubdivision::Uniform { density }, u_range, v_range, sample);
            let Some(patch) = patch else { panic!("valid patch {density:?} {u_range:?} {v_range:?}") };
            assert_eq!((patch.cols(), patch.rows()), (cols, rows));
            assert_eq!(patch.vertices(), vertices.as_slice(), "{density:?} {u_range:?} {v_range:?}");
            let ours: Vec<_> = (0..cols * rows).filter_map(|i| patch.local_uv(i)).collect();
            assert_eq!(ours, local);
            assert_eq!(patch.triangles().collect::<Vec<_>>(), triangles);
        }
    }
}

/// The PS editor's golden expectation (the `ms-tab-ps-editor` test
/// `deformed_layer_vertices_come_from_the_shared_mesh_sampler`): a 3x2 deform grid over the whole
/// image is drawn with 4x3 vertices sampled at `(col / 3, row / 2)`.
#[test]
fn uniform_whole_range_samples_the_ps_golden_parameters() {
    let points = [[10.5, 20.25], [40.0, 18.0], [80.75, 15.0], [5.0, 60.5], [41.0, 66.0], [90.0, 70.0]];
    let sample = |u: f32, v: f32| bilinear(&points, 3, 2, u, v);
    let Some(patch) = DeformPatch::new(DeformSubdivision::Uniform { density: [3, 2] }, [0.0, 1.0], [0.0, 1.0], sample) else {
        panic!("valid 3x2 patch");
    };
    let mut expected = Vec::new();
    for row in 0..3 {
        for col in 0..4 {
            let uv = [col as f32 / 3.0, row as f32 / 2.0];
            expected.push((sample(uv[0], uv[1]), uv));
        }
    }
    assert_eq!(patch.vertices(), expected.as_slice());
}

// ---------------------------------------------------------------------------------------------
// Deform: ControlLines == typing
// ---------------------------------------------------------------------------------------------

/// The typing tab's `build_textured_deform_mesh` (`ms-tab-typing/src/tab/mesh_geometry.rs`),
/// copied verbatim.
fn typing_oracle(texture_id: egui::TextureId, mesh_scene: &[Pos2], cols: usize, rows: usize, tint: Color32) -> Option<Mesh> {
    if cols < 2 || rows < 2 || mesh_scene.len() != cols.saturating_mul(rows) {
        return None;
    }
    let mut mesh = Mesh::with_texture(texture_id);
    mesh.reserve_vertices(mesh_scene.len());
    mesh.reserve_triangles((cols - 1) * (rows - 1) * 2);
    for row in 0..rows {
        let t = row as f32 / (rows - 1) as f32;
        for col in 0..cols {
            let s = col as f32 / (cols - 1) as f32;
            mesh.vertices.push(Vertex { pos: mesh_scene[row * cols + col], uv: Pos2::new(s, t), color: tint });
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

/// On a one-tile image, `paint_deformed(ControlLines)` with a control-snapped sampler emits
/// exactly the typing tab's deform mesh: same vertices (positions, uvs, colour) and indices.
#[test]
fn control_lines_on_one_tile_reproduce_the_typing_mesh() {
    let ctx = egui::Context::default();
    let mut texture = uploaded_texture(&ctx, [64, 32], 1024);
    let tint = Color32::from_white_alpha(128);
    for (cols, rows) in [(2, 2), (4, 3), (7, 5)] {
        let points = bowed_grid_points(cols, rows, [12.0, 30.0], [300.0, 520.0]);
        let to_screen = |p: [f32; 2]| Pos2::new(p[0] * 0.75 + 3.0, p[1] * 0.75 - 1.5);
        let scene: Vec<Pos2> = points.iter().map(|p| to_screen(*p)).collect();
        let output = frame(&ctx, 2048, |ui| {
            let report = paint_deformed(
                &mut texture,
                ui.painter(),
                DeformSubdivision::ControlLines { counts: [cols, rows] },
                |u, v| to_screen(snapped(&points, cols, rows, u, v)),
                None,
                tint,
            );
            assert_eq!(report.drawn, 1);
        });
        let drawn = meshes(&output);
        assert_eq!(drawn.len(), 1);
        let Some(expected) = typing_oracle(drawn[0].texture_id, &scene, cols, rows, tint) else { panic!("valid grid") };
        assert_eq!(drawn[0].vertices, expected.vertices, "{cols}x{rows}");
        assert_eq!(drawn[0].indices, expected.indices, "{cols}x{rows}");
    }
}

/// Split across tiles, neighbouring patches share their seam vertices exactly, and every control
/// line inside a tile's range is a vertex line of that tile.
#[test]
fn control_lines_across_tiles_share_seams_and_keep_control_lines() {
    let (cols, rows) = (5, 4);
    let points = bowed_grid_points(cols, rows, [0.0, 0.0], [760.0, 18561.0]);
    let sample = |u: f32, v: f32| snapped(&points, cols, rows, u, v);
    let size = [760_f32, 18561.0];
    let tile = 1024_f32;
    let subdivision = DeformSubdivision::ControlLines { counts: [cols, rows] };
    let v_edges: Vec<f32> = (0..=18).map(|i| (i as f32 * tile).min(size[1])).collect();
    let mut patches = Vec::new();
    for pair in v_edges.windows(2) {
        let v_range = [pair[0] / size[1], pair[1] / size[1]];
        let Some(patch) = DeformPatch::new(subdivision, [0.0, 1.0], v_range, sample) else { panic!("valid patch {v_range:?}") };
        for k in 0..rows {
            let t = k as f32 / (rows - 1) as f32;
            if t >= v_range[0] && t <= v_range[1] {
                assert!(patch.vertices().iter().any(|(_, uv)| uv[1] == t), "control row {k} inside {v_range:?}");
            }
        }
        patches.push(patch);
    }
    for pair in patches.windows(2) {
        let (upper, lower) = (&pair[0], &pair[1]);
        let bottom = &upper.vertices()[(upper.rows() - 1) * upper.cols()..];
        let top = &lower.vertices()[..lower.cols()];
        assert_eq!(bottom, top, "seam vertices coincide");
        assert!(upper.local_uv(upper.vertices().len() - 1).is_some_and(|uv| uv[1] == 1.0));
        assert!(lower.local_uv(0).is_some_and(|uv| uv[1] == 0.0));
    }
}

/// Two tiles drawn through `paint_deformed` give two meshes whose shared border vertices match.
#[test]
fn paint_deformed_draws_one_mesh_per_resident_tile() {
    let ctx = egui::Context::default();
    let mut texture = uploaded_texture(&ctx, [64, 32], 40); // 2 x 1 tiles
    let points = bowed_grid_points(4, 3, [0.0, 0.0], [64.0, 32.0]);
    let output = frame(&ctx, 2048, |ui| {
        let report = paint_deformed(
            &mut texture,
            ui.painter(),
            DeformSubdivision::ControlLines { counts: [4, 3] },
            |u, v| {
                let p = snapped(&points, 4, 3, u, v);
                Pos2::new(p[0], p[1])
            },
            Some(SCREEN),
            Color32::WHITE,
        );
        assert_eq!((report.drawn, report.missing), (2, 0));
    });
    let drawn = meshes(&output);
    assert_eq!(drawn.len(), 2);
    let right_edge: Vec<Pos2> = drawn[0].vertices.iter().filter(|v| v.uv.x == 1.0).map(|v| v.pos).collect();
    let left_edge: Vec<Pos2> = drawn[1].vertices.iter().filter(|v| v.uv.x == 0.0).map(|v| v.pos).collect();
    assert!(!right_edge.is_empty());
    assert_eq!(right_edge, left_edge);
}

/// Invalid subdivisions and ranges answer `None`, never panic or allocate without bound.
#[test]
fn deform_patch_rejects_invalid_input() {
    let sample = |u: f32, v: f32| [u, v];
    let whole = [0.0, 1.0];
    let uniform = |density| DeformPatch::new(DeformSubdivision::Uniform { density }, whole, whole, sample);
    let lines = |counts| DeformPatch::new(DeformSubdivision::ControlLines { counts }, whole, whole, sample);
    assert!(uniform([0, 2]).is_none());
    assert!(uniform([usize::MAX, 2]).is_none());
    assert!(uniform([MAX_PATCH_VERTICES, MAX_PATCH_VERTICES]).is_none());
    assert!(lines([1, 2]).is_none());
    assert!(lines([2, usize::MAX]).is_none());
    for range in [[0.5, 0.5], [0.6, 0.4], [f32::NAN, 1.0], [0.0, f32::INFINITY]] {
        assert!(DeformPatch::new(DeformSubdivision::Uniform { density: [2, 2] }, range, whole, sample).is_none());
        assert!(DeformPatch::new(DeformSubdivision::ControlLines { counts: [2, 2] }, whole, range, sample).is_none());
    }
    let Some(patch) = lines([2, 2]) else { panic!("valid 2x2") };
    assert_eq!(patch.local_uv(4), None, "out-of-range vertex");
    assert_eq!(patch.triangles().count(), 2);
}

#[test]
fn control_line_index_finds_exact_lines_only() {
    for count in [2, 3, 7, 11] {
        for k in 0..count {
            assert_eq!(control_line_index(k as f32 / (count - 1) as f32, count), Some(k));
        }
    }
    assert_eq!(control_line_index(0.5, 2), None);
    assert_eq!(control_line_index(0.3, 3), None);
    assert_eq!(control_line_index(f32::NAN, 3), None);
    assert_eq!(control_line_index(1.5, 3), None);
    assert_eq!(control_line_index(0.0, 1), None);
}

// ---------------------------------------------------------------------------------------------
// TiledImage
// ---------------------------------------------------------------------------------------------

/// A 1 x (3 * side + 1) image is four tiles; a sync uploads them all, a dirty pixel re-crops one
/// tile only, a clean sync crops nothing, and a size change rebuilds the grid.
#[test]
fn sync_crops_only_pending_tiles_and_rebuilds_on_resize() {
    let ctx = egui::Context::default();
    let mut image = TiledImage::new("tiled_image_sync", TextureOptions::NEAREST, 4);
    let pixels = ColorImage::filled([1, 13], Color32::RED);
    let first = frame(&ctx, 2048, |_| {
        let Ok(report) = image.sync(&ctx, &pixels, &mut UploadBudget::unlimited()) else { panic!("valid grid") };
        assert_eq!((report.uploaded, report.bytes), (4, 13 * 4));
    });
    assert_eq!(uploaded_ids(&first).len(), 4);
    assert_eq!(image.size(), Some([1, 13]));
    assert_eq!(image.resident_bytes(), 13 * 4);

    image.mark_dirty(PxRect::new(0, 5, 1, 1));
    let asked = Cell::new(0);
    let mut source = |_: &TileGrid, _: usize, rect: PxRect| {
        asked.set(asked.get() + 1);
        TileContent::Image(Arc::new(ColorImage::filled([rect.width, rect.height], Color32::BLUE)))
    };
    let second = frame(&ctx, 2048, |_| {
        let Ok(report) = image.sync_with(&ctx, [1, 13], &mut source, &mut UploadBudget::unlimited()) else { panic!("valid grid") };
        assert_eq!((report.uploaded, report.bytes), (1, 4 * 4));
    });
    assert_eq!(asked.get(), 1, "only the dirty tile is asked for");
    assert_eq!(uploaded_ids(&second).len(), 1);
    let _clean = frame(&ctx, 2048, |_| {
        let Ok(report) = image.sync_with(&ctx, [1, 13], &mut source, &mut UploadBudget::unlimited()) else { panic!("valid grid") };
        assert_eq!(report.uploaded, 0);
    });
    assert_eq!(asked.get(), 1);

    let resized = ColorImage::filled([1, 9], Color32::RED);
    let _third = frame(&ctx, 2048, |_| {
        let Ok(report) = image.sync(&ctx, &resized, &mut UploadBudget::unlimited()) else { panic!("valid grid") };
        assert_eq!(report.uploaded, 3, "a new size rebuilds every tile");
    });
    assert_eq!(image.size(), Some([1, 9]));
}

/// The tile side is capped by the backend's maximum texture side, so a long image never needs a
/// texture side above the limit; a budget spreads the upload over frames. (A headless context
/// cannot go below 1024: egui's font atlas asserts that size.)
#[test]
fn sync_caps_the_tile_side_at_the_backend_limit() {
    let ctx = egui::Context::default();
    let mut image = TiledImage::new("tiled_image_cap", TextureOptions::LINEAR, 2048);
    let pixels = ColorImage::filled([2500, 1], Color32::GREEN);
    let _first = frame(&ctx, 1024, |_| {
        let Ok(report) = image.sync(&ctx, &pixels, &mut UploadBudget::tiles_only(2)) else { panic!("valid grid") };
        assert_eq!((report.uploaded, report.deferred_by_budget), (2, 1));
    });
    assert_eq!(image.texture().map(|t| t.grid().tile_side()), Some(1024));
    let _second = frame(&ctx, 1024, |_| {
        let Ok(report) = image.sync(&ctx, &pixels, &mut UploadBudget::tiles_only(2)) else { panic!("valid grid") };
        assert_eq!(report.uploaded, 1);
    });
    // A backend with a larger limit rebuilds the grid at the preferred side.
    let _third = frame(&ctx, 4096, |_| {
        let Ok(report) = image.sync(&ctx, &pixels, &mut UploadBudget::unlimited()) else { panic!("valid grid") };
        assert_eq!(report.uploaded, 2);
    });
    assert_eq!(image.texture().map(|t| t.grid().tile_side()), Some(2048));
}

/// Zero-sized images drop the textures; a zero tile side is a returned error, not a panic.
#[test]
fn sync_handles_empty_images_and_grid_errors() {
    let ctx = egui::Context::default();
    let mut image = TiledImage::new("tiled_image_empty", TextureOptions::LINEAR, 4);
    let _first = frame(&ctx, 2048, |_| {
        assert!(image.sync(&ctx, &ColorImage::filled([5, 5], Color32::RED), &mut UploadBudget::unlimited()).is_ok());
        assert_eq!(image.sync(&ctx, &ColorImage::filled([0, 5], Color32::RED), &mut UploadBudget::unlimited()), Ok(Default::default()));
    });
    assert_eq!((image.size(), image.resident_bytes()), (None, 0));
    let mut zero = TiledImage::new("tiled_image_zero_side", TextureOptions::LINEAR, 0);
    let _second = frame(&ctx, 2048, |_| {
        assert_eq!(zero.sync(&ctx, &ColorImage::filled([5, 5], Color32::RED), &mut UploadBudget::unlimited()), Err(super::GridError::ZeroTileSide));
    });
    assert_eq!(zero.size(), None);
}

/// Prepared tiles upload by reference on their own grid.
#[test]
fn sync_prepared_uses_the_prepared_grid() {
    let ctx = egui::Context::default();
    let mut image = TiledImage::new("tiled_image_prepared", TextureOptions::LINEAR, 1024);
    let Ok(mut prepared) = PreparedTiles::from_color_image(&ColorImage::filled([9, 5], Color32::RED), 4) else { panic!("valid split") };
    let _frame = frame(&ctx, 2048, |_| {
        let Ok(report) = image.sync_prepared(&ctx, &mut prepared, &mut UploadBudget::unlimited()) else { panic!("valid grid") };
        assert_eq!(report.uploaded, 6);
    });
    assert_eq!(image.texture().map(|t| *t.grid()), Some(*prepared.grid()));
}

/// `patch` uploads `rect ∩ tile` as a partial delta into resident tiles only, at tile-local
/// positions; tiles without a texture are left alone. Bad input is an error and uploads nothing.
#[test]
fn patch_updates_only_resident_tiles_in_place() {
    let ctx = egui::Context::default();
    let mut image = TiledImage::new("tiled_image_patch", TextureOptions::LINEAR, 4);
    let pixels = ColorImage::filled([8, 4], Color32::RED); // 2 x 1 tiles
    assert_eq!(image.patch(&pixels, PxRect::new(0, 0, 1, 1)), Ok(()), "nothing to patch before a sync");
    let _first = frame(&ctx, 2048, |_| {
        let Ok(report) = image.sync(&ctx, &pixels, &mut UploadBudget::tiles_only(1)) else { panic!("valid grid") };
        assert_eq!(report.uploaded, 1);
    });
    let Some(tile0) = image.texture().and_then(|t| t.texture(0)).map(egui::TextureHandle::id) else { panic!("tile 0 resident") };
    queued_deltas(&ctx);

    assert_eq!(image.patch(&pixels, PxRect::new(2, 1, 4, 2)), Ok(()));
    assert_eq!(queued_deltas(&ctx), vec![(tile0, Some([2, 1]), [2, 2])], "only the resident tile, as a partial delta");

    let _second = frame(&ctx, 2048, |_| {
        let Ok(report) = image.sync(&ctx, &pixels, &mut UploadBudget::unlimited()) else { panic!("valid grid") };
        assert_eq!(report.uploaded, 1);
    });
    let Some(tile1) = image.texture().and_then(|t| t.texture(1)).map(egui::TextureHandle::id) else { panic!("tile 1 resident") };
    queued_deltas(&ctx);
    assert_eq!(image.patch(&pixels, PxRect::new(3, 0, 2, 4)), Ok(()));
    let mut expected = vec![(tile0, Some([3, 0]), [1, 4]), (tile1, Some([0, 0]), [1, 4])];
    expected.sort_by_key(|(id, pos, _)| (*id, *pos));
    assert_eq!(queued_deltas(&ctx), expected);

    assert_eq!(image.patch(&pixels, PxRect::new(3, 0, 0, 4)), Ok(()), "empty rect");
    assert_eq!(image.patch(&pixels, PxRect::new(100, 100, 0, 0)), Ok(()), "empty rect outside the image");
    assert_eq!(
        image.patch(&ColorImage::filled([4, 8], Color32::RED), PxRect::new(0, 0, 1, 1)),
        Err(PatchError::SizeMismatch { expected: [8, 4], actual: [4, 8] })
    );
    let outside = PxRect::new(6, 2, 4, 4);
    assert_eq!(image.patch(&pixels, outside), Err(PatchError::Split(SplitError::RectOutOfBounds { rect: outside, image_size: [8, 4] })));
    let broken = ColorImage { size: [8, 4], source_size: egui::Vec2::new(8.0, 4.0), pixels: vec![Color32::RED; 3] };
    assert!(matches!(image.patch(&broken, PxRect::new(0, 0, 8, 4)), Err(PatchError::Split(SplitError::BufferLength { .. }))));
    assert!(queued_deltas(&ctx).is_empty(), "errors upload nothing");
}

/// `paint_fitted` draws the whole image over a rect; nothing before the first sync.
#[test]
fn paint_fitted_draws_every_tile_over_the_rect() {
    let ctx = egui::Context::default();
    let mut image = TiledImage::new("tiled_image_fitted", TextureOptions::LINEAR, 4);
    let _before = frame(&ctx, 2048, |ui| {
        assert_eq!(image.paint_fitted(ui.painter(), SCREEN, SCREEN, Color32::WHITE).drawn, 0);
    });
    let _sync = frame(&ctx, 2048, |_| {
        assert!(image.sync(&ctx, &ColorImage::filled([8, 8], Color32::RED), &mut UploadBudget::unlimited()).is_ok());
    });
    let output = frame(&ctx, 2048, |ui| {
        assert_eq!(image.paint_fitted(ui.painter(), Rect::from_min_size(Pos2::ZERO, egui::vec2(80.0, 80.0)), SCREEN, Color32::WHITE).drawn, 4);
    });
    assert_eq!(meshes(&output).len(), 4);
    assert!(image.last_painted_frame().is_some());
    image.clear();
    assert_eq!(image.size(), None);
}

/// A patch into a tile the source answered `Empty` for (no texture, not pending) marks it dirty,
/// so the next sync asks the source for it again; resident tiles still take a partial delta.
#[test]
fn patch_marks_known_empty_tiles_for_the_next_sync() {
    let ctx = egui::Context::default();
    let mut image = TiledImage::new("tiled_image_patch_empty", TextureOptions::LINEAR, 4);
    let pixels = ColorImage::filled([8, 4], Color32::RED); // 2 x 1 tiles
    let asked = Cell::new(Vec::new());
    let mut source = |_: &TileGrid, index: usize, rect: PxRect| {
        let mut seen = asked.take();
        seen.push(index);
        asked.set(seen);
        if index == 1 { TileContent::Empty } else { TileContent::Image(Arc::new(ColorImage::filled([rect.width, rect.height], Color32::RED))) }
    };
    let _first = frame(&ctx, 2048, |_| {
        assert!(image.sync_with(&ctx, [8, 4], &mut source, &mut UploadBudget::unlimited()).is_ok());
    });
    assert_eq!(asked.take(), vec![0, 1]);
    assert_eq!(image.texture().map(|t| (t.resident_tiles(), t.pending_tiles())), Some((1, 0)), "tile 1 known empty");
    let Some(tile0) = image.texture().and_then(|t| t.texture(0)).map(egui::TextureHandle::id) else { panic!("tile 0 resident") };
    queued_deltas(&ctx);

    assert_eq!(image.patch(&pixels, PxRect::new(3, 1, 3, 2)), Ok(()));
    assert_eq!(queued_deltas(&ctx), vec![(tile0, Some([3, 1]), [1, 2])], "the resident tile takes its part in place");
    assert_eq!(image.texture().map(TiledTexture::pending_tiles), Some(1), "the known-empty tile is pending again");
    let _second = frame(&ctx, 2048, |_| {
        assert!(image.sync_with(&ctx, [8, 4], &mut source, &mut UploadBudget::unlimited()).is_ok());
    });
    assert_eq!(asked.take(), vec![1], "only the patched empty tile is asked for again");
}

/// The log-once policy: a grid error is answered `None` and latched with the textures dropped;
/// the same geometry is then skipped without a new log line; a different geometry is tried
/// afresh (one line if it fails too, the latch cleared if it succeeds); `clear` resets the latch.
#[test]
fn logged_sync_latches_a_grid_error_per_geometry() {
    let ctx = egui::Context::default();
    let mut image = TiledImage::new("tiled_image_logged", TextureOptions::LINEAR, 1);
    let logged = Cell::new(0);
    let what = || {
        logged.set(logged.get() + 1);
        "the test image".to_owned()
    };
    let mut source = |_: &TileGrid, _: usize, rect: PxRect| TileContent::Image(Arc::new(ColorImage::filled([rect.width, rect.height], Color32::RED)));
    let too_many = [super::MAX_TILES + 1, 1];
    let _first = frame(&ctx, 2048, |_| {
        assert!(image.sync_with_logged(&ctx, [4, 1], &mut source, &mut UploadBudget::unlimited(), what).is_some());
        assert_eq!(image.resident_bytes(), 16);
        assert_eq!(image.sync_with_logged(&ctx, too_many, &mut source, &mut UploadBudget::unlimited(), what), None);
        assert_eq!(image.sync_with_logged(&ctx, too_many, &mut source, &mut UploadBudget::unlimited(), what), None);
    });
    assert_eq!(logged.get(), 1, "one line per failed geometry");
    assert!(image.is_failed());
    assert_eq!((image.size(), image.resident_bytes()), (None, 0), "textures dropped");

    let _second = frame(&ctx, 2048, |_| {
        assert_eq!(image.sync_with_logged(&ctx, [usize::MAX, 2], &mut source, &mut UploadBudget::unlimited(), what), None);
    });
    assert_eq!(logged.get(), 2, "another failing geometry is tried afresh and logged once");
    let _third = frame(&ctx, 2048, |_| {
        let Some(report) = image.sync_with_logged(&ctx, [3, 1], &mut source, &mut UploadBudget::unlimited(), what) else { panic!("a valid geometry is tried afresh") };
        assert_eq!(report.uploaded, 3);
    });
    assert!(!image.is_failed(), "a different geometry cleared the latch");

    let _fourth = frame(&ctx, 2048, |_| {
        assert_eq!(image.sync_with_logged(&ctx, too_many, &mut source, &mut UploadBudget::unlimited(), what), None);
    });
    assert_eq!(logged.get(), 3, "a new failure after recovery is logged again");
    image.clear();
    assert!(!image.is_failed(), "clear resets the latch");
    let _fifth = frame(&ctx, 2048, |_| {
        assert_eq!(image.sync_with_logged(&ctx, too_many, &mut source, &mut UploadBudget::unlimited(), what), None);
    });
    assert_eq!(logged.get(), 4);
}

/// `sync_logged` and `sync_prepared_logged` follow the same policy as `sync_with_logged`.
#[test]
fn logged_sync_and_prepared_sync_answer_reports() {
    let ctx = egui::Context::default();
    let mut zero = TiledImage::new("tiled_image_logged_zero", TextureOptions::LINEAR, 0);
    let mut image = TiledImage::new("tiled_image_logged_ok", TextureOptions::LINEAR, 4);
    let Ok(mut prepared) = PreparedTiles::from_color_image(&ColorImage::filled([9, 5], Color32::RED), 4) else { panic!("valid split") };
    let mut prepared_image = TiledImage::new("tiled_image_logged_prepared", TextureOptions::LINEAR, 1024);
    let logged = Cell::new(0);
    let what = || {
        logged.set(logged.get() + 1);
        "image".to_owned()
    };
    let _frame = frame(&ctx, 2048, |_| {
        let pixels = ColorImage::filled([5, 5], Color32::RED);
        assert_eq!(zero.sync_logged(&ctx, &pixels, &mut UploadBudget::unlimited(), what), None);
        assert_eq!(zero.sync_logged(&ctx, &pixels, &mut UploadBudget::unlimited(), what), None);
        assert_eq!(image.sync_logged(&ctx, &pixels, &mut UploadBudget::unlimited(), what).map(|r| r.uploaded), Some(4));
        assert_eq!(prepared_image.sync_prepared_logged(&ctx, &mut prepared, &mut UploadBudget::unlimited(), what).map(|r| r.uploaded), Some(6));
    });
    assert_eq!(logged.get(), 1, "only the zero-side image logged, once");
    assert!(zero.is_failed());
    assert!(!image.is_failed() && !prepared_image.is_failed());
}

/// A refused patch is logged once, drops the textures and latches the current geometry: syncs of
/// that size are skipped until `clear` (or another size); a patch before the first sync is a no-op.
#[test]
fn logged_patch_refusal_latches_until_clear() {
    let ctx = egui::Context::default();
    let mut image = TiledImage::new("tiled_image_logged_patch", TextureOptions::LINEAR, 4);
    let pixels = ColorImage::filled([8, 4], Color32::RED);
    let logged = Cell::new(0);
    let what = || {
        logged.set(logged.get() + 1);
        "patched image".to_owned()
    };
    assert!(image.patch_logged(&pixels, PxRect::new(0, 0, 1, 1), what), "nothing to patch before a sync");
    let _first = frame(&ctx, 2048, |_| {
        assert!(image.sync_logged(&ctx, &pixels, &mut UploadBudget::unlimited(), what).is_some());
    });
    queued_deltas(&ctx);
    assert!(image.patch_logged(&pixels, PxRect::new(1, 1, 2, 2), what));
    assert_eq!(queued_deltas(&ctx).len(), 1);
    assert!(!image.patch_logged(&pixels, PxRect::new(6, 2, 4, 4), what), "out of bounds");
    assert!(!image.patch_logged(&pixels, PxRect::new(0, 0, 1, 1), what), "latched");
    assert_eq!(logged.get(), 1);
    assert!(image.is_failed());
    assert_eq!(image.size(), None, "textures dropped");
    let _second = frame(&ctx, 2048, |_| {
        assert_eq!(image.sync_logged(&ctx, &pixels, &mut UploadBudget::unlimited(), what), None, "same geometry stays latched");
    });
    image.clear();
    let _third = frame(&ctx, 2048, |_| {
        assert!(image.sync_logged(&ctx, &pixels, &mut UploadBudget::unlimited(), what).is_some());
    });
    assert_eq!(logged.get(), 1);
}

/// `paint_fitted_clipped` culls to the painter's clip rect; `show` allocates exactly the size and
/// draws the image over it, and still takes its place while nothing can be drawn.
#[test]
fn clipped_paint_and_show_draw_over_the_allocated_rect() {
    let ctx = egui::Context::default();
    let mut image = TiledImage::new("tiled_image_show", TextureOptions::LINEAR, 4);
    let mut empty = TiledImage::new("tiled_image_show_empty", TextureOptions::LINEAR, 4);
    let _sync = frame(&ctx, 2048, |_| {
        assert!(image.sync(&ctx, &ColorImage::filled([8, 8], Color32::RED), &mut UploadBudget::unlimited()).is_ok());
    });
    let output = frame(&ctx, 2048, |ui| {
        // 4 tiles over an 80x80 rect; a clip of the top-left 30x30 keeps only tile 0.
        let painter = ui.painter().with_clip_rect(Rect::from_min_size(Pos2::ZERO, egui::vec2(30.0, 30.0)));
        assert_eq!(image.paint_fitted_clipped(&painter, Rect::from_min_size(Pos2::ZERO, egui::vec2(80.0, 80.0)), Color32::WHITE).drawn, 1);
    });
    assert_eq!(meshes(&output).len(), 1);

    let mut rects = Vec::new();
    let output = frame(&ctx, 2048, |ui| {
        let response = image.show(ui, egui::vec2(40.0, 20.0), egui::Sense::click(), Color32::WHITE);
        let blank = empty.show(ui, egui::vec2(10.0, 10.0), egui::Sense::hover(), Color32::WHITE);
        rects.push(response.rect);
        rects.push(blank.rect);
    });
    assert_eq!(rects.iter().map(|rect| rect.size()).collect::<Vec<_>>(), vec![egui::vec2(40.0, 20.0), egui::vec2(10.0, 10.0)]);
    let drawn = meshes(&output);
    assert_eq!(drawn.len(), 4, "every tile of the shown image, nothing for the empty one");
    let points: Vec<Pos2> = drawn.iter().flat_map(|mesh| mesh.vertices.iter().map(|v| v.pos)).collect();
    let bounds = Rect::from_points(&points);
    assert_eq!(bounds, rects[0], "the tiles cover exactly the allocated rect");
}

/// The oracle of both former copies (`ms-canvas` `bounded_size`, `ms-tabs-simple`
/// `preview_dimensions`): small sizes unchanged, long side bounded, aspect kept, no zero side.
#[test]
fn fit_within_bounds_the_long_side_and_keeps_the_aspect() {
    use super::fit_within;
    // ms-canvas `bounded_size_keeps_small_images_and_never_collapses_a_side`
    assert_eq!(fit_within(300, 200, 2048), (300, 200));
    assert_eq!(fit_within(20_000, 100, 2048), (2048, 10));
    assert_eq!(fit_within(100_000, 1, 2048), (2048, 1));
    assert_eq!(fit_within(5000, 5000, 0), (1, 1));
    // ms-tabs-simple `preview_dimensions_bound_the_long_side_and_keep_the_aspect`
    assert_eq!(fit_within(100, 50, 2048), (100, 50));
    assert_eq!(fit_within(2048, 10, 2048), (2048, 10));
    assert_eq!(fit_within(5000, 300, 2048), (2048, 123));
    assert_eq!(fit_within(500, 20_000, 2048), (51, 2048));
    assert_eq!(fit_within(1, 100_000, 2048), (1, 2048));
    assert_eq!(fit_within(10, 10, 0), (1, 1));
    // Edges: a zero side that fits stays, a bound above u32 never limits, ties round up.
    assert_eq!(fit_within(0, 0, 16), (0, 0));
    assert_eq!(fit_within(u32::MAX, 1, usize::MAX), (u32::MAX, 1));
    assert_eq!(fit_within(4, 1, 2), (2, 1), "1 * 2 / 4 = 0.5 rounds up");
}
