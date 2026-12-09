/*
File: crates/ms-widgets/src/tiled_image/image.rs

Purpose:
`TiledImage`: "a whole image as a tiled texture" for callers that hold the image (a `ColorImage`,
prepared tiles, or a per-tile source) and only want it on screen at any size. It owns at most one
`TiledTexture`, rebuilds the grid when the image size or the backend's tile side changes, crops
only the tiles that need an upload, and patches resident tiles in place (`set_partial`).

Key items:
- `TiledImage`: sync (`sync`, `sync_prepared`, `sync_with`), dirty marking, patch uploads, paint
  (`paint_fitted`, `paint_fitted_clipped`, `paint_mapped`, `paint_deformed`), the widget `show`,
  residency queries
- the logged variants `sync_logged`, `sync_with_logged`, `sync_prepared_logged`, `patch_logged`
  and `is_failed`: the ONE "tiling failed -> log once, draw nothing" policy, with its latch
- `PatchError`: why a patch upload was refused

Notes:
GUI thread only (uploads and paint need the `Context` / `Painter`). The grid side is
`min(preferred, max_texture_side)` via `TileGrid::for_context`, so no tile can exceed the backend
limit (the cause of the typing-tab crash on a 760x18561 layer). A zero-sized image drops every
texture. The plain `sync*` / `patch` return errors and log nothing; the `*_logged` variants log a
failure once (`ms_log`), drop the textures and latch until `clear` or a different geometry. Tiles
the crate rejects are logged by the crate.
*/

use std::sync::Arc;

use egui::{Color32, Pos2, Rect};
use ms_log::runtime_log;

use super::deform::DeformSubdivision;
use super::{
    GridError, PaintReport, Placement, PreparedTiles, PxRect, SplitError, TileContent, TileGrid, TileSource, TiledTexture, UploadBudget,
    UploadReport, UploadScope, crop_color_image, max_texture_side, paint,
};

/// Why [`TiledImage::patch`] refused a patch upload.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PatchError {
    /// The image handed in is not the size the tiles were built for.
    #[error("patch image is {}x{} but the tiled image is {}x{}", actual[0], actual[1], expected[0], expected[1])]
    SizeMismatch {
        /// The tiled image's size, `[width, height]`.
        expected: [usize; 2],
        /// The size of the image passed to `patch`.
        actual: [usize; 2],
    },
    /// The patch rect lies outside the image, or the image's pixel buffer does not match its size.
    #[error(transparent)]
    Split(#[from] SplitError),
}

/// A whole image shown as a grid of GPU textures, each at most the backend's maximum texture side.
///
/// Holds no pixels: every sync hands the current image (or a source) in, and only pending tiles
/// are cropped from it. Not `Clone` (it owns GPU textures, like `TiledTexture`).
#[derive(Debug)]
pub struct TiledImage {
    /// The texture set of the current size; `None` before the first sync, for a zero-sized image,
    /// after `clear`, or after a grid error.
    texture: Option<TiledTexture>,
    /// Texture name prefix in egui's texture manager (`"{prefix}-{tile index}"`).
    name_prefix: String,
    /// Sampling options of every tile.
    options: egui::TextureOptions,
    /// Requested tile side, capped by the backend on every sync.
    preferred_tile_side: usize,
    /// The geometry a `*_logged` operation failed on (already logged, textures dropped); `None`
    /// while healthy. See [`TiledImage::is_failed`] for the reset rule.
    failed: Option<FailedGeometry>,
}

/// The geometry a logged tiling failure is latched on: the image size and the effective tile side
/// (`min(preferred, max_texture_side)`). A grid error is a pure function of these two, so a sync
/// of the same geometry can never succeed and is skipped instead of retried and re-logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FailedGeometry {
    /// `[width, height]` in pixels.
    image_size: [usize; 2],
    /// Tile side the grid was (or would have been) built with.
    tile_side: usize,
}

