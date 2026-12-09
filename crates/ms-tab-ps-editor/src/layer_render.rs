/*
File: crates/ms-tab-ps-editor/src/layer_render.rs

Purpose:
GPU-side painting helpers for the PS editor canvas: the per-layer tiled texture cache, and the
transparency checkerboard painted under the page. Every layer image is shown as a grid of tiles
through the application's one owner of "an image larger than one GPU texture",
`ms_widgets::tiled_image`, so a tall manhwa page never exceeds the GPU's maximum texture side and
a brush stroke only re-uploads the few tiles it touched.

Key structures:
- `LayerTiles`: one layer's tiles — the owner's `TiledImage` plus the PS editor's glue (inclusive
  `DirtyRect` -> `PxRect`, layer transform + `ViewTransform` mapping, opacity tint, the affine
  fallback of a degenerate deform, trace logs). It holds no tiling logic and no error latch of its
  own: a grid error goes through the owner's logged policy (`TiledImage::sync_logged`). Used by raster layers (`draw`, `draw_deform`: uniform subdivision)
  and by the typing overlays of `text_layers.rs` (`paint_mapped`, `paint_control_mesh`: the
  control-point mesh rule, as the typing tab draws them).

Key functions:
- `draw_page_checkerboard`: transparency checkerboard covering the page rect, drawn beneath every
  layer so a transparent hole reads as "no pixels" instead of as dark canvas ground.

Notes:
The tile side is `min(EDIT_TILE_SIDE, max_texture_side)` (1024 on every real backend). Each grid
carries the `TextureOptions` its tiles are uploaded with, driven by the «Сглаживание» checkbox of
the «PS редактор» tab. Flipping it re-uploads (`set_options` marks every resident tile dirty)
instead of keeping a second handle per tile: this cache is not registered with `memory_manager`,
so dual handles would be untracked, unevictable GPU memory (the canvas' `TextureTile` pattern is
deliberately not used). Each grid is sized to its layer's own image, not the page (base layers are
page-sized).
Tiles are uploaded under one per-frame tile budget shared by all layers (`upload_layers`), so the
initial upload of a tall page is spread across frames and never stalls the GUI thread. Drawing
maps each tile's image-space rect through the layer transform and the `ViewTransform`
(`paint_mapped`) or, for a mesh-deformed layer, through the shared `MeshGrid` sampler with the
owner's uniform subdivision (`paint_deformed` + `DeformSubdivision::Uniform`, the same
triangulation the CPU composite rasterizes in `composite::WarpedLayer`), tinted by the layer
opacity. The checkerboard is the studio's `ms_theme::checkerboard::CANVAS` preset, painted as ONE
textured quad, never a per-cell loop: a page can be ~800x19000 px and a loop would emit thousands
of shapes every frame.
*/

use super::layers::Layer;
use super::tools::DirtyRect;
use super::viewport::ViewTransform;
use eframe::egui;
use egui::{Color32, ColorImage, Pos2, Rect, TextureOptions, Vec2};
use ms_models::layer_model::geometry::MeshGrid;
use ms_models::layer_model::manifest::DeformRec;
use ms_widgets::tiled_image::{DeformSubdivision, EDIT_TILE_SIDE, PxRect, TiledImage, UploadBudget, control_line_index};

/// One layer's GPU tiles in the PS editor: the shared `TiledImage` plus the editor's mapping glue.
///
/// Sized by the image handed to [`LayerTiles::upload_budgeted`]: a changed image size rebuilds the
/// grid there (every tile pending). Not `Clone` (it owns GPU textures).
#[derive(Debug)]
pub struct LayerTiles {
    /// The tiles themselves; the grid, dirty state, budgeted upload and paint are its contract.
    tiles: TiledImage,
    /// Layer label for logs (also the tiles' texture-name prefix).
    name: String,
}

