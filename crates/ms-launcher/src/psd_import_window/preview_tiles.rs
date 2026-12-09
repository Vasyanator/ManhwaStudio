/*
File: crates/ms-launcher/src/psd_import_window/preview_tiles.rs

Purpose:
The PSD import window's preview raster as a tiled GPU image. A PSD/PSB side may reach 300 000 px,
far above any backend's `max_texture_side`, so no preview is ever one texture: the preview worker
splits the finished raster into tiles (`prepare_preview`, the only pixel work), and the GUI thread
only hands those tiles to the GPU by reference and paints them (`PreviewTexture`).

Key items:
- `prepare_preview` (worker thread): `PreviewRender` -> `PreparedPreview`, split at the tile side
  the GUI thread chose (`tile_side_for(ctx, PORTABLE_TILE_SIDE)`) and sent with the job
- `PreviewTexture` (GUI thread): budgeted `TiledImage::sync_prepared_logged` + `paint_fitted`;
  `tile_side` lets the window drop a split cut for another backend limit instead of uploading it

Notes:
The tiling owner is `ms_widgets::tiled_image`; nothing here cuts pixels itself. Tiles convert
straight RGBA with the same `Color32::from_rgba_unmultiplied` egui's
`ColorImage::from_rgba_unmultiplied` uses, so preview pixels are unchanged. A grid failure on the
GUI thread follows the owner's log-once policy (`sync_prepared_logged`) and the preview draws
nothing (the split already validated the grid on the worker, so it is not expected).
*/

use egui::{Color32, Context, Painter, Rect, TextureOptions, Vec2};
use ms_widgets::tiled_image::{Alpha, PORTABLE_TILE_SIDE, PaintReport, PreparedTiles, TiledImage, UploadBudget};

use super::{PreviewHighlight, PreviewRender, WorkerError};

/// Tiles handed to the GPU per frame (at most 16 MiB each); the rest follow on later frames, so a
/// huge preview never queues hundreds of MiB of uploads in one frame.
const UPLOAD_TILES_PER_FRAME: usize = 4;

/// A finished preview split on the preview worker, ready for the GUI thread.
pub(super) struct PreparedPreview {
    /// Image size in pixels, `[width, height]`; both non-zero.
    size: [usize; 2],
    tiles: PreparedTiles,
    /// Overlay rectangle to outline, or `None` for a plain single-layer preview.
    highlight: Option<PreviewHighlight>,
}

/// Splits a rendered preview into `tile_side`-pixel tiles. Runs on the preview worker: this is
/// the only pixel copy between the render and the GPU, and the raster is dropped afterwards.
/// `tile_side` is `tile_side_for(ctx, PORTABLE_TILE_SIDE)` read on the GUI thread when the job
/// was requested (the worker has no `egui::Context`).
///
/// # Errors
/// `launcher.psd_import.psd_layer_empty` when the image has a zero side;
/// `launcher.psd_import.assemble_raster_error` when the split fails (a size that does not fit
/// `usize`, or a grid the tiling owner refuses, e.g. a zero `tile_side`). The log message names
/// the size and the cause.
pub(super) fn prepare_preview(render: PreviewRender, tile_side: usize) -> Result<PreparedPreview, WorkerError> {
    let (width, height) = render.image.dimensions();
    if width == 0 || height == 0 {
        return Err(WorkerError {
            user_message: t!("launcher.psd_import.psd_layer_empty").to_string(),
            log_message: "preview image has zero width or height".to_string(),
        });
    }
    let split_error = |cause: String| WorkerError {
        user_message: t!("launcher.psd_import.assemble_raster_error").to_string(),
        log_message: format!("preview tiling failed for a {width}x{height} image: {cause}"),
    };
    let size = [
        usize::try_from(width).map_err(|error| split_error(error.to_string()))?,
        usize::try_from(height).map_err(|error| split_error(error.to_string()))?,
    ];
    let tiles = PreparedTiles::from_rgba(render.image.as_raw(), size, Alpha::Unmultiplied, tile_side)
        .map_err(|error| split_error(error.to_string()))?;
    Ok(PreparedPreview { size, tiles, highlight: render.highlight })
}