impl TiledImage {
    /// An empty tiled image (no GPU work until the first sync). `preferred_tile_side` is capped at
    /// the backend's `max_texture_side` on every sync; usually [`super::EDIT_TILE_SIDE`] or
    /// [`super::PORTABLE_TILE_SIDE`]. A zero side makes every sync of a non-empty image fail with
    /// [`GridError::ZeroTileSide`].
    #[must_use]
    pub fn new(name_prefix: impl Into<String>, options: egui::TextureOptions, preferred_tile_side: usize) -> Self {
        Self { texture: None, name_prefix: name_prefix.into(), options, preferred_tile_side, failed: None }
    }

    /// Makes the tiles match `image`: rebuilds the grid when its size (or the backend's tile side)
    /// changed — every tile pending, old textures freed — then uploads the pending tiles `budget`
    /// allows, cropping ONLY those from `image`. A zero-sized image drops every texture and
    /// returns an empty report. An `image` whose pixel buffer does not match its size gets its
    /// tiles rejected (logged once by the crate), never a panic.
    ///
    /// # Errors
    /// [`GridError`] when the grid cannot be built (zero tile side, an image too large to address,
    /// too many tiles); the textures are dropped.
    pub fn sync(&mut self, ctx: &egui::Context, image: &egui::ColorImage, budget: &mut UploadBudget) -> Result<UploadReport, GridError> {
        let mut source = |_: &TileGrid, _: usize, rect: PxRect| match crop_color_image(image, rect) {
            Ok(tile) => TileContent::Image(Arc::new(tile)),
            Err(error) => TileContent::Invalid(error.to_string()),
        };
        self.sync_with(ctx, image.size, &mut source, budget)
    }

    /// Uploads tiles split on a worker: the grid is `prepared.grid()` (rebuilt when it differs
    /// from the current one), and pending tiles are handed out by reference. Tiles larger than
    /// the backend limit (split with too large a side) are rejected and logged by the crate. A
    /// zero-sized grid drops every texture.
    ///
    /// # Errors
    /// [`GridError::TooManyTiles`] when the prepared grid cannot be materialized.
    pub fn sync_prepared(&mut self, ctx: &egui::Context, prepared: &mut PreparedTiles, budget: &mut UploadBudget) -> Result<UploadReport, GridError> {
        let grid = *prepared.grid();
        if grid.is_empty() {
            self.texture = None;
            return Ok(UploadReport::default());
        }
        let texture = self.texture_for_grid(grid)?;
        Ok(texture.upload(ctx, prepared, budget, UploadScope::All))
    }

    /// Uploads pending tiles of an image of `size` from `source` (asked only for tiles the budget
    /// allows; see `TileSource`), rebuilding the grid on a size or tile-side change. A zero-sized
    /// image drops every texture.
    ///
    /// # Errors
    /// As [`TiledImage::sync`].
    pub fn sync_with(&mut self, ctx: &egui::Context, size: [usize; 2], source: &mut impl TileSource, budget: &mut UploadBudget) -> Result<UploadReport, GridError> {
        if size[0] == 0 || size[1] == 0 {
            self.texture = None;
            return Ok(UploadReport::default());
        }
        let grid = match TileGrid::for_context(ctx, size, self.preferred_tile_side) {
            Ok(grid) => grid,
            Err(error) => {
                self.texture = None;
                return Err(error);
            }
        };
        let texture = self.texture_for_grid(grid)?;
        Ok(texture.upload(ctx, source, budget, UploadScope::All))
    }

    /// The texture set for `grid`: the current one when its grid matches, else a new one (all
    /// tiles pending). On error nothing is kept.
    fn texture_for_grid(&mut self, grid: TileGrid) -> Result<&mut TiledTexture, GridError> {
        if self.texture.as_ref().is_some_and(|texture| *texture.grid() != grid) {
            self.texture = None;
        }
        match &mut self.texture {
            Some(texture) => Ok(texture),
            slot @ None => Ok(slot.insert(TiledTexture::new(grid, self.name_prefix.clone(), self.options)?)),
        }
    }

    /// Marks every tile sharing a pixel with `rect` for re-upload on the next sync (clamped to the
    /// image; nothing happens before the first sync).
    pub fn mark_dirty(&mut self, rect: PxRect) {
        if let Some(texture) = &mut self.texture {
            texture.mark_dirty(rect);
        }
    }