impl LayerTiles {
    /// An empty tile set (no GPU work until the first upload).
    ///
    /// Tiles start in the smoothed (`TextureOptions::LINEAR`) sampling mode, which is what the PS
    /// editor's «Сглаживание» checkbox defaults to; [`LayerTiles::set_options`] switches it.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        Self { tiles: TiledImage::new(name.clone(), TextureOptions::LINEAR, EDIT_TILE_SIDE), name }
    }

    /// Switches the sampling mode every tile is uploaded with. Returns `true` when the mode
    /// actually changed, in which case every resident tile is re-uploaded by the next uploads
    /// (their old textures keep drawing meanwhile; tiles never uploaded are pending anyway).
    ///
    /// # Why a re-upload and not a second `TextureHandle`
    /// In egui 0.36 filtering is a property of the `TextureId`, not of the mesh
    /// (`TextureOptions` travels only with an `ImageDelta`), so one handle cannot be drawn both
    /// smoothed and un-smoothed — a switch costs either a second handle per tile or a re-upload.
    /// The canvas affords dual handles (`studio.rs::TextureTile`) because its source-page cache
    /// retains the tile bytes AND is registered with `memory_manager` as an evictable
    /// `CacheResourceKind`. The PS editor's `render_cache` is neither: a dual-handle grid would be
    /// untracked, unevictable GPU memory — roughly +122 MB for the two base layers of a tall
    /// webtoon page. Toggling is rare, so the cheap steady state wins over the cheap transition;
    /// the budgeted upload sweep re-uploads over a few frames.
    ///
    /// Invalidating only on a real change is load-bearing: an unconditional invalidation would
    /// re-upload the whole page every frame, since this is called once per frame per layer.
    pub fn set_options(&mut self, options: TextureOptions) -> bool {
        self.tiles.set_options(options)
    }

    /// The image size the current grid was built for; `None` before the first upload, for a
    /// zero-sized image, or after [`LayerTiles::clear`].
    #[must_use]
    pub fn size(&self) -> Option<[usize; 2]> {
        self.tiles.size()
    }

    /// Frees every tile texture and forgets the grid; the next upload starts over.
    pub fn clear(&mut self) {
        self.tiles.clear();
    }

    /// Marks every tile overlapping `rect` (INCLUSIVE image px) for re-upload; the part outside the
    /// image is ignored.
    pub fn mark_dirty_rect(&mut self, rect: DirtyRect) {
        ms_log::trace_log!(
            ms_log::trace::cat::RENDER,
            "tile mark_dirty_rect layer={} rect=[{},{},{},{}]",
            self.name,
            rect.min_x,
            rect.min_y,
            rect.max_x,
            rect.max_y
        );
        // Inclusive max -> half-open size; an inverted rect touches nothing.
        let width = rect.max_x.checked_sub(rect.min_x).and_then(|span| span.checked_add(1));
        let height = rect.max_y.checked_sub(rect.min_y).and_then(|span| span.checked_add(1));
        if let (Some(width), Some(height)) = (width, height) {
            self.tiles.mark_dirty(PxRect::new(rect.min_x, rect.min_y, width, height));
        }
    }

    /// Marks every tile for re-upload (used after a non-axis-aligned edit like a cut).
    pub fn mark_all_dirty(&mut self) {
        ms_log::trace_log!(ms_log::trace::cat::RENDER, "tile mark_all_dirty layer={}", self.name);
        self.tiles.mark_all_dirty();
    }

    /// Uploads the pending tiles of `image` that `budget` still admits (row-major), returning how
    /// many were uploaded; `0` when nothing is pending, so the caller can tell when a layer is
    /// fully resident. A changed `image` size rebuilds the grid first (every tile pending, the old
    /// textures freed). A grid that cannot be built (an image too large to address) uploads and
    /// draws nothing: the owner logs it once at error level and skips that geometry until
    /// [`LayerTiles::clear`] or a different image size (`TiledImage::sync_logged`).
    pub fn upload_budgeted(&mut self, ctx: &egui::Context, image: &ColorImage, budget: &mut UploadBudget) -> usize {
        let name = &self.name;
        let Some(report) = self.tiles.sync_logged(ctx, image, budget, || format!("ps_editor layer {name}")) else {
            return 0;
        };
        // Only emit when tiles were actually uploaded this frame (skip the common 0-upload idle case).
        if report.uploaded > 0 {
            ms_log::trace_log!(
                ms_log::trace::cat::RENDER,
                "tile upload layer={} count={} tiles_left={}",
                self.name,
                report.uploaded,
                budget.tiles_left()
            );
        }
        report.uploaded
    }

    /// Draws all resident tiles through the layer's transform and `view`, tinted by `opacity`.
    ///
    /// Each tile is mapped layer-local → page (via `layer`'s transform) → screen and drawn as a
    /// textured quad mesh, so rotated/scaled layers render correctly. An axis-aligned (identity)
    /// layer produces the same result as a plain image blit. No culling: every resident tile is
    /// emitted, as the painter clips to the viewport anyway.
    pub fn draw(&mut self, painter: &egui::Painter, view: &ViewTransform, opacity: f32, layer: &Layer) {
        let map = |local: Pos2| view.world_to_screen(layer.local_to_world(local.to_vec2()).to_pos2());
        self.tiles.paint_mapped(painter, map, None, opacity_tint(opacity));
    }

    /// Draws the layer warped through its mesh-deform grid (`layer.deform`), tinted by `opacity`.
    ///
    /// The deform grid's control points are absolute page px (row-major, cols×rows), and its UV
    /// spans the whole layer image `[0,1]×[0,1]` — identical to the deformed-text path in
    /// `PsTextLayer::draw`. Each tile holds only a UV sub-rectangle of the image, so each tile is
    /// its own sub-mesh: `ceil(grid side × tile UV range) + 1` vertices per side
    /// (`DeformSubdivision::Uniform`), each the shared `MeshGrid::sample` point of its full-image
    /// UV, mapped to screen. A single-tile layer (the common case) reproduces the text deform
    /// rendering exactly. When the grid is missing or degenerate this falls back to the affine
    /// [`LayerTiles::draw`].
    pub fn draw_deform(&mut self, painter: &egui::Painter, view: &ViewTransform, opacity: f32, layer: &Layer) {
        let Some(grid) = layer.deform.as_ref() else {
            self.draw(painter, view, opacity, layer);
            return;
        };
        let Some(mesh_grid) = MeshGrid::of(grid) else {
            self.draw(painter, view, opacity, layer);
            return;
        };
        let sample = |u: f32, v: f32| {
            let [x, y] = mesh_grid.sample(u, v);
            view.world_to_screen(Pos2::new(x, y))
        };
        let subdivision = DeformSubdivision::Uniform { density: [grid.cols, grid.rows] };
        self.tiles.paint_deformed(painter, subdivision, sample, None, opacity_tint(opacity));
    }

    /// Draws every resident tile through `map` (image px -> screen points), tinted by `tint`
    /// (premultiplied), no culling: one quad per tile (`paint_mapped`), exact for affine maps.
    /// Nothing before the first successful upload.
    pub(crate) fn paint_mapped(&mut self, painter: &egui::Painter, map: impl Fn(Pos2) -> Pos2, tint: Color32) {
        self.tiles.paint_mapped(painter, map, None, tint);
    }

    /// Draws the image warped through the control mesh `deform` (absolute page px, row-major,
    /// the image's `[0,1]^2` uv spread evenly over the control lines), mapped through `view` and
    /// tinted by `tint` (premultiplied). Each tile is a sub-mesh with a vertex on every control line
    /// inside it (`DeformSubdivision::ControlLines`): vertices on control lines are the control
    /// points themselves, others bilinear in the mesh, so a one-tile image draws exactly the
    /// control-point mesh. Returns `false` (nothing drawn) for a degenerate mesh (`cols < 2`,
    /// `rows < 2`, or a point count other than `cols * rows`).
    pub(crate) fn paint_control_mesh(&mut self, painter: &egui::Painter, view: &ViewTransform, deform: &DeformRec, tint: Color32) -> bool {
        let Some(mesh) = MeshGrid::of(deform) else {
            return false;
        };
        let (cols, rows) = (deform.cols, deform.rows);
        // On an exact control-line pair return the control point itself: a bilinear evaluation may
        // miss it by one ULP (`control_line_index`).
        let sample = |u: f32, v: f32| {
            let exact = control_line_index(u, cols)
                .zip(control_line_index(v, rows))
                .and_then(|(col, row)| deform.points_px.get(row * cols + col).copied());
            let [x, y] = exact.unwrap_or_else(|| mesh.sample(u, v));
            view.world_to_screen(Pos2::new(x, y))
        };
        self.tiles.paint_deformed(painter, DeformSubdivision::ControlLines { counts: [cols, rows] }, sample, None, tint);
        true
    }
}

