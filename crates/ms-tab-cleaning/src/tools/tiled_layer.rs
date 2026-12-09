/*
File: crates/ms-tab-cleaning/src/tools/tiled_layer.rs

Purpose:
The cleaning tools' GPU side of an image that may be larger than one texture: a region editor's
selection image, its tinted masks, a stamp scratch, a watermark preview, a frame layer of
`region_edit_v2`. A selection or a visible page part can be page-tall (15000-40000 px on
webtoons), and egui_glow asserts that every texture side is at most `max_texture_side`, so none of
them is ever uploaded as one texture: they go through the one owner `ms_widgets::tiled_image`.

Key items:
- `TiledLayer`: one `TiledImage` under the crate's layer policy (tile side `EDIT_TILE_SIDE`, capped
  by the backend; unlimited upload budget; untinted paint; log names prefixed `cleaning: the`)
- `TintedMaskLayer`: a mask (`ColorImage` whose alpha is the mask) shown as tinted tiles, built
  per tile straight from the mask, so neither a stroke nor an upload builds a whole preview
- `tinted_mask_pixel`, `tinted_mask_tile`: the ONE tinting rule of the cleaning mask previews

Notes:
GUI thread only for everything taking a `Context` / `Painter`; the pixel helpers are pure.
Uploads use an unlimited budget: an edited layer must show what was painted in the frame it was
painted. Errors follow the owner's log-once policy (`TiledImage::sync_logged` & co.: one line per
failed geometry, nothing drawn, the latch and its reset rule live in the owner, `is_failed` reads
it) — never a single-texture fallback, never a panic. Tiles the crate rejects (bad size, buffer
mismatch) are logged by the crate. The pixel box a brush segment touches is
`ms_tools::LineSegmentPx::footprint` / `brush_segment_footprint`, never a local copy.
*/

use eframe::egui;
use egui::{Color32, Rect, TextureOptions};
use ms_widgets::tiled_image::{EDIT_TILE_SIDE, PxRect, SplitError, TileContent, TileGrid, TileSource, TiledImage, UploadBudget, crop_color_image};
use std::sync::Arc;

/// Fraction of a mask pixel's alpha its tinted preview pixel gets (`tinted_mask_pixel`).
///
/// `region_edit_v2` uses the same value for its mask layers, so every cleaning mask reads alike.
pub(crate) const MASK_PREVIEW_ALPHA_FACTOR: f32 = 0.45;

/// One image's GPU tiles under the cleaning layer policy: edit tile side, unlimited budget (an
/// edited layer shows what was painted in the frame it was painted), untinted paint, and log names
/// prefixed `cleaning: the`.
///
/// The tiles are a display cache of pixels the caller keeps. A failure is the owner's latch
/// (`image.is_failed()`); `image.clear()` drops the textures and clears it.
#[derive(Debug)]
pub(crate) struct TiledLayer {
    pub(crate) image: TiledImage,
}

impl TiledLayer {
    /// Empty tiles (no GPU work until the first sync) named `name_prefix` in egui's texture
    /// manager, sampled with `options`, at the owner's edit tile side.
    pub(crate) fn new(name_prefix: impl Into<String>, options: TextureOptions) -> Self {
        Self { image: TiledImage::new(name_prefix, options, EDIT_TILE_SIDE) }
    }

    /// Uploads every pending tile of `image` (all of them on the first call or after a size
    /// change, the dirty ones afterwards, none when nothing changed), under the owner's log-once
    /// policy (`TiledImage::sync_logged`). `what` names the layer after the `cleaning: the`
    /// prefix and is called only when a line is logged.
    pub(crate) fn sync_image(&mut self, ctx: &egui::Context, image: &egui::ColorImage, what: impl FnOnce() -> String) {
        self.image.sync_logged(ctx, image, &mut UploadBudget::unlimited(), || cleaning_name(what));
    }

    /// [`Self::sync_image`] for an image of `size` whose tiles `source` builds on demand.
    pub(crate) fn sync_with(&mut self, ctx: &egui::Context, size: [usize; 2], source: &mut impl TileSource, what: impl FnOnce() -> String) {
        self.image.sync_with_logged(ctx, size, source, &mut UploadBudget::unlimited(), || cleaning_name(what));
    }