    /// Marks every tile for re-upload on the next sync.
    pub fn mark_all_dirty(&mut self) {
        if let Some(texture) = &mut self.texture {
            texture.mark_all_dirty();
        }
    }

    /// Switches the sampling options; `true` only on a real change, which re-uploads every resident
    /// tile on the next sync (their old textures keep drawing meanwhile). Cheap when unchanged.
    pub fn set_options(&mut self, options: egui::TextureOptions) -> bool {
        if options == self.options {
            return false;
        }
        self.options = options;
        if let Some(texture) = &mut self.texture {
            texture.set_options(options);
        }
        true
    }

    /// Uploads `rect` of `image` into every RESIDENT tile it touches, in place
    /// (`TextureHandle::set_partial` of `rect ∩ tile`, same `TextureId`), without waiting for a
    /// sync. Every touched tile WITHOUT a texture — still pending, known empty (its source
    /// answered `TileContent::Empty`) or rejected — is marked dirty instead, so the next sync
    /// crops it whole from the image it is then handed (a known-empty tile would otherwise keep
    /// showing nothing). An empty `rect`, or a call before the first sync, does nothing.
    ///
    /// # Errors
    /// [`PatchError::SizeMismatch`] when `image` is not the size of the tiled image;
    /// [`PatchError::Split`] when `rect` is not inside the image or `image.pixels` does not match
    /// `image.size`. Nothing is uploaded or marked on error.
    pub fn patch(&mut self, image: &egui::ColorImage, rect: PxRect) -> Result<(), PatchError> {
        let Some(texture) = &mut self.texture else { return Ok(()) };
        let grid = *texture.grid();
        if image.size != grid.image_size() {
            return Err(PatchError::SizeMismatch { expected: grid.image_size(), actual: image.size });
        }
        // An empty rect is a no-op wherever it sits (documented contract), so it is answered
        // before the bounds check.
        if rect.is_empty() {
            return Ok(());
        }
        let whole = PxRect::new(0, 0, image.size[0], image.size[1]);
        if rect.intersect(whole) != rect {
            return Err(SplitError::RectOutOfBounds { rect, image_size: image.size }.into());
        }
        // Crop every part before the first upload or mark, so a bad buffer changes nothing at all.
        let mut parts = Vec::new();
        let mut without_texture = Vec::new();
        for index in grid.tiles_intersecting(rect) {
            let Some(tile) = grid.tile_rect(index) else { continue };
            let Some(handle) = texture.texture(index) else {
                without_texture.push(index);
                continue;
            };
            let part = rect.intersect(tile);
            parts.push((handle.clone(), [part.x - tile.x, part.y - tile.y], crop_color_image(image, part)?));
        }
        for index in without_texture {
            texture.mark_tile_dirty(index);
        }
        for (mut handle, offset, pixels) in parts {
            // A clone shares the texture (refcounted id), so the update lands in the tile's texture.
            handle.set_partial(offset, pixels, texture.options());
        }
        Ok(())
    }

    /// `true` while a `*_logged` operation's failure is latched: it was logged (one line per failed
    /// geometry), the textures were dropped and nothing is drawn. The ONE reset rule: the latch clears on [`Self::clear`],
    /// or when a logged sync is handed a different geometry (image size, or effective tile side
    /// `min(preferred, max_texture_side)`), which is then tried afresh. A logged operation on the
    /// latched geometry is skipped silently — a grid error is a pure function of that geometry, so
    /// retrying it could never succeed. The plain `sync*` / `patch` neither read nor set the latch.
    #[must_use]
    pub fn is_failed(&self) -> bool {
        self.failed.is_some()
    }