impl PreparedPreview {
    /// The tile side the worker split at; the GUI thread uploads the split only while it equals
    /// the current `tile_side_for(ctx, PORTABLE_TILE_SIDE)`.
    pub(super) fn tile_side(&self) -> usize {
        self.tiles.grid().tile_side()
    }
}

/// One cached preview on the GUI thread: its tiled textures, the tiles still to upload and the
/// overlay outline. Owns its GPU textures (freed on drop).
pub(super) struct PreviewTexture {
    /// Image size in pixels, `[width, height]`.
    size: [usize; 2],
    highlight: Option<PreviewHighlight>,
    /// Tiles not yet resident; `None` once every tile was uploaded (or the grid failed), which
    /// also releases the CPU copy.
    pending: Option<PreparedTiles>,
    /// The tile side the worker split at ([`PreparedPreview::tile_side`]).
    tile_side: usize,
    image: TiledImage,
}

impl PreviewTexture {
    /// Wraps a worker's split; no GPU work until [`PreviewTexture::sync`]. `cache_key` only names
    /// the textures, so composited overlay previews get their own names.
    pub(super) fn new(prepared: PreparedPreview, cache_key: &str) -> Self {
        let tile_side = prepared.tile_side();
        Self {
            size: prepared.size,
            highlight: prepared.highlight,
            pending: Some(prepared.tiles),
            tile_side,
            // `sync_prepared` uploads the worker's grid as is; the preferred side only names the
            // geometry the owner's failure latch compares.
            image: TiledImage::new(format!("launcher-psd-preview-{cache_key}"), TextureOptions::LINEAR, PORTABLE_TILE_SIDE),
        }
    }

    /// The tile side this preview was split at; a cached preview of another side than the
    /// current backend's is evicted and re-requested by the window, never uploaded.
    pub(super) fn tile_side(&self) -> usize {
        self.tile_side
    }

    /// Image size in pixels as a layout vector. Sides are at most 300 000 px (the PSB limit),
    /// below 2^24, so the `as f32` conversion is exact.
    pub(super) fn size_px(&self) -> Vec2 {
        egui::vec2(self.size[0] as f32, self.size[1] as f32)
    }

    /// Overlay rectangle to outline, or `None` for a plain single-layer preview.
    pub(super) fn highlight(&self) -> Option<PreviewHighlight> {
        self.highlight
    }

    /// Uploads up to [`UPLOAD_TILES_PER_FRAME`] pending tiles by reference (no pixel copy) and
    /// requests a repaint while tiles remain. A grid failure is logged once by the owner
    /// (`TiledImage::sync_prepared_logged`, textures dropped); the preview then draws nothing and
    /// releases its CPU copy. GUI thread only.
    pub(super) fn sync(&mut self, ctx: &Context) {
        let Some(tiles) = self.pending.as_mut() else {
            return;
        };
        let mut budget = UploadBudget::tiles_only(UPLOAD_TILES_PER_FRAME);
        match self.image.sync_prepared_logged(ctx, tiles, &mut budget, || "launcher PSD import preview".to_owned()) {
            Some(report) => {
                if report.wants_repaint() {
                    ctx.request_repaint();
                }
                if report.is_complete() {
                    self.pending = None;
                }
            }
            None => self.pending = None,
        }
    }