    /// Uploads `rect` of `image` into the RESIDENT tiles it touches at once, one partial delta
    /// per tile (`TiledImage::patch_logged`); tiles without a texture wait for the next sync.
    /// Returns `false` when the patch was refused (logged once, the layer stops drawing) or a
    /// failure is already latched.
    pub(crate) fn patch(&mut self, image: &egui::ColorImage, rect: PxRect, what: impl FnOnce() -> String) -> bool {
        self.image.patch_logged(image, rect, || cleaning_name(what))
    }

    /// Paints the resident tiles stretched over `rect` (the image maps 1:1 onto it), tiles outside
    /// the painter's clip rect skipped. Nothing while failed or before the first sync.
    pub(crate) fn paint(&mut self, painter: &egui::Painter, rect: Rect) {
        self.image.paint_fitted_clipped(painter, rect, Color32::WHITE);
    }

    /// Allocates a `size` widget sensing `sense` (the place an `egui::Image` of the image would
    /// take) and paints the tiles over it (`TiledImage::show`); returns its response. While failed
    /// the widget still takes its place but shows nothing.
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, size: egui::Vec2, sense: egui::Sense) -> egui::Response {
        self.image.show(ui, size, sense, Color32::WHITE)
    }

    /// Whether at least one tile is on the GPU.
    pub(crate) fn is_resident(&self) -> bool {
        self.image.texture().is_some_and(|texture| texture.resident_tiles() > 0)
    }
}

/// The log name of a cleaning layer: `what()` behind the crate's `cleaning: the` prefix.
fn cleaning_name(what: impl FnOnce() -> String) -> String {
    format!("cleaning: the {}", what())
}

/// The tinted preview colour of a mask pixel of `alpha`: transparent for `0`, else `rgb` with
/// `alpha * MASK_PREVIEW_ALPHA_FACTOR` (at least `1`, so a set pixel never vanishes).
#[must_use]
pub(crate) fn tinted_mask_pixel(alpha: u8, rgb: [u8; 3]) -> Color32 {
    if alpha == 0 {
        return Color32::TRANSPARENT;
    }
    // The clamp pins the value to `1.0..=255.0`, so the cast is exact.
    let preview_alpha = (f32::from(alpha) * MASK_PREVIEW_ALPHA_FACTOR).round().clamp(1.0, 255.0) as u8;
    Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], preview_alpha)
}

/// The tinted preview of `rect` of `mask` (the mask is the alpha channel), `rect`-sized.
///
/// # Errors
/// [`SplitError`] when `rect` is outside `mask` or `mask.pixels` does not match `mask.size`.
pub(crate) fn tinted_mask_tile(mask: &egui::ColorImage, rect: PxRect, rgb: [u8; 3]) -> Result<egui::ColorImage, SplitError> {
    let mut tile = crop_color_image(mask, rect)?;
    for pixel in &mut tile.pixels {
        *pixel = tinted_mask_pixel(pixel.a(), rgb);
    }
    Ok(tile)
}

/// A mask shown as tinted tiles over a region image. The mask itself stays with its owner; every
/// sync is handed the current one, and only tiles marked dirty are rebuilt from it.
#[derive(Debug)]
pub(crate) struct TintedMaskLayer {
    tiles: TiledLayer,
    rgb: [u8; 3],
}

impl TintedMaskLayer {
    /// An empty layer tinted `rgb`, its textures named `name_prefix`, sampled with `options`.
    pub(crate) fn new(name_prefix: impl Into<String>, rgb: [u8; 3], options: TextureOptions) -> Self {
        Self { tiles: TiledLayer::new(name_prefix, options), rgb }
    }

    /// Drops the textures (a new mask, a new size): the next sync uploads every tile.
    pub(crate) fn reset(&mut self) {
        self.tiles.image.clear();
    }

    /// Every tile is rebuilt from the mask on the next sync (the mask was replaced in place).
    pub(crate) fn mark_all_dirty(&mut self) {
        self.tiles.image.mark_all_dirty();
    }

    /// The tiles sharing a pixel with `rect` are rebuilt on the next sync (a brush stroke).
    pub(crate) fn mark_dirty(&mut self, rect: PxRect) {
        self.tiles.image.mark_dirty(rect);
    }