/// The premultiplied white tint of a layer drawn at `opacity` (clamped to `[0, 1]`).
fn opacity_tint(opacity: f32) -> Color32 {
    // Clamped to [0, 1] and scaled to [0, 255] before the cast, so the conversion is exact.
    Color32::from_white_alpha((opacity.clamp(0.0, 1.0) * 255.0).round() as u8)
}

/// Screen-space rect of the whole page, or `Rect::ZERO` when `page_size` (image px) has a zero side.
fn page_rect_on_screen(view: &ViewTransform, page_size: [usize; 2]) -> Rect {
    if page_size[0] == 0 || page_size[1] == 0 {
        return Rect::ZERO;
    }
    // `as f32` is exact here: a page dimension comes from a decoded image and stays far below
    // f32's 2^24 exact-integer limit, and the whole viewport transform is f32 anyway.
    let size = Vec2::new(page_size[0] as f32, page_size[1] as f32);
    view.world_rect_to_screen(Rect::from_min_size(Pos2::ZERO, size))
}

/// Paints the transparency checkerboard over the page rectangle, under every layer.
///
/// `page_size` is the page in IMAGE pixels (`LayerStack::size`); `view` maps it to screen, so the
/// board covers exactly the page and nothing of the surrounding canvas ground — no clip rect is
/// needed. The board is the studio's `ms_theme::checkerboard::CANVAS` preset, anchored at the
/// page's top-left corner: squares are SCREEN-constant and do not zoom with the page, and the whole
/// board is one textured quad. Paints nothing for a zero-sized page or a degenerate/non-finite
/// screen rect, and never panics. Call it before drawing the base layers, on the same painter.
pub(super) fn draw_page_checkerboard(painter: &egui::Painter, view: &ViewTransform, page_size: [usize; 2]) {
    let rect = page_rect_on_screen(view, page_size);
    ms_theme::checkerboard::CANVAS.paint(painter, rect, egui::CornerRadius::ZERO);
}