    /// [`Self::sync`] under the log-once policy: answers the upload report, or `None` when the
    /// image is not shown — a grid error now (logged once with `what()`, a caller-side name such as
    /// "the brush preview of page 3", textures dropped) or a failure latched for this geometry
    /// (see [`Self::is_failed`]). `what` is called only when a line is logged. Callers keep no
    /// latch of their own.
    pub fn sync_logged(&mut self, ctx: &egui::Context, image: &egui::ColorImage, budget: &mut UploadBudget, what: impl FnOnce() -> String) -> Option<UploadReport> {
        let geometry = self.context_geometry(ctx, image.size);
        if !self.admit(geometry) {
            return None;
        }
        let result = self.sync(ctx, image, budget);
        self.settle(result, geometry, "tile grid", what)
    }

    /// [`Self::sync_with`] under the log-once policy of [`Self::sync_logged`].
    pub fn sync_with_logged(
        &mut self,
        ctx: &egui::Context,
        size: [usize; 2],
        source: &mut impl TileSource,
        budget: &mut UploadBudget,
        what: impl FnOnce() -> String,
    ) -> Option<UploadReport> {
        let geometry = self.context_geometry(ctx, size);
        if !self.admit(geometry) {
            return None;
        }
        let result = self.sync_with(ctx, size, source, budget);
        self.settle(result, geometry, "tile grid", what)
    }

    /// [`Self::sync_prepared`] under the log-once policy of [`Self::sync_logged`]; the geometry
    /// is the prepared grid's (image size, tile side).
    pub fn sync_prepared_logged(
        &mut self,
        ctx: &egui::Context,
        prepared: &mut PreparedTiles,
        budget: &mut UploadBudget,
        what: impl FnOnce() -> String,
    ) -> Option<UploadReport> {
        let grid = *prepared.grid();
        let geometry = FailedGeometry { image_size: grid.image_size(), tile_side: grid.tile_side() };
        if !self.admit(geometry) {
            return None;
        }
        let result = self.sync_prepared(ctx, prepared, budget);
        self.settle(result, geometry, "prepared tile grid", what)
    }

    /// [`Self::patch`] under the log-once policy: `true` when the patch was applied (or had
    /// nothing to do); `false` when it was refused — logged once with `what()`, the textures
    /// dropped and the CURRENT geometry latched, so the image draws nothing until [`Self::clear`]
    /// or a logged sync of another geometry — or when a failure is already latched.
    pub fn patch_logged(&mut self, image: &egui::ColorImage, rect: PxRect, what: impl FnOnce() -> String) -> bool {
        if self.failed.is_some() {
            return false;
        }
        // Before the first sync there is nothing to patch (`patch` answers `Ok`); otherwise the
        // current grid is the geometry a refusal latches.
        let Some(grid) = self.texture.as_ref().map(|texture| *texture.grid()) else { return true };
        let Err(error) = self.patch(image, rect) else { return true };
        let geometry = FailedGeometry { image_size: grid.image_size(), tile_side: grid.tile_side() };
        self.fail(geometry, "patch", what, &error);
        false
    }

    /// The geometry a sync of an image of `size` would build against `ctx`'s backend.
    fn context_geometry(&self, ctx: &egui::Context, size: [usize; 2]) -> FailedGeometry {
        FailedGeometry { image_size: size, tile_side: self.preferred_tile_side.min(max_texture_side(ctx)) }
    }

    /// Whether a logged sync of `geometry` may run: `false` when exactly that geometry is latched;
    /// a different geometry clears the latch (the reset rule of [`Self::is_failed`]).
    fn admit(&mut self, geometry: FailedGeometry) -> bool {
        match self.failed {
            Some(latched) if latched == geometry => false,
            Some(_) => {
                self.failed = None;
                true
            }
            None => true,
        }
    }

    /// Turns a sync result into the logged answer: the report, or `None` after [`Self::fail`].
    fn settle(&mut self, result: Result<UploadReport, GridError>, geometry: FailedGeometry, stage: &str, what: impl FnOnce() -> String) -> Option<UploadReport> {
        match result {
            Ok(report) => Some(report),
            Err(error) => {
                self.fail(geometry, stage, what, &error);
                None
            }
        }
    }