    /// Uploads the pending tiles, each tinted straight from `mask`. `what` names the layer in the
    /// one log line of a tiling error.
    pub(crate) fn sync(&mut self, ctx: &egui::Context, mask: &egui::ColorImage, what: impl FnOnce() -> String) {
        let rgb = self.rgb;
        let mut source = |_: &TileGrid, _: usize, rect: PxRect| match tinted_mask_tile(mask, rect, rgb) {
            Ok(tile) => TileContent::Image(Arc::new(tile)),
            // Rejected and logged once per tile by the tiling crate, never a panic.
            Err(error) => TileContent::Invalid(error.to_string()),
        };
        self.tiles.sync_with(ctx, mask.size, &mut source, what);
    }

    /// Paints the tiles over `rect`.
    pub(crate) fn paint(&mut self, painter: &egui::Painter, rect: Rect) {
        self.tiles.paint(painter, rect);
    }

    /// The underlying tiles, for tests.
    #[cfg(test)]
    pub(crate) fn tiles(&self) -> &TiledLayer {
        &self.tiles
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verbatim copy of the whole-image tint `tools/base.rs` used before the per-tile builder
    /// replaced it (`build_tinted_mask_preview`): the oracle `tinted_mask_tile` must reproduce.
    fn legacy_build_tinted_mask_preview(mask: &egui::ColorImage, rgb: [u8; 3]) -> egui::ColorImage {
        let mut out = egui::ColorImage::filled(mask.size, Color32::TRANSPARENT);
        for (idx, src) in mask.pixels.iter().enumerate() {
            let alpha = src.a();
            if alpha == 0 {
                continue;
            }
            let preview_alpha = ((alpha as f32) * 0.45).round().clamp(1.0, 255.0) as u8;
            out.pixels[idx] = Color32::from_rgba_unmultiplied(rgb[0], rgb[1], rgb[2], preview_alpha);
        }
        out
    }

    /// A mask whose alpha walks every value, so every rounding case of the tint is covered.
    fn ramp_mask(w: usize, h: usize) -> egui::ColorImage {
        let pixels = (0..w * h).map(|i| Color32::from_white_alpha(u8::try_from(i % 256).unwrap_or(0))).collect();
        egui::ColorImage::new([w, h], pixels)
    }

    const RGB: [u8; 3] = [200, 40, 90];

    /// The per-tile tint equals the legacy whole-image tint, cropped, for any rect.
    #[test]
    fn a_tinted_tile_matches_the_legacy_whole_preview() {
        let mask = ramp_mask(37, 19);
        let whole = legacy_build_tinted_mask_preview(&mask, RGB);
        for rect in [PxRect::new(0, 0, 37, 19), PxRect::new(5, 3, 10, 7), PxRect::new(36, 18, 1, 1)] {
            let Ok(tile) = tinted_mask_tile(&mask, rect, RGB) else { panic!("rect {rect:?} is inside") };
            let Ok(expected) = crop_color_image(&whole, rect) else { panic!("rect {rect:?} is inside") };
            assert_eq!(tile, expected, "rect {rect:?}");
        }
        assert!(tinted_mask_tile(&mask, PxRect::new(30, 0, 10, 1), RGB).is_err(), "outside: an error, never a panic");
    }

    /// The upload deltas queued for the tiles of `tiles`: (tile index, `pos`, size).
    fn queued(ctx: &egui::Context, tiles: &TiledLayer) -> Vec<(usize, Option<[usize; 2]>, [usize; 2])> {
        let mut delta = ctx.tex_manager().write().take_delta();
        let mut uploads = Vec::new();
        if let Some(texture) = tiles.image.texture() {
            for index in 0..texture.grid().len() {
                let Some(deltas) = texture.texture(index).and_then(|handle| delta.set.get(&handle.id())) else { continue };
                uploads.extend(deltas.iter().map(|delta| (index, delta.pos, delta.image.size())));
            }
        }
        // No painter applies them here; dropping unapplied deltas is a debug assertion.
        delta.clear();
        uploads
    }

    /// A selection-tall mask (600 x 20000, far above the 2048 limit of a headless context) is
    /// uploaded as tiles, none above the limit; a later stroke re-uploads only the tiles it
    /// touches, whole, built from the current mask.
    #[test]
    fn a_tall_mask_is_tiled_and_a_stroke_re_uploads_only_its_tiles() {
        let ctx = egui::Context::default();
        let cap = ms_widgets::tiled_image::max_texture_side(&ctx);
        let size = [600, 20_000];
        let mut mask = egui::ColorImage::filled(size, Color32::TRANSPARENT);
        let mut layer = TintedMaskLayer::new("cleaning-test-mask", RGB, TextureOptions::LINEAR);
        layer.sync(&ctx, &mask, || "test mask".to_owned());
        let first = queued(&ctx, layer.tiles());
        assert_eq!(first.len(), size[1].div_ceil(EDIT_TILE_SIDE), "one upload per tile");
        assert!(first.iter().all(|(_, pos, tile)| pos.is_none() && tile[0] <= cap && tile[1] <= cap), "every tile under the {cap} limit");

        // A stroke across the border of tiles 1 and 2 (y = 2048).
        let mut brush = ms_tools::MaskBrush::default();
        brush.set_radius_px(4);
        brush.paint_mask_segment(&mut mask, 100, 2040, 100, 2056, false);
        let segment = ms_tools::LineSegmentPx { x0: 100, y0: 2040, x1: 100, y1: 2056 };
        let Some(rect) = segment.footprint(brush.radius_px(), ms_tools::BrushPainter::Disc, PxRect::new(0, 0, size[0], size[1])) else { panic!("inside") };
        layer.mark_dirty(rect);
        layer.sync(&ctx, &mask, || "test mask".to_owned());
        let second = queued(&ctx, layer.tiles());
        assert_eq!(second.iter().map(|(index, _, _)| *index).collect::<Vec<_>>(), vec![1, 2], "only the touched tiles");
        assert!(second.iter().all(|(_, pos, _)| pos.is_none()), "a dirty tile is re-uploaded whole");
        layer.sync(&ctx, &mask, || "test mask".to_owned());
        assert!(queued(&ctx, layer.tiles()).is_empty(), "nothing pending: nothing uploaded");

        layer.mark_all_dirty();
        layer.sync(&ctx, &mask, || "test mask".to_owned());
        assert_eq!(queued(&ctx, layer.tiles()).len(), first.len(), "a replaced mask re-uploads every tile");
    }

    /// A tall selection image goes up as tiles under the limit; a dirty rect re-uploads its tiles.
    #[test]
    fn a_tall_image_is_tiled_and_dirty_tiles_re_upload() {
        let ctx = egui::Context::default();
        let cap = ms_widgets::tiled_image::max_texture_side(&ctx);
        let image = egui::ColorImage::filled([3000, 2500], Color32::RED);
        let mut layer = TiledLayer::new("cleaning-test-image", TextureOptions::LINEAR);
        layer.sync_image(&ctx, &image, || "test image".to_owned());
        let first = queued(&ctx, &layer);
        assert_eq!(first.len(), 3 * 3);
        assert!(first.iter().all(|(_, _, tile)| tile[0] <= cap && tile[1] <= cap));
        layer.image.mark_dirty(PxRect::new(1020, 10, 10, 10));
        layer.sync_image(&ctx, &image, || "test image".to_owned());
        assert_eq!(queued(&ctx, &layer).iter().map(|(index, _, _)| *index).collect::<Vec<_>>(), vec![0, 1]);
        layer.patch(&image, PxRect::new(1020, 10, 10, 10), || "test image".to_owned());
        assert_eq!(queued(&ctx, &layer), vec![(0, Some([1020, 10]), [4, 10]), (1, Some([0, 10]), [6, 10])], "a patch stays partial");
    }

    /// A grid error is latched by the owner and logged once: nothing uploads or draws afterwards,
    /// no panic; `clear` resets the latch.
    #[test]
    fn a_grid_error_is_latched() {
        let ctx = egui::Context::default();
        let mut layer = TiledLayer { image: TiledImage::new("cleaning-test-zero", TextureOptions::LINEAR, 0) };
        let image = egui::ColorImage::filled([4, 4], Color32::RED);
        layer.sync_image(&ctx, &image, || "test image".to_owned());
        assert!(layer.image.is_failed() && !layer.is_resident());
        layer.sync_image(&ctx, &image, || "test image".to_owned());
        assert!(queued(&ctx, &layer).is_empty());
        layer.image.clear();
        assert!(!layer.image.is_failed(), "a clear resets the latch");
    }
}