#[cfg(test)]
mod tests {
    use super::{LayerTiles, ViewTransform, draw_page_checkerboard, page_rect_on_screen};
    use ms_widgets::tiled_image::UploadBudget;
    use eframe::egui;
    use egui::{ColorImage, Pos2, Rect, TextureOptions, Vec2};

    /// A view whose viewport is 400x400 points, with the page origin at its centre offset.
    fn view(zoom: f32) -> ViewTransform {
        ViewTransform {
            viewport_rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 400.0)),
            zoom,
            center_world: Vec2::ZERO,
        }
    }

    #[test]
    fn page_rect_is_empty_for_a_zero_sized_page() {
        for size in [[0, 100], [100, 0], [0, 0]] {
            assert_eq!(page_rect_on_screen(&view(1.0), size), Rect::ZERO);
        }
    }

    #[test]
    fn page_rect_scales_with_zoom() {
        // The CANVAS board is painted at one texel per SCREEN point over this rect, so a page twice
        // as large on screen shows twice as many squares, i.e. an unchanged square size.
        let width = |zoom: f32| page_rect_on_screen(&view(zoom), [100, 100]).width();
        assert!((width(2.0) - width(1.0) * 2.0).abs() < 1e-3);
        assert!((width(0.5) - width(1.0) * 0.5).abs() < 1e-3);
    }

    #[test]
    fn page_checkerboard_paints_one_quad_and_nothing_for_a_degenerate_page() {
        let ctx = egui::Context::default();
        let empty = ctx.run_ui(egui::RawInput::default(), |ui| {
            draw_page_checkerboard(ui.painter(), &view(1.0), [0, 0]);
        });
        let painted = ctx.run_ui(egui::RawInput::default(), |ui| {
            draw_page_checkerboard(ui.painter(), &view(1.0), [100, 200]);
        });
        let (empty_len, painted_len) = (empty.shapes.len(), painted.shapes.len());
        // Headless: no renderer consumes the font-atlas upload, and egui 0.36 panics when a
        // `TexturesDelta` is dropped unapplied — discard the deltas before any assert can unwind.
        empty.drop_without_applying_deltas();
        painted.drop_without_applying_deltas();
        assert_eq!(
            painted_len,
            empty_len + 1,
            "a real page adds exactly one textured quad; a zero-sized page adds none"
        );
    }

    /// `draw_deform` places every vertex at the shared mesh sampler's point for the vertex's
    /// full-image UV (`MeshGrid::sample`, pinned bit-exactly in `ms_models::layer_model::geometry`),
    /// mapped through the view. A single tile is subdivided into `(cols + 1) × (rows + 1)` vertices.
    #[test]
    fn deformed_layer_vertices_come_from_the_shared_mesh_sampler() {
        use super::super::layers::{Layer, LayerKind, LayerTransform};
        use ms_models::layer_model::geometry::MeshGrid;
        use ms_models::layer_model::manifest::DeformRec;

        let size = [64, 32];
        let deform = DeformRec {
            cols: 3,
            rows: 2,
            points_px: vec![[10.5, 20.25], [40.0, 18.0], [80.75, 15.0], [5.0, 60.5], [41.0, 66.0], [90.0, 70.0]],
        };
        let layer = Layer {
            id: 1,
            uid: uuid::Uuid::nil(),
            name: String::new(),
            kind: LayerKind::Raster,
            visible: true,
            opacity: 1.0,
            image: ColorImage::filled(size, egui::Color32::WHITE),
            base_image: ColorImage::filled(size, egui::Color32::WHITE),
            effects: Vec::new(),
            transform: LayerTransform::identity_for(size),
            deform: Some(deform.clone()),
            group: None,
            pixels_dirty: false,
        };
        let ctx = egui::Context::default();
        let mut cache = LayerTiles::new("deform_test_layer");
        assert_eq!(cache.upload_budgeted(&ctx, &layer.image, &mut UploadBudget::tiles_only(16)), 1);
        let view = view(1.5);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            cache.draw_deform(ui.painter(), &view, 1.0, &layer);
        });
        let vertices: Vec<Pos2> = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Mesh(mesh) => Some(mesh.vertices.iter().map(|v| v.pos).collect::<Vec<_>>()),
                _ => None,
            })
            .flatten()
            .collect();
        output.drop_without_applying_deltas();

        let grid = MeshGrid::of(&deform).expect("valid 3x2 grid");
        let mut expected = Vec::new();
        for row in 0..3 {
            for col in 0..4 {
                let [x, y] = grid.sample(col as f32 / 3.0, row as f32 / 2.0);
                expected.push(view.world_to_screen(Pos2::new(x, y)));
            }
        }
        assert_eq!(vertices, expected);
    }

    /// `set_options` must mark tiles dirty ONLY on a real change: it is called once per frame per
    /// layer, so an unconditional invalidation would re-upload the whole page every frame.
    #[test]
    fn set_options_marks_dirty_only_on_a_real_change() {
        let ctx = egui::Context::default();
        let size = [2048, 2048];
        let image = ColorImage::filled(size, egui::Color32::WHITE);
        let mut cache = LayerTiles::new("test_layer");
        // Four tiles at the 1024 tile side; the budget is large enough to make the grid fully resident.
        assert_eq!(cache.upload_budgeted(&ctx, &image, &mut UploadBudget::tiles_only(16)), 4);
        assert_eq!(cache.upload_budgeted(&ctx, &image, &mut UploadBudget::tiles_only(16)), 0, "nothing left dirty");

        assert!(!cache.set_options(TextureOptions::LINEAR), "already LINEAR");
        assert_eq!(cache.upload_budgeted(&ctx, &image, &mut UploadBudget::tiles_only(16)), 0, "a no-op must not re-upload");

        assert!(cache.set_options(TextureOptions::NEAREST), "a real change");
        assert_eq!(cache.upload_budgeted(&ctx, &image, &mut UploadBudget::tiles_only(16)), 4, "every tile re-uploads");
        assert_eq!(cache.upload_budgeted(&ctx, &image, &mut UploadBudget::tiles_only(16)), 0, "and then settles again");
    }

    // ---- Characterization of the tiled draw / upload contract (2x2 tiles at the 1024 side) ----
    //
    // The oracles below are frozen copies of the formulas the PS editor's tiled layer cache has
    // always used; the tests pin that the emitted meshes, the upload order and the per-call upload
    // counts stay exactly the same whatever engine sits behind the cache.

    use super::super::layers::{Layer, LayerKind, LayerTransform};
    use super::super::tools::DirtyRect;
    use egui::epaint::Vertex;
    use egui::{Color32, Mesh, TextureId};
    use ms_models::layer_model::geometry::MeshGrid;
    use ms_models::layer_model::manifest::DeformRec;

    /// A 2x2-tile layer: 1024 + 476 columns, 1024 + 276 rows.
    const CHAR_SIZE: [usize; 2] = [1500, 1300];
    /// The tile side the oracles assume (the headless context reports a 2048 texture limit).
    const CHAR_TILE: usize = 1024;

    fn char_layer(size: [usize; 2], deform: Option<DeformRec>) -> Layer {
        Layer {
            id: 7,
            uid: uuid::Uuid::nil(),
            name: String::new(),
            kind: LayerKind::Raster,
            visible: true,
            opacity: 1.0,
            image: ColorImage::filled(size, egui::Color32::WHITE),
            base_image: ColorImage::filled(size, egui::Color32::WHITE),
            effects: Vec::new(),
            transform: LayerTransform { center: Vec2::new(700.0, 650.0), rotation: 0.3, scale: 1.25 },
            deform,
            group: None,
            pixels_dirty: false,
        }
    }

    fn char_deform() -> DeformRec {
        DeformRec {
            cols: 3,
            rows: 3,
            points_px: vec![
                [10.5, 20.25],
                [700.0, 18.0],
                [1480.75, 15.0],
                [5.0, 660.5],
                [741.0, 666.0],
                [1490.0, 670.0],
                [12.0, 1290.0],
                [760.0, 1310.5],
                [1495.25, 1302.0],
            ],
        }
    }

    /// Every mesh the frame emitted, in paint order.
    fn emitted_meshes(output: &egui::FullOutput) -> Vec<Mesh> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Mesh(mesh) => Some((**mesh).clone()),
                _ => None,
            })
            .collect()
    }

    /// Tile `(col, row)` rect in image px: `[x0, y0, w, h]` as the legacy loop computed it.
    fn legacy_tile(size: [usize; 2], col: usize, row: usize) -> [f32; 4] {
        let x0 = col * CHAR_TILE;
        let y0 = row * CHAR_TILE;
        [x0 as f32, y0 as f32, (size[0] - x0).min(CHAR_TILE) as f32, (size[1] - y0).min(CHAR_TILE) as f32]
    }

    /// Frozen legacy affine draw of one tile: vertices and indices.
    fn legacy_affine(size: [usize; 2], col: usize, row: usize, view: &ViewTransform, layer: &Layer, tint: Color32) -> (Vec<Vertex>, Vec<u32>) {
        let [x0, y0, tw, th] = legacy_tile(size, col, row);
        let corners = [Vec2::new(x0, y0), Vec2::new(x0 + tw, y0), Vec2::new(x0 + tw, y0 + th), Vec2::new(x0, y0 + th)]
            .map(|local| view.world_to_screen(layer.local_to_world(local).to_pos2()));
        let uvs = [Pos2::new(0.0, 0.0), Pos2::new(1.0, 0.0), Pos2::new(1.0, 1.0), Pos2::new(0.0, 1.0)];
        let vertices = corners.into_iter().zip(uvs).map(|(pos, uv)| Vertex { pos, uv, color: tint }).collect();
        (vertices, vec![0, 1, 2, 0, 2, 3])
    }

    /// Frozen legacy deform draw of one tile (uniform `ceil(grid side * range) + 1` subdivision).
    fn legacy_deform(size: [usize; 2], col: usize, row: usize, view: &ViewTransform, deform: &DeformRec, tint: Color32) -> (Vec<Vertex>, Vec<u32>) {
        let grid = MeshGrid::of(deform).expect("valid deform grid");
        let [x0, y0, tw, th] = legacy_tile(size, col, row);
        let uu = [x0 / size[0] as f32, (x0 + tw) / size[0] as f32];
        let vv = [y0 / size[1] as f32, (y0 + th) / size[1] as f32];
        let cols = ((deform.cols as f32 * (uu[1] - uu[0])).ceil() as usize).max(1) + 1;
        let rows = ((deform.rows as f32 * (vv[1] - vv[0])).ceil() as usize).max(1) + 1;
        let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
        let mut vertices = Vec::new();
        for ir in 0..rows {
            let v = lerp(vv[0], vv[1], ir as f32 / (rows - 1) as f32);
            for ic in 0..cols {
                let u = lerp(uu[0], uu[1], ic as f32 / (cols - 1) as f32);
                let [x, y] = grid.sample(u, v);
                let uv = Pos2::new(ic as f32 / (cols - 1) as f32, ir as f32 / (rows - 1) as f32);
                vertices.push(Vertex { pos: view.world_to_screen(Pos2::new(x, y)), uv, color: tint });
            }
        }
        let mut indices = Vec::new();
        for ir in 0..rows - 1 {
            for ic in 0..cols - 1 {
                let i0 = (ir * cols + ic) as u32;
                let i2 = ((ir + 1) * cols + ic) as u32;
                indices.extend_from_slice(&[i0, i0 + 1, i2, i2, i0 + 1, i2 + 1]);
            }
        }
        (vertices, indices)
    }

    /// Asserts `meshes` equal `expected` (vertices bit for bit, indices) and use distinct textures.
    fn assert_meshes(meshes: &[Mesh], expected: &[(Vec<Vertex>, Vec<u32>)]) {
        assert_eq!(meshes.len(), expected.len(), "one mesh per resident tile");
        for (index, (mesh, (vertices, indices))) in meshes.iter().zip(expected).enumerate() {
            assert_eq!(&mesh.vertices, vertices, "vertices of tile mesh {index}");
            assert_eq!(&mesh.indices, indices, "indices of tile mesh {index}");
        }
        let ids: Vec<TextureId> = meshes.iter().map(|mesh| mesh.texture_id).collect();
        for (index, id) in ids.iter().enumerate() {
            assert!(!ids[..index].contains(id), "every tile mesh samples its own texture");
        }
    }

    /// The legacy tint: opacity scaled to a white alpha.
    fn legacy_tint(opacity: f32) -> Color32 {
        Color32::from_white_alpha((opacity.clamp(0.0, 1.0) * 255.0).round() as u8)
    }

    #[test]
    fn affine_draw_of_a_two_by_two_layer_emits_the_legacy_quads() {
        let ctx = egui::Context::default();
        let layer = char_layer(CHAR_SIZE, None);
        let mut cache = LayerTiles::new("char_affine");
        assert_eq!(cache.upload_budgeted(&ctx, &layer.image, &mut UploadBudget::tiles_only(16)), 4);
        let view = view(0.75);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            cache.draw(ui.painter(), &view, 0.6, &layer);
        });
        let meshes = emitted_meshes(&output);
        output.drop_without_applying_deltas();
        let tint = legacy_tint(0.6);
        let expected: Vec<_> = [(0, 0), (1, 0), (0, 1), (1, 1)]
            .into_iter()
            .map(|(col, row)| legacy_affine(CHAR_SIZE, col, row, &view, &layer, tint))
            .collect();
        assert_meshes(&meshes, &expected);
    }

    #[test]
    fn deform_draw_of_a_two_by_two_layer_emits_the_legacy_patches() {
        let ctx = egui::Context::default();
        let deform = char_deform();
        let layer = char_layer(CHAR_SIZE, Some(deform.clone()));
        let mut cache = LayerTiles::new("char_deform");
        assert_eq!(cache.upload_budgeted(&ctx, &layer.image, &mut UploadBudget::tiles_only(16)), 4);
        let view = view(0.75);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            cache.draw_deform(ui.painter(), &view, 0.4, &layer);
        });
        let meshes = emitted_meshes(&output);
        output.drop_without_applying_deltas();
        let tint = legacy_tint(0.4);
        let expected: Vec<_> = [(0, 0), (1, 0), (0, 1), (1, 1)]
            .into_iter()
            .map(|(col, row)| legacy_deform(CHAR_SIZE, col, row, &view, &deform, tint))
            .collect();
        assert_meshes(&meshes, &expected);
    }

    /// A layer whose deform grid is degenerate (`MeshGrid::of` refuses it) is drawn affinely.
    #[test]
    fn a_degenerate_deform_falls_back_to_the_affine_draw() {
        let ctx = egui::Context::default();
        let broken = DeformRec { cols: 3, rows: 3, points_px: vec![[0.0, 0.0]] };
        let layer = char_layer(CHAR_SIZE, Some(broken));
        let mut cache = LayerTiles::new("char_fallback");
        assert_eq!(cache.upload_budgeted(&ctx, &layer.image, &mut UploadBudget::tiles_only(16)), 4);
        let view = view(1.0);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            cache.draw_deform(ui.painter(), &view, 1.0, &layer);
        });
        let meshes = emitted_meshes(&output);
        output.drop_without_applying_deltas();
        let tint = legacy_tint(1.0);
        let expected: Vec<_> = [(0, 0), (1, 0), (0, 1), (1, 1)]
            .into_iter()
            .map(|(col, row)| legacy_affine(CHAR_SIZE, col, row, &view, &layer, tint))
            .collect();
        assert_meshes(&meshes, &expected);
    }

    /// Uploads are row-major under the per-call budget; only resident tiles are drawn.
    #[test]
    fn a_partial_budget_uploads_row_major_and_draws_only_resident_tiles() {
        let ctx = egui::Context::default();
        let layer = char_layer(CHAR_SIZE, None);
        let mut cache = LayerTiles::new("char_partial");
        assert_eq!(cache.upload_budgeted(&ctx, &layer.image, &mut UploadBudget::tiles_only(3)), 3);
        let view = view(1.0);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            cache.draw(ui.painter(), &view, 1.0, &layer);
        });
        let meshes = emitted_meshes(&output);
        output.drop_without_applying_deltas();
        let tint = legacy_tint(1.0);
        let expected: Vec<_> = [(0, 0), (1, 0), (0, 1)]
            .into_iter()
            .map(|(col, row)| legacy_affine(CHAR_SIZE, col, row, &view, &layer, tint))
            .collect();
        assert_meshes(&meshes, &expected);
        assert_eq!(cache.upload_budgeted(&ctx, &layer.image, &mut UploadBudget::tiles_only(3)), 1, "the last tile follows");
        assert_eq!(cache.upload_budgeted(&ctx, &layer.image, &mut UploadBudget::tiles_only(3)), 0);
    }

    /// A dirty rect is INCLUSIVE image px: it re-uploads exactly the tiles it touches.
    #[test]
    fn dirty_rects_re_upload_exactly_the_touched_tiles() {
        let ctx = egui::Context::default();
        let image = ColorImage::filled(CHAR_SIZE, egui::Color32::WHITE);
        let mut cache = LayerTiles::new("char_dirty");
        assert_eq!(cache.upload_budgeted(&ctx, &image, &mut UploadBudget::tiles_only(16)), 4);
        let cases = [
            (DirtyRect { min_x: 0, min_y: 0, max_x: 1023, max_y: 1023 }, 1),
            (DirtyRect { min_x: 1023, min_y: 0, max_x: 1024, max_y: 10 }, 2),
            (DirtyRect { min_x: 1023, min_y: 1023, max_x: 1024, max_y: 1024 }, 4),
            (DirtyRect { min_x: 1200, min_y: 1100, max_x: 1499, max_y: 1299 }, 1),
            (DirtyRect { min_x: 1200, min_y: 1100, max_x: 5000, max_y: 9000 }, 1),
        ];
        for (rect, tiles) in cases {
            cache.mark_dirty_rect(rect);
            assert_eq!(cache.upload_budgeted(&ctx, &image, &mut UploadBudget::tiles_only(16)), tiles, "{rect:?}");
        }
        cache.mark_all_dirty();
        assert_eq!(cache.upload_budgeted(&ctx, &image, &mut UploadBudget::tiles_only(16)), 4);
    }

    /// A layer whose image cannot be tiled (its RGBA byte size does not fit in `usize`) uploads
    /// and draws nothing, never panics, and keeps answering `0` on every later frame.
    #[test]
    fn an_untileable_image_uploads_and_draws_nothing() {
        let ctx = egui::Context::default();
        let huge = ColorImage { size: [usize::MAX / 2, 4], source_size: Vec2::ZERO, pixels: Vec::new() };
        let mut cache = LayerTiles::new("char_huge");
        for _ in 0..2 {
            assert_eq!(cache.upload_budgeted(&ctx, &huge, &mut UploadBudget::tiles_only(16)), 0);
        }
        assert_eq!(cache.size(), None, "no grid is kept after a grid error");
    }

    /// A changed image size rebuilds the grid on the next upload: every tile of the new size is
    /// pending, none of the old size survives.
    #[test]
    fn a_resized_image_rebuilds_the_grid() {
        let ctx = egui::Context::default();
        let mut cache = LayerTiles::new("char_resize");
        let image = ColorImage::filled(CHAR_SIZE, egui::Color32::WHITE);
        assert_eq!(cache.upload_budgeted(&ctx, &image, &mut UploadBudget::tiles_only(16)), 4);
        let smaller = ColorImage::filled([900, 1100], egui::Color32::WHITE);
        assert_eq!(cache.upload_budgeted(&ctx, &smaller, &mut UploadBudget::tiles_only(16)), 2);
        assert_eq!(cache.size(), Some([900, 1100]));
    }
}