    /// Paints the resident tiles stretched over `image_rect`, skipping tiles outside `cull`.
    pub(super) fn paint(&mut self, painter: &Painter, image_rect: Rect, cull: Rect) -> PaintReport {
        self.image.paint_fitted(painter, image_rect, cull, Color32::WHITE)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use egui::{Pos2, Rect, Vec2};
    use image::RgbaImage;

    use ms_widgets::tiled_image::PORTABLE_TILE_SIDE;

    use super::{PreparedPreview, PreviewTexture, prepare_preview};
    use crate::psd_import_window::{PreviewHighlight, PreviewRender};

    const SCREEN: Rect = Rect { min: Pos2::ZERO, max: Pos2 { x: 800.0, y: 600.0 } };

    /// A frame's output whose texture deltas are discarded on drop (egui debug-asserts that
    /// deltas are applied; there is no renderer here).
    struct Frame(egui::FullOutput);

    impl Drop for Frame {
        fn drop(&mut self) {
            self.0.textures_delta.clear();
        }
    }

    /// Runs one headless frame with the given backend texture limit.
    fn frame(ctx: &egui::Context, max_texture_side: usize, mut run: impl FnMut(&mut egui::Ui)) -> Frame {
        let input = egui::RawInput { screen_rect: Some(SCREEN), max_texture_side: Some(max_texture_side), ..Default::default() };
        Frame(ctx.run_ui(input, |ui| run(ui)))
    }

    /// A `width x height` straight-RGBA preview whose pixels encode their own coordinates.
    fn coded_render(width: u32, height: u32) -> PreviewRender {
        let image = RgbaImage::from_fn(width, height, |x, y| image::Rgba([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8, 200]));
        PreviewRender { image: Arc::new(image), highlight: Some(PreviewHighlight { min_x: 1, min_y: 2, max_x: 3, max_y: 4 }) }
    }

    fn prepared(width: u32, height: u32) -> PreparedPreview {
        match prepare_preview(coded_render(width, height), PORTABLE_TILE_SIDE) {
            Ok(prepared) => prepared,
            Err(error) => panic!("prepare {width}x{height}: {}", error.log_message),
        }
    }

    /// Every tile of a 20000-px side stays within the portable 2048 limit, and the split
    /// carries the size and highlight through.
    #[test]
    fn psd_import_preview_split_never_exceeds_the_tile_side() {
        for (width, height) in [(20_000, 8), (8, 20_000), (4097, 3)] {
            let prepared = prepared(width, height);
            let grid = *prepared.tiles.grid();
            assert_eq!(prepared.size, [width as usize, height as usize]);
            assert_eq!(prepared.highlight, Some(PreviewHighlight { min_x: 1, min_y: 2, max_x: 3, max_y: 4 }));
            let mut covered = 0usize;
            for (index, rect) in grid.tiles() {
                assert!(rect.width <= PORTABLE_TILE_SIDE && rect.height <= PORTABLE_TILE_SIDE, "{width}x{height}: tile {index} is {rect:?}");
                let Some(tile) = prepared.tiles.tile(index) else { panic!("tile {index} missing") };
                assert_eq!(tile.size, [rect.width, rect.height]);
                covered += rect.width * rect.height;
            }
            assert_eq!(covered, width as usize * height as usize, "tiles cover the image exactly once");
        }
    }

    /// Pixels go through egui's own straight-alpha conversion, as the old single upload did.
    #[test]
    fn psd_import_preview_split_keeps_pixels() {
        let render = coded_render(2100, 5);
        let source = Arc::clone(&render.image);
        let prepared = match prepare_preview(render, PORTABLE_TILE_SIDE) {
            Ok(prepared) => prepared,
            Err(error) => panic!("{}", error.log_message),
        };
        let reference = egui::ColorImage::from_rgba_unmultiplied([2100, 5], source.as_raw());
        for (index, rect) in prepared.tiles.grid().tiles() {
            let Some(tile) = prepared.tiles.tile(index) else { panic!("tile {index} missing") };
            for y in 0..rect.height {
                for x in 0..rect.width {
                    assert_eq!(tile.pixels[y * rect.width + x], reference.pixels[(rect.y + y) * 2100 + rect.x + x]);
                }
            }
        }
    }

    #[test]
    fn psd_import_preview_zero_side_is_the_empty_layer_error() {
        let render = PreviewRender { image: Arc::new(RgbaImage::new(0, 7)), highlight: None };
        let Err(error) = prepare_preview(render, PORTABLE_TILE_SIDE) else { panic!("a zero-sized preview must fail") };
        assert!(error.log_message.contains("zero width or height"));
    }

    /// The worker splits at the side the GUI thread sent (a backend below the portable limit),
    /// and the split and its texture report that side, so the window can refuse a stale one.
    #[test]
    fn psd_import_preview_splits_at_the_requested_tile_side() {
        let prepared = match prepare_preview(coded_render(2500, 9), 1024) {
            Ok(prepared) => prepared,
            Err(error) => panic!("{}", error.log_message),
        };
        assert_eq!(prepared.tile_side(), 1024);
        assert!(prepared.tiles.grid().tiles().all(|(_, rect)| rect.width <= 1024 && rect.height <= 1024));
        assert_eq!(prepared.tiles.grid().tiles().len(), 3);
        assert_eq!(PreviewTexture::new(prepared, "side").tile_side(), 1024);
        let Err(error) = prepare_preview(coded_render(4, 4), 0) else { panic!("a zero tile side must fail") };
        assert!(error.log_message.contains("preview tiling failed"));
    }

    /// The GUI path uploads the worker's tile allocations themselves (no pixel copy), never a
    /// texture above 2048 px, spread over frames by the budget; once every tile is resident the
    /// CPU copy is released.
    #[test]
    fn psd_import_preview_uploads_worker_tiles_by_reference() {
        for (width, height) in [(20_000, 8), (8, 20_000)] {
            let prepared = prepared(width, height);
            let worker_tiles = prepared.tiles.clone();
            let tile_count = worker_tiles.grid().tiles().len();
            let mut preview = PreviewTexture::new(prepared, "test");
            let ctx = egui::Context::default();
            let mut uploaded = Vec::new();
            for _ in 0..tile_count {
                let output = frame(&ctx, 2048, |ui| preview.sync(ui.ctx()));
                for (id, deltas) in &output.0.textures_delta.set {
                    if *id == egui::TextureId::default() {
                        continue;
                    }
                    for delta in deltas {
                        let egui::ImageData::Color(image) = &delta.image;
                        assert!(image.size[0] <= 2048 && image.size[1] <= 2048, "texture {:?}", image.size);
                        uploaded.push(Arc::clone(image));
                    }
                }
                if preview.pending.is_none() {
                    break;
                }
            }
            assert!(preview.pending.is_none(), "every tile uploaded");
            assert_eq!(uploaded.len(), tile_count);
            for (index, _) in worker_tiles.grid().tiles() {
                let Some(tile) = worker_tiles.tile(index) else { panic!("tile {index} missing") };
                assert!(uploaded.iter().any(|image| Arc::ptr_eq(image, tile)), "tile {index} was copied, not shared");
            }
        }
    }

    /// Characterization of the old draw: each full-width tile at
    /// `top_left + origin * scale` with size `size * scale`, the union = the image rect. The new
    /// fitted paint puts each tile where that formula puts the same pixel rectangle (within float
    /// rounding of the fitted mapping) and covers the same image rect.
    #[test]
    fn psd_import_preview_paint_matches_the_old_tile_rects() {
        let prepared = prepared(2500, 4500);
        let grid = *prepared.tiles.grid();
        let mut preview = PreviewTexture::new(prepared, "rects");
        let ctx = egui::Context::default();
        for _ in 0..grid.tiles().len() {
            drop(frame(&ctx, 2048, |ui| preview.sync(ui.ctx())));
        }
        let top_left = Pos2::new(13.0, 21.0);
        let scale = 0.0731_f32;
        let image_rect = Rect::from_min_size(top_left, preview.size_px() * scale);
        let output = frame(&ctx, 2048, |ui| {
            let report = preview.paint(ui.painter(), image_rect, Rect::EVERYTHING);
            assert_eq!(report.drawn, grid.tiles().len());
        });
        let painted: Vec<Rect> = output
            .0
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Mesh(mesh) if mesh.texture_id != egui::TextureId::default() => {
                    Some(mesh.vertices.iter().fold(Rect::NOTHING, |rect, vertex| rect.union(Rect::from_min_max(vertex.pos, vertex.pos))))
                }
                _ => None,
            })
            .collect();
        assert_eq!(painted.len(), grid.tiles().len());
        let mut union = Rect::NOTHING;
        for ((_, px), drawn) in grid.tiles().zip(&painted) {
            let old = Rect::from_min_size(
                top_left + Vec2::new(px.x as f32 * scale, px.y as f32 * scale),
                Vec2::new(px.width as f32, px.height as f32) * scale,
            );
            for (a, b) in [(old.min, drawn.min), (old.max, drawn.max)] {
                assert!((a - b).length() < 1e-3, "tile {px:?}: old {old:?}, new {drawn:?}");
            }
            union = union.union(*drawn);
        }
        assert!((union.min - image_rect.min).length() < 1e-3 && (union.max - image_rect.max).length() < 1e-3, "{union:?} vs {image_rect:?}");
    }
}