    /// Logs `error` (one line, only when not yet latched), drops every texture and latches
    /// `geometry`.
    fn fail(&mut self, geometry: FailedGeometry, stage: &str, what: impl FnOnce() -> String, error: &dyn std::fmt::Display) {
        if self.failed.is_none() {
            let [width, height] = geometry.image_size;
            runtime_log::log_error(format!(
                "[tiled-image] {} ({width}x{height} px, tile side {}) is not shown: {stage} failed: {error}",
                what(),
                geometry.tile_side
            ));
        }
        self.failed = Some(geometry);
        self.texture = None;
    }

    /// Draws the whole image stretched over `rect` (`Placement::fitted`), tiles outside `cull`
    /// skipped; nothing before the first sync.
    pub fn paint_fitted(&mut self, painter: &egui::Painter, rect: Rect, cull: Rect, tint: Color32) -> PaintReport {
        match &mut self.texture {
            Some(texture) => {
                let placement = Placement::fitted(rect, texture.grid().image_size());
                texture.paint(painter, placement, cull, tint)
            }
            None => PaintReport::default(),
        }
    }

    /// [`Self::paint_fitted`] culled to the painter's own clip rect (`painter.clip_rect()`): the
    /// usual draw of a whole image over a UI rect. Nothing before the first sync or while failed.
    pub fn paint_fitted_clipped(&mut self, painter: &egui::Painter, rect: Rect, tint: Color32) -> PaintReport {
        self.paint_fitted(painter, rect, painter.clip_rect(), tint)
    }

    /// The tiled replacement of an `egui::Image` widget: allocates exactly `size` sensing `sense`
    /// (`Ui::allocate_exact_size`) and paints the image fitted over it, culled to the ui's clip
    /// rect, tinted `tint` (PREMULTIPLIED; `Color32::WHITE` for none). Before the first sync or
    /// while failed the widget still takes its place (layout and input stay stable) and shows
    /// nothing. Returns the widget's response.
    pub fn show(&mut self, ui: &mut egui::Ui, size: egui::Vec2, sense: egui::Sense, tint: Color32) -> egui::Response {
        let (rect, response) = ui.allocate_exact_size(size, sense);
        self.paint_fitted_clipped(ui.painter(), rect, tint);
        response
    }

    /// [`super::paint_mapped`] on this image; nothing before the first sync.
    pub fn paint_mapped(&mut self, painter: &egui::Painter, map_px: impl Fn(Pos2) -> Pos2, cull: Option<Rect>, tint: Color32) -> PaintReport {
        self.texture.as_mut().map_or_else(PaintReport::default, |texture| paint::paint_mapped(texture, painter, map_px, cull, tint))
    }

    /// [`super::paint_deformed`] on this image; nothing before the first sync.
    pub fn paint_deformed(
        &mut self,
        painter: &egui::Painter,
        subdivision: DeformSubdivision,
        sample_uv: impl Fn(f32, f32) -> Pos2,
        cull: Option<Rect>,
        tint: Color32,
    ) -> PaintReport {
        self.texture
            .as_mut()
            .map_or_else(PaintReport::default, |texture| paint::paint_deformed(texture, painter, subdivision, sample_uv, cull, tint))
    }

    /// The image size of the current grid, `None` when there is none.
    #[must_use]
    pub fn size(&self) -> Option<[usize; 2]> {
        self.texture.as_ref().map(|texture| texture.grid().image_size())
    }

    /// GPU bytes of the resident tiles.
    #[must_use]
    pub fn resident_bytes(&self) -> usize {
        self.texture.as_ref().map_or(0, TiledTexture::resident_bytes)
    }

    /// `Context::cumulative_frame_nr` of the last paint that drew a tile.
    #[must_use]
    pub fn last_painted_frame(&self) -> Option<u64> {
        self.texture.as_ref().and_then(TiledTexture::last_painted_frame)
    }

    /// Frees every texture, forgets the grid and clears the failure latch; the next sync starts over.
    pub fn clear(&mut self) {
        self.texture = None;
        self.failed = None;
    }

    /// The underlying texture set, for low-level access (per-tile handles, grid).
    #[must_use]
    pub fn texture(&self) -> Option<&TiledTexture> {
        self.texture.as_ref()
    }
}
