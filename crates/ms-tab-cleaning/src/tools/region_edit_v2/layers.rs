/*
File: region_edit_v2/layers.rs

Purpose:
The visual layers of a region frame: a stack of N paintable mask layers plus one colour MARKS
layer, and the processed-result layer that holds a consumer's output until it is merged into the
clean overlay.

Main responsibilities:
- keep one L8 mask buffer per layer (only `0` and `255`) plus an O(1) set-pixel counter
- keep one straight-alpha RGBA marks buffer (the user's colour annotation) plus an O(1)
  non-transparent-pixel counter
- keep every preview in lockstep with its buffer, and re-upload only the dirty patch
- show every frame-sized image (masks, marks, result) as a grid of GPU tiles
  (`ms_widgets::tiled_image::TiledImage`), never as one texture: a page-tall frame would exceed
  the backend's `max_texture_side`
- offer ONE ordered per-stroke undo history across mask strokes and marks strokes/rectangles,
  restoring buffer, counter and preview together
- paint the marks, then the mask layers in index order, into a screen rect

Key structures:
- `MaskLayerSpec`: what a consumer declares about one mask layer — its tint and its name
- `MaskStack`: geometry, the mask layers, the marks layer, the active index, the undo history
- `MaskLayer`: one layer's buffer, counter, preview, dirty box and tiles (private)
- `MarksLayer`: the marks buffer, counter, preview, dirty box and tiles (private)
- the GPU side of every layer is a `TiledLayer` (`tools/tiled_layer.rs`, shared with the
  legacy region editor and the stamp): a `TiledImage` under the crate's layer policy; a tiling
  error follows the owner's log-once latch (`TiledImage::is_failed`)
- `ResultLayer`: the processed image plus its lazily uploaded tiles; `Lineage` / `ResultPatch`:
  what a replacement shares with the image it replaces (patch uploads)

Key functions:
- `MaskStack::paint_segment`, `set_active_from_alpha`, `fill_enclosed_in_active`, `clear_all`,
  `push_undo`, `undo`
- `MaskStack::retint`: new layer colours over the same pixels, marks and undo (an equal-count
  engine switch)
- `MaskStack::paint_marks_segment`, `paint_marks_boxes`, `push_marks_undo`, `marks_rgba`
- `hollow_rect_boxes()`: the pixel boxes of an unfilled rectangle (pure)
- `MaskStack::ensure_textures`, `MaskStack::draw_marks`, `MaskStack::draw_masks`
- `ResultLayer::ensure_texture`, `ResultLayer::replace_image`, `ResultLayer::show_shared`,
  `ResultLayer::draw`

Notes:
Modelled on `Flux2SessionState` (`tools/ai_editor/engines/flux2_klein/session.rs`), with N mask
layers where that type has one.
Brush size policy is deliberately NOT here: the frame owns its `ms_tools::MaskBrush`es and hands
`radius_px()` to the paint calls, so this file adds no fourth copy of the size handling. The two
writers read that value differently: the mask writer as a RADIUS (`MaskBrush`'s own disc, `2r + 1`
px across), the marks writer as a DIAMETER (a stroke exactly that many px wide). The disc and the
segment walk are still ONE rasterizer (`Disc`, `visit_disc`, `for_each_stamp`) shared by both;
only the `Disc` they build differs. `ms_tools`' colour-image brush is not reused because it stamps
at a coarser cadence and reports no dirty box.

Contracts:
- A mask that did not come from the brush enters through `set_active_from_alpha`, the same door a
  stroke uses: it writes the ACTIVE layer only, binarizes to `0`/`255` (the layer invariant that
  keeps the counter exact) and SNAPSHOTS first, so a generated mask is one undo step. A buffer
  that is not exactly `width * height` bytes is refused having written nothing and taken no
  snapshot; the consumer checks the SHAPE (a transposed buffer has the right length), this checks
  the length. The host's «Сгенерировать маску» is the only caller.
- `fill_enclosed_in_active` fills what the active layer encloses through the one hole fill
  `ms_raster::fill_enclosed` (background flooded 4-connected from the border: a loop closed only by
  the frame edge encloses nothing, a diagonal-only wall still closes). Computed on a copy: nothing
  enclosed changes nothing and takes no undo step; otherwise the old buffer is ONE undo step,
  filled pixels are `255` and the counter grows by the returned count.
- The marks layer is owned by `MaskStack` but is not a mask layer: no spec, no index, never in
  `bytes(idx)`, drawn UNDER the masks; `resize` and `clear_all` cover it. Mask strokes, marks
  strokes and marks rectangles share ONE ordered undo history (an enum step, bounded by count and
  by a byte budget shared with the mask snapshots), so «Отменить мазок» takes back the latest
  gesture. It is allocated LAZILY (no buffer or texture until the first mark; an empty-layer
  snapshot is a marker; `resize` / `clear_all` release it). A mark REPLACES the pixel (straight
  alpha, never blended) and erases to transparent. Marks lock the frame like a mask (`is_blank` is
  the lock signal; `is_empty` stays masks-only) but never enable «Обработать».
- `ResultLayer`: a patch upload (`ResultPatch`) is trusted only within one `Lineage`, after the
  tiles exist, and only when it fits; anything else re-uploads every tile.
- GPU side: every layer is a `TiledImage` with the owner's edit tile side (`EDIT_TILE_SIDE`,
  capped at the backend's `max_texture_side`), uploaded with an unlimited budget so a stroke or
  a result shows in the frame it lands. A brush stroke stays patch-sized: the dirty box is
  uploaded with `TiledImage::patch` into the resident tiles it touches (one partial delta per
  tile), then a `sync` uploads only tiles still pending (first upload, new grid). A grid or patch
  error is logged ONCE per layer geometry (`ms_log`), the layer then draws nothing until its
  geometry is reset — never a single-texture fallback, never a panic.
Design and the decisions behind it: `dev-docs/region_edit_v2_plan.md`.
*/

use ms_log::runtime_log;
use eframe::egui;
use egui::{Color32, Rect, TextureOptions};
use crate::tools::tiled_layer::{MASK_PREVIEW_ALPHA_FACTOR, TiledLayer};
use ms_widgets::tiled_image::{PxRect, TileContent, TileGrid, crop_color_image};
use std::sync::Arc;

/// Snapshots kept per stack. The pinned API has no depth parameter, and an unbounded stack of
/// megapixel L8 buffers is a real memory risk, so the oldest snapshot is dropped past this depth.
const MAX_UNDO_STEPS: usize = 32;

/// Total bytes the undo history may hold. A marks snapshot costs 4 bytes per pixel, so a
/// large frame reaches the step bound only after hundreds of megabytes; the oldest snapshots
/// are dropped past this budget too, always keeping the most recent one. The budget is SHARED
/// by mask and marks snapshots (one history), so on a very large frame it also shortens the
/// mask history below `MAX_UNDO_STEPS` (16 steps of a 16 MP L8 layer).
const MAX_UNDO_BYTES: usize = 256 * 1024 * 1024;

/// Preview colour of a set pixel for a layer tinted with `tint`.
///
/// The tint's RGB is taken un-premultiplied (so a translucent tint is not darkened by a second
/// premultiplication) and its alpha is scaled by `MASK_PREVIEW_ALPHA_FACTOR`. A set pixel is never
/// fully transparent: the alpha floor is `1`.
fn preview_color(tint: Color32) -> Color32 {
    let [r, g, b, a] = tint.to_srgba_unmultiplied();
    let alpha = (f32::from(a) * MASK_PREVIEW_ALPHA_FACTOR)
        .round()
        .clamp(1.0, 255.0);
    // The clamp above pins the value to `1.0..=255.0`, so this cast is exact, not lossy.
    let alpha = alpha as u8;
    Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

/// Half-open pixel box `(x0, y0, x1, y1)`: preview pixels awaiting upload, or the area a
/// marks rectangle fills (`hollow_rect_boxes`).
pub type DirtyBox = (usize, usize, usize, usize);

// ---------------------------------------------------------------------------------------
// One mask layer
// ---------------------------------------------------------------------------------------

/// One paintable mask layer: the L8 buffer, its set-pixel counter, the tinted preview kept in
/// lockstep with the buffer, the pending upload box and the GPU tiles.
///
/// Invariants, all maintained by the writers in this file and relied on by `MaskStack`:
/// - `bytes` holds only `0` and `255`, which is what makes the counter maintainable in O(1);
/// - `set_px` equals the number of non-zero bytes;
/// - `preview.pixels[i]` is `TRANSPARENT` when `bytes[i] == 0` and `set_color` otherwise;
/// - `bytes.len() == preview.pixels.len() == w * h` of the owning stack.
struct MaskLayer {
    /// Preview colour of a set pixel, precomputed from the layer's tint.
    set_color: Color32,
    bytes: Vec<u8>,
    /// Non-zero byte count, kept in step with every write into `bytes`.
    ///
    /// The frame asks "is anything painted?" on EVERY frame (the answer is its lock state, D4 of
    /// the design), and answering it by scanning megapixel buffers would be pure waste.
    set_px: usize,
    preview: egui::ColorImage,
    tiles: TiledLayer,
    dirty: Option<DirtyBox>,
}

// A derive would print every pixel of the buffers and the preview; this prints the diagnostics
// that matter (geometry, counter, upload state) and never the pixels.
impl std::fmt::Debug for MaskLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaskLayer")
            .field("set_color", &self.set_color)
            .field("len", &self.bytes.len())
            .field("set_px", &self.set_px)
            .field("tiles", &self.tiles.image.size())
            .field("tiles_failed", &self.tiles.image.is_failed())
            .field("dirty", &self.dirty)
            .finish()
    }
}

impl MaskLayer {
    /// A layer with no geometry yet. `MaskStack::resize` gives it its buffers. `idx` only names
    /// its textures.
    fn blank(set_color: Color32, idx: usize) -> Self {
        Self {
            set_color,
            bytes: Vec::new(),
            set_px: 0,
            preview: egui::ColorImage::filled([0, 0], Color32::TRANSPARENT),
            // NEAREST: a mask must show crisp per-pixel edges when the canvas is zoomed in.
            tiles: TiledLayer::new(format!("region-edit-v2-mask-{idx}"), TextureOptions::NEAREST),
            dirty: None,
        }
    }

    /// Re-allocates the layer for `w * h == len` pixels and clears it.
    ///
    /// The tiles are dropped rather than patched: their grid no longer matches, so the next
    /// `ensure_texture` uploads a fresh set (and a new geometry may tile where the old failed).
    fn reset(&mut self, w: usize, h: usize, len: usize) {
        self.bytes.clear();
        self.bytes.resize(len, 0);
        self.set_px = 0;
        self.preview = egui::ColorImage::filled([w, h], Color32::TRANSPARENT);
        self.tiles.image.clear();
        self.dirty = None;
    }

    /// Clears every pixel, its set-pixel counter and its preview, and dirties the whole layer.
    fn clear(&mut self, w: usize, h: usize) {
        if self.bytes.is_empty() {
            return;
        }
        self.bytes.fill(0);
        self.set_px = 0;
        self.preview.pixels.fill(Color32::TRANSPARENT);
        self.mark_dirty(0, 0, w, h);
    }

    /// Writes `value` into every pixel `disc` anchored at `(cx, cy)` covers (`visit_disc`).
    ///
    /// `cx` and `cy` are `i64` because the pointer may sit far outside the mask and the caller
    /// interpolates along a segment; keeping the centre in a wide type means the scan box can be
    /// clamped without any wrapping arithmetic.
    fn stamp_disc(&mut self, w: usize, h: usize, cx: i64, cy: i64, disc: Disc, value: u8) {
        let color = if value == 0 {
            Color32::TRANSPARENT
        } else {
            self.set_color
        };
        let (bytes, set_px, preview) = (&mut self.bytes, &mut self.set_px, &mut self.preview.pixels);
        let changed = visit_disc(w, h, cx, cy, disc, |idx| {
            if bytes[idx] == value {
                return false;
            }
            bytes[idx] = value;
            // The buffer holds only 0 and 255, so a change is always a 0 <-> 255 transition
            // and the counter follows it exactly.
            if value == 0 {
                *set_px = set_px.saturating_sub(1);
            } else {
                *set_px = set_px.saturating_add(1);
            }
            preview[idx] = color;
            true
        });
        if let Some((x0, y0, x1, y1)) = changed {
            self.mark_dirty(x0, y0, x1, y1);
        }
    }

    /// Rebuilds the whole preview from `bytes` and marks it for upload.
    ///
    /// Used by undo: deriving the preview from the restored buffer is what makes the two provably
    /// consistent, and is why a snapshot stores 1 byte per pixel instead of the preview's 4. Used
    /// by `MaskStack::retint` for the same reason: a new colour is a preview change only.
    fn rebuild_preview(&mut self, w: usize, h: usize) {
        let color = self.set_color;
        for (pixel, byte) in self.preview.pixels.iter_mut().zip(self.bytes.iter()) {
            *pixel = if *byte == 0 { Color32::TRANSPARENT } else { color };
        }
        self.mark_dirty(0, 0, w, h);
    }

    /// Grows the pending upload box to cover the half-open `(x0, y0, x1, y1)`.
    fn mark_dirty(&mut self, x0: usize, y0: usize, x1: usize, y1: usize) {
        grow_dirty(&mut self.dirty, (x0, y0, x1, y1));
    }

    /// Uploads the preview, patching only the dirty box into the tiles already on the GPU.
    fn ensure_texture(&mut self, ctx: &egui::Context, idx: usize) {
        upload_preview(ctx, &mut self.tiles, &mut self.dirty, &self.preview, || format!("mask layer {idx}"));
    }
}

/// Brings `tiles` up to date with `preview`: the pending `dirty` box is uploaded into the
/// RESIDENT tiles it touches (`TiledImage::patch`, one partial delta per tile), then every tile
/// still pending — all of them on the first call or after a grid change — is uploaded whole.
///
/// A full re-upload of a megapixel overlay on every brush frame is the single most expensive
/// thing a painting tool can do; the patch keeps the cost proportional to the stroke. The budget
/// is unlimited so a stroke shows in the frame it was painted. An empty preview drops the tiles.
/// A grid or patch error is logged once by the owner's latch (`TiledImage::sync_logged` /
/// `patch_logged`); `what` names the layer there and is called only then, so the per-frame call
/// allocates nothing.
fn upload_preview(ctx: &egui::Context, tiles: &mut TiledLayer, dirty: &mut Option<DirtyBox>, preview: &egui::ColorImage, what: impl Fn() -> String) {
    let pending = dirty.take();
    if preview.pixels.is_empty() {
        tiles.image.clear();
        return;
    }
    if let Some((x0, y0, x1, y1)) = pending {
        let rect = PxRect::new(x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0));
        // Before the first sync this does nothing: the sync below uploads every tile whole. A
        // refused patch latched the current geometry: the sync below would be skipped anyway.
        if !tiles.patch(preview, rect, &what) {
            return;
        }
    }
    tiles.sync_image(ctx, preview, &what);
}

/// Grows `dirty` to cover the half-open `(x0, y0, x1, y1)`; an empty box changes nothing.
fn grow_dirty(dirty: &mut Option<DirtyBox>, (x0, y0, x1, y1): DirtyBox) {
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    *dirty = Some(match *dirty {
        Some((px0, py0, px1, py1)) => (px0.min(x0), py0.min(y0), px1.max(x1), py1.max(y1)),
        None => (x0, y0, x1, y1),
    });
}

/// The pixel set one brush stamp covers around its anchor pixel `(cx, cy)`, in DOUBLED
/// coordinates so a centre on a pixel corner stays integer: pixel `(cx + dx, cy + dy)` is in
/// the disc when `(2dx + offset)² + (2dy + offset)² <= span_sq`, and only pixels with
/// `-before <= dx, dy <= after` can be.
///
/// Two brushes share it with different meanings of their size value:
/// - `of_radius(r)` (the MASK brush, `ms_tools::MaskBrush`'s rule): centre on the anchor
///   pixel's centre, `dx² + dy² <= r²`, so `2r + 1` pixels across;
/// - `of_diameter(d)` (the MARKS brush): exactly `d` pixels across. An odd `d` is centred on
///   the anchor pixel's centre; an even `d` on the anchor pixel's TOP-LEFT corner, covering
///   `cx - d/2 ..= cx + d/2 - 1`. The anchor comes from a ROUNDED pointer position, so that
///   corner is the pixel corner nearest the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Disc {
    before: i64,
    after: i64,
    offset: i64,
    span_sq: i64,
}

impl Disc {
    /// The mask brush's disc of `radius` over a `w * h` buffer: `0` is treated as `1`, and a
    /// radius wider than the buffer's longest side is capped to it. The cap only bounds the scan;
    /// note that such a capped disc anchored at a corner does not reach the opposite corner
    /// (it is a disc, not a square), so for radii past the longest side the mask can differ
    /// from `MaskBrush`'s uncapped one.
    fn of_radius(radius: usize, w: usize, h: usize) -> Self {
        let r = index_to_i64(radius.clamp(1, w.max(h).max(1)));
        let span = r.saturating_mul(2);
        Self { before: r, after: r, offset: 0, span_sq: span.saturating_mul(span) }
    }

    /// The marks brush's disc `diameter` pixels across over a `w * h` buffer: `0` is treated as
    /// `1`, and a diameter past three times the buffer's longest side `L` is capped there. Such
    /// a disc has a radius of at least `1.5 L > sqrt(2) L`, so from any anchor inside the buffer
    /// it covers the whole buffer either way and the cap changes nothing painted from there.
    fn of_diameter(diameter: usize, w: usize, h: usize) -> Self {
        let d = index_to_i64(diameter.clamp(1, w.max(h).max(1).saturating_mul(3)));
        // Even: the centre is a pixel corner, half a pixel off every pixel centre, which the
        // doubled coordinates express as an offset of one.
        let offset = if d % 2 == 0 { 1 } else { 0 };
        Self { before: d / 2, after: (d - 1) / 2, offset, span_sq: d.saturating_mul(d) }
    }

    /// The largest distance, in pixels along one axis, from the anchor to a covered pixel.
    fn reach(self) -> i64 {
        self.before.max(self.after)
    }
}

/// Calls `visit(idx)` for every pixel of a `w * h` buffer that `disc` anchored at `(cx, cy)`
/// covers and returns the clamped scan box when any call answered `true` ("this pixel
/// changed"), `None` otherwise.
///
/// The ONE disc rasterizer of this file, shared by the mask and the marks writers. `cx` and `cy`
/// are `i64` because the pointer may sit far outside the buffer and the caller interpolates
/// along a segment; keeping the centre in a wide type means the scan box can be clamped without
/// any wrapping arithmetic. `idx` is always `< w * h`.
fn visit_disc(w: usize, h: usize, cx: i64, cy: i64, disc: Disc, mut visit: impl FnMut(usize) -> bool) -> Option<DirtyBox> {
    if w == 0 || h == 0 || disc.span_sq <= 0 {
        return None;
    }
    // Clamp the scan box into the buffer FIRST: every index below is then plain `usize`
    // arithmetic that provably cannot leave the buffer.
    let x0 = clamp_to_index(cx.saturating_sub(disc.before), w);
    let y0 = clamp_to_index(cy.saturating_sub(disc.before), h);
    let x1 = clamp_to_index(cx.saturating_add(disc.after).saturating_add(1), w);
    let y1 = clamp_to_index(cy.saturating_add(disc.after).saturating_add(1), h);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    // Doubled offset of a pixel from the disc centre along one axis.
    let doubled = |d: i64| d.saturating_mul(2).saturating_add(disc.offset);
    let x_base = index_to_i64(x0);
    let mut changed = false;
    for y in y0..y1 {
        let ey = doubled(index_to_i64(y) - cy);
        let ey_sq = ey.saturating_mul(ey);
        if ey_sq > disc.span_sq {
            continue;
        }
        let row = y * w;
        // `dx` is carried alongside `x` so the inner loop needs no per-pixel index-to-integer
        // conversion; the zip keeps the two exactly in step.
        for (dx, x) in (x_base - cx..).zip(x0..x1) {
            let ex = doubled(dx);
            if ex.saturating_mul(ex).saturating_add(ey_sq) > disc.span_sq {
                continue;
            }
            changed |= visit(row + x);
        }
    }
    changed.then_some((x0, y0, x1, y1))
}

/// Walks one brush segment from `from` to `to` over a `w * h` buffer and calls
/// `stamp(cx, cy)` once per anchor whose `disc` can reach it.
///
/// The ONE segment walk of this file, shared by the mask and the marks writers; only the
/// `disc` (built by `Disc::of_radius` / `of_diameter`) differs between them. One stamp per
/// pixel of the longer axis: consecutive discs then always overlap, so no gaps appear however
/// fast the pointer moves; `stamp_window` drops only stamps that cannot reach the buffer.
fn for_each_stamp(from: (i32, i32), to: (i32, i32), disc: Disc, w: usize, h: usize, mut stamp: impl FnMut(i64, i64)) {
    if w == 0 || h == 0 {
        return;
    }
    let (fx, fy) = (i64::from(from.0), i64::from(from.1));
    let (dx, dy) = (i64::from(to.0) - fx, i64::from(to.1) - fy);
    let steps = dx.abs().max(dy.abs());
    let Some((first, last)) = stamp_window((fx, fy), (dx, dy), steps, disc.reach(), w, h) else {
        return;
    };
    for step in first..=last {
        let (cx, cy) = if steps == 0 {
            (fx, fy)
        } else {
            (fx + interpolate(dx, step, steps), fy + interpolate(dy, step, steps))
        };
        stamp(cx, cy);
    }
}

/// The half-open pixel boxes `(x0, y0, x1, y1)` of an UNFILLED axis-aligned rectangle with
/// corners `a` and `b` (inclusive pixel coordinates, in any order) inside a `w * h` buffer.
///
/// Both corners are clamped into the buffer first. The walls are `thickness` pixels thick
/// (`0` is treated as `1`) and lie INSIDE the rectangle; when two opposite walls would meet or
/// overlap (`2 * thickness >= ` the side) the whole rectangle is one filled box. A side of ONE
/// pixel (a drag along the other axis) is widened to `thickness`, centred on the line, so a
/// straight drag draws a line as thick as the walls. The boxes are
/// disjoint. Empty for a buffer with no pixels.
#[must_use]
pub fn hollow_rect_boxes(w: usize, h: usize, a: (i32, i32), b: (i32, i32), thickness: usize) -> Vec<DirtyBox> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let clamp_x = |v: i32| clamp_to_index(i64::from(v), w - 1);
    let clamp_y = |v: i32| clamp_to_index(i64::from(v), h - 1);
    let (ax, bx) = (clamp_x(a.0), clamp_x(b.0));
    let (ay, by) = (clamp_y(a.1), clamp_y(b.1));
    // Half-open: the far corner is inclusive, so its box ends one past it.
    let (x0, x1) = (ax.min(bx), ax.max(bx) + 1);
    let (y0, y1) = (ay.min(by), ay.max(by) + 1);
    let t = thickness.max(1);
    // A drag along one axis (zero width or height) is a straight line, not a 1-pixel sliver:
    // it gets the wall thickness across, centred on the line and clamped to the buffer.
    let widen = |lo: usize, hi: usize, limit: usize| {
        if hi - lo > 1 {
            return (lo, hi);
        }
        let start = lo.saturating_sub(t / 2).min(limit.saturating_sub(t));
        (start, start.saturating_add(t).min(limit))
    };
    let (x0, x1) = widen(x0, x1, w);
    let (y0, y1) = widen(y0, y1, h);
    let wide = t.saturating_mul(2);
    if wide >= x1 - x0 || wide >= y1 - y0 {
        return vec![(x0, y0, x1, y1)];
    }
    vec![
        (x0, y0, x1, y0 + t),
        (x0, y1 - t, x1, y1),
        (x0, y0 + t, x0 + t, y1 - t),
        (x1 - t, y0 + t, x1, y1 - t),
    ]
}

// ---------------------------------------------------------------------------------------
// The marks layer
// ---------------------------------------------------------------------------------------

/// The colour marks layer: a straight-alpha RGBA buffer, its non-transparent pixel counter, the
/// premultiplied preview kept in lockstep with it, the pending upload box and the GPU tiles.
///
/// ALLOCATED LAZILY: a frame whose user never draws a mark must pay nothing for the layer — no
/// 8 bytes per pixel of buffers, no texture upload after every resize, no snapshot copy. The
/// layer is either UNALLOCATED (`rgba` and `preview` empty, `set_px == 0`, no tiles) or
/// allocated at the stack's geometry by the first write (`ensure_allocated`); `resize` and
/// `clear_all` return it to unallocated.
///
/// Invariants of an allocated layer, maintained by the writers below:
/// - `rgba` holds 4 STRAIGHT-alpha bytes per pixel, and a pixel with alpha `0` is exactly
///   `[0, 0, 0, 0]` (one canonical "unmarked" value);
/// - `set_px` equals the number of pixels with a non-zero alpha;
/// - `preview.pixels[i]` is the premultiplied form of pixel `i`;
/// - `rgba.len() == 4 * preview.pixels.len() == 4 * w * h` of the owning stack.
struct MarksLayer {
    rgba: Vec<u8>,
    set_px: usize,
    preview: egui::ColorImage,
    tiles: TiledLayer,
    dirty: Option<DirtyBox>,
}

// A derive would print every pixel; print the geometry, the counter and the upload state.
impl std::fmt::Debug for MarksLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MarksLayer")
            .field("len", &self.rgba.len())
            .field("set_px", &self.set_px)
            .field("tiles", &self.tiles.image.size())
            .field("tiles_failed", &self.tiles.image.is_failed())
            .field("dirty", &self.dirty)
            .finish()
    }
}

/// Texture name prefix of the marks layer's tiles.
const MARKS_TEXTURE_NAME: &str = "region-edit-v2-marks";

/// The canonical straight-alpha bytes of `color`: a fully transparent colour is `[0, 0, 0, 0]`.
fn straight_rgba(color: Color32) -> [u8; 4] {
    let rgba = color.to_srgba_unmultiplied();
    if rgba[3] == 0 { [0; 4] } else { rgba }
}

impl MarksLayer {
    /// An unallocated layer; the first marks write allocates it (`ensure_allocated`).
    fn blank() -> Self {
        Self {
            rgba: Vec::new(),
            set_px: 0,
            preview: egui::ColorImage::filled([0, 0], Color32::TRANSPARENT),
            // NEAREST: a mark must show crisp per-pixel edges when the canvas is zoomed in.
            tiles: TiledLayer::new(MARKS_TEXTURE_NAME, TextureOptions::NEAREST),
            dirty: None,
        }
    }

    /// Returns the layer to UNALLOCATED: buffers, counter and tiles are dropped. This is both
    /// the clear and the resize — an empty layer and an unallocated one mean the same thing, and
    /// tiles of the old geometry could not be patched anyway.
    fn release(&mut self) {
        *self = Self::blank();
    }

    /// Allocates an all-transparent `w * h` layer if it is not allocated yet. The tiles are
    /// uploaded on the next `ensure_textures`.
    fn ensure_allocated(&mut self, w: usize, h: usize) {
        if !self.rgba.is_empty() {
            return;
        }
        let Some(len) = w.checked_mul(h).and_then(|px| px.checked_mul(4)) else {
            return;
        };
        self.rgba = vec![0; len];
        self.set_px = 0;
        self.preview = egui::ColorImage::filled([w, h], Color32::TRANSPARENT);
        self.tiles.image.clear();
        self.dirty = None;
    }

    /// Writes `value` (canonical straight RGBA) into pixel `idx`; answers whether it changed.
    ///
    /// REPLACES the pixel, never blends: a mark drawn twice over itself must stay the colour
    /// the user picked, not accumulate towards opaque.
    fn put(&mut self, idx: usize, value: [u8; 4]) -> bool {
        let at = idx * 4;
        let Some(old) = self.rgba.get_mut(at..at + 4) else {
            return false;
        };
        if old == value {
            return false;
        }
        let was_set = old[3] != 0;
        old.copy_from_slice(&value);
        match (was_set, value[3] != 0) {
            (false, true) => self.set_px = self.set_px.saturating_add(1),
            (true, false) => self.set_px = self.set_px.saturating_sub(1),
            (false, false) | (true, true) => {}
        }
        self.preview.pixels[idx] = Color32::from_rgba_unmultiplied(value[0], value[1], value[2], value[3]);
        true
    }

    /// Writes `value` into every pixel `disc` anchored at `(cx, cy)` covers (`visit_disc`).
    fn stamp_disc(&mut self, w: usize, h: usize, cx: i64, cy: i64, disc: Disc, value: [u8; 4]) {
        if let Some(changed) = visit_disc(w, h, cx, cy, disc, |idx| self.put(idx, value)) {
            grow_dirty(&mut self.dirty, changed);
        }
    }

    /// Writes `value` into every pixel of the half-open box, which must lie inside the layer.
    fn fill_box(&mut self, w: usize, (x0, y0, x1, y1): DirtyBox, value: [u8; 4]) {
        let mut changed = false;
        for y in y0..y1 {
            for x in x0..x1 {
                changed |= self.put(y * w + x, value);
            }
        }
        if changed {
            grow_dirty(&mut self.dirty, (x0, y0, x1, y1));
        }
    }

    /// Rebuilds the whole preview and the counter from `rgba` and marks it for upload — the undo
    /// path, which restores only the buffer. `rgba` must already hold `4 * w * h` bytes.
    fn rebuild_from_rgba(&mut self, w: usize, h: usize) {
        if self.preview.size != [w, h] {
            self.preview = egui::ColorImage::filled([w, h], Color32::TRANSPARENT);
            self.tiles.image.clear();
        }
        let mut set_px = 0usize;
        for (pixel, rgba) in self.preview.pixels.iter_mut().zip(self.rgba.as_chunks::<4>().0) {
            *pixel = Color32::from_rgba_unmultiplied(rgba[0], rgba[1], rgba[2], rgba[3]);
            set_px += usize::from(rgba[3] != 0);
        }
        self.set_px = set_px;
        grow_dirty(&mut self.dirty, (0, 0, w, h));
    }
}

/// Clamps a pixel coordinate into `0..=limit` without a lossy cast.
fn clamp_to_index(value: i64, limit: usize) -> usize {
    if value <= 0 {
        return 0;
    }
    match usize::try_from(value) {
        Ok(value) => value.min(limit),
        Err(_) => limit,
    }
}

/// Widens a buffer index for the distance arithmetic. Indices come from buffers that fit in memory,
/// so the saturation branch is unreachable in practice and only keeps the conversion total.
fn index_to_i64(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// `delta * step / steps`, the position of one stamp along a segment.
///
/// The multiply is done in `i128` because both factors span the full `i32` range and their product
/// would overflow `i64`. The quotient is bounded by `delta`, so the narrowing back always succeeds;
/// the fallback exists only to keep the conversion total and cannot be reached.
fn interpolate(delta: i64, step: i64, steps: i64) -> i64 {
    let scaled = i128::from(delta) * i128::from(step) / i128::from(steps);
    i64::try_from(scaled).unwrap_or(delta)
}

/// The inclusive range of stamp indices whose disc can still reach a `w * h` mask, or `None` when
/// no stamp of the segment can.
///
/// A stamp whose anchor is further than `reach` (`Disc::reach`) outside the mask clips away pixel-for-pixel, so
/// narrowing the loop to this window cannot change what gets painted. It exists because the loop is
/// otherwise proportional to the segment's length in mask pixels, and a segment spanning the whole
/// `i32` range would step through billions of no-ops on the GUI thread.
fn stamp_window(
    from: (i64, i64),
    delta: (i64, i64),
    steps: i64,
    reach: i64,
    w: usize,
    h: usize,
) -> Option<(i64, i64)> {
    if steps <= 0 {
        return Some((0, 0));
    }
    let (x0, x1) = axis_window(from.0, delta.0, steps, -reach, index_to_i64(w) - 1 + reach)?;
    let (y0, y1) = axis_window(from.1, delta.1, steps, -reach, index_to_i64(h) - 1 + reach)?;
    let first = x0.max(y0);
    let last = x1.min(y1);
    (first <= last).then_some((first, last))
}

/// One axis of `stamp_window`: the step indices for which `f + delta * step / steps` stays within
/// `lo..=hi`, widened by one step on each side so a disc that only just reaches the mask is kept.
fn axis_window(f: i64, delta: i64, steps: i64, lo: i64, hi: i64) -> Option<(i64, i64)> {
    if delta == 0 {
        // The axis never moves: either the whole segment is in range on it, or none of it is.
        return (f >= lo && f <= hi).then_some((0, steps));
    }
    // Every magnitude here is bounded by the i32 coordinate range times `steps`, which f64 carries
    // with an absolute error far below one step; the one-step widening below absorbs it either way.
    let steps_f = steps as f64;
    let scale = steps_f / delta as f64;
    let a = (lo - f) as f64 * scale;
    let b = (hi - f) as f64 * scale;
    let (t0, t1) = if a <= b { (a, b) } else { (b, a) };
    // Clamping before the cast keeps both ends inside `0..=steps`, so neither conversion is lossy.
    let first = t0.floor().clamp(0.0, steps_f) as i64;
    let last = t1.ceil().clamp(0.0, steps_f) as i64;
    Some((
        first.saturating_sub(1).max(0),
        last.saturating_add(1).min(steps),
    ))
}

// ---------------------------------------------------------------------------------------
// The stack
// ---------------------------------------------------------------------------------------

/// What a consumer declares about one mask layer it wants painted.
///
/// It lives in the FRAMEWORK rather than in the consumer that reads it, because the frame owns
/// both halves: the tint drives `MaskStack`'s preview and the key names the layer in the frame's
/// own chrome. A consumer-side trait re-exports this type instead of defining a twin, so the two
/// descriptions of a layer can never drift apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaskLayerSpec {
    /// Preview colour of the layer inside the frame. Should be opaque: `MaskStack` scales its
    /// alpha to `MASK_PREVIEW_ALPHA_FACTOR` itself so the mask stays translucent over the page.
    pub tint: Color32,
    /// Catalog key of the layer's name, resolved at DRAW time so it follows a language switch.
    /// Never a literal user-visible string.
    pub label_key: &'static str,
}

/// One undo snapshot: the state of ONE layer before a stroke — a mask layer or the marks layer.
///
/// One enum in one history is what makes «Отменить мазок» undo the LATEST stroke whichever
/// layer it went into.
#[derive(Debug)]
enum UndoStep {
    /// Mask layer `layer` before a stroke, a generated fill or an enclosed-area fill.
    Mask { layer: usize, bytes: Vec<u8>, set_px: usize },
    /// The marks layer before a marks stroke or rectangle; the counter and the preview are
    /// re-derived from the bytes on undo. `None` is the marker for an empty (or unallocated)
    /// layer: snapshotting nothing must not cost 4 bytes per pixel.
    Marks { rgba: Option<Vec<u8>> },
}

impl UndoStep {
    /// Bytes this snapshot holds, for the history's memory budget.
    fn byte_len(&self) -> usize {
        match self {
            Self::Mask { bytes, .. } => bytes.len(),
            Self::Marks { rgba } => rgba.as_ref().map_or(0, Vec::len),
        }
    }
}

/// The frame's paintable layers: N independent L8 masks over the same geometry, one of them
/// active, plus one colour marks layer.
///
/// The layer count is fixed at construction (`tints.len()`); nothing here assumes two. Mask
/// painting always targets the active layer. The marks layer is NOT one of the N layers: it has
/// no spec, no index and never reaches `bytes(idx)`; it is owned here only so that `resize`,
/// `clear_all` and the one undo history cover it. `is_empty` answers for the MASK layers (what
/// «Обработать» needs); the frame's lock signal (D4 of the design) is `is_blank`, which also
/// counts the marks.
#[derive(Debug)]
pub struct MaskStack {
    w: usize,
    h: usize,
    layers: Vec<MaskLayer>,
    active: usize,
    marks: MarksLayer,
    /// Most recent snapshot last. Cleared whenever a snapshot could no longer be applied safely.
    undo: Vec<UndoStep>,
}

impl MaskStack {
    /// Creates a `w * h` stack with one layer per entry of `tints`, all empty.
    ///
    /// `tints[i]` is the preview colour of layer `i` and should be opaque; its alpha is scaled to
    /// `MASK_PREVIEW_ALPHA_FACTOR` so the mask stays translucent over the page. An empty `tints`
    /// is a programming error: it yields a stack with no layers, on which every operation is a
    /// no-op, and it is logged rather than panicking.
    #[must_use]
    pub fn new(w: usize, h: usize, tints: &[Color32]) -> Self {
        if tints.is_empty() {
            runtime_log::log_warn(
                "[region-edit-v2] MaskStack::new got no tints: the stack has no layers and every paint call is a no-op",
            );
        }
        let mut stack = Self {
            w: 0,
            h: 0,
            layers: tints
                .iter()
                .enumerate()
                .map(|(idx, tint)| MaskLayer::blank(preview_color(*tint), idx))
                .collect(),
            active: 0,
            marks: MarksLayer::blank(),
            undo: Vec::new(),
        };
        // One allocation path for both construction and resize, so the geometry guard lives once.
        stack.resize(w, h);
        stack
    }

    /// Mask geometry in page pixels, `(width, height)`.
    #[must_use]
    pub fn size(&self) -> (usize, usize) {
        (self.w, self.h)
    }

    #[must_use]
    pub fn layer_count(&self) -> usize {
        self.layers.len()
    }

    /// Index of the layer `paint_segment` and `push_undo` operate on.
    #[must_use]
    pub fn active(&self) -> usize {
        self.active
    }

    /// Selects the layer to paint into.
    ///
    /// An out-of-range `idx` is REFUSED: the active layer is left unchanged and nothing panics, so
    /// a stale index held by a panel can never redirect a stroke into a different layer.
    pub fn set_active(&mut self, idx: usize) {
        if idx < self.layers.len() {
            self.active = idx;
        }
    }

    /// Gives layer `i` the preview colour of `tints[i]` and recolours its preview from its bytes;
    /// returns whether it did.
    ///
    /// Nothing but the colour changes: every buffer, set-pixel counter, the active index, the
    /// marks layer and the whole undo history stay (a snapshot holds bytes, never a colour), so
    /// an engine switch between two engines with the same layer count keeps the user's work.
    /// A `tints` of another length than the stack's layer count is REFUSED, changing nothing:
    /// layer `i` would otherwise take the colour of a different layer's meaning.
    pub fn retint(&mut self, tints: &[Color32]) -> bool {
        if tints.len() != self.layers.len() {
            return false;
        }
        let (w, h) = (self.w, self.h);
        for (layer, tint) in self.layers.iter_mut().zip(tints) {
            layer.set_color = preview_color(*tint);
            layer.rebuild_preview(w, h);
        }
        true
    }

    /// Re-sizes the stack to `w * h` and CLEARS every layer and the marks, along with the undo
    /// history.
    ///
    /// Losing painted work here is legal only because of decision D4 of the design: a non-empty
    /// stack LOCKS the frame, and a locked frame can be neither moved nor resized. A resize can
    /// therefore never reach a stack that holds work — this clear is the consequence of that
    /// invariant, not a shortcut around it. The undo history goes too: its snapshots describe the
    /// previous geometry and could not be applied to the new buffers.
    pub fn resize(&mut self, w: usize, h: usize) {
        let (w, h, len) = match w.checked_mul(h) {
            Some(len) => (w, h, len),
            None => {
                // Unreachable for any real page rect; refuse the geometry instead of overflowing.
                runtime_log::log_error(format!(
                    "[region-edit-v2] mask size {w}x{h} overflows usize; the mask stack is left empty"
                ));
                (0, 0, 0)
            }
        };
        self.w = w;
        self.h = h;
        for layer in &mut self.layers {
            layer.reset(w, h, len);
        }
        self.marks.release();
        self.undo.clear();
    }

    /// Whether NO mask layer holds a painted pixel. O(1) per layer — the counters are maintained
    /// by the writers, never recomputed. The marks do not count: this is what «Обработать» asks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.layers.iter().all(|layer| layer.set_px == 0)
    }

    /// Whether the marks layer holds no visible pixel. O(1).
    #[must_use]
    pub fn marks_is_empty(&self) -> bool {
        self.marks.set_px == 0
    }

    /// Whether neither a mask layer nor the marks hold anything. O(1). This is the frame's lock
    /// signal: marks are the user's work exactly like a mask.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.is_empty() && self.marks_is_empty()
    }

    /// Marked (non-transparent) pixel count of the marks layer.
    #[must_use]
    pub fn marks_set_px(&self) -> usize {
        self.marks.set_px
    }

    /// The marks layer: 4 STRAIGHT-alpha bytes per pixel, row-major, `4 * w * h` bytes; an
    /// unmarked pixel is `[0, 0, 0, 0]`. EMPTY while the layer is unallocated, which implies
    /// `marks_is_empty()` — read the counter, not the length, to ask whether anything is drawn.
    #[must_use]
    pub fn marks_rgba(&self) -> &[u8] {
        &self.marks.rgba
    }

    /// Paints one brush segment from `from` to `to` into the MARKS layer with `color`, or
    /// erases it to transparent. Same coordinates and segment walk as `paint_segment`, but the
    /// brush value is a DIAMETER: the stroke is exactly `diameter` pixels wide (`0` is treated
    /// as `1`; `Disc::of_diameter` says where an even width is centred). A pixel is REPLACED by
    /// the colour (straight alpha), never blended.
    pub fn paint_marks_segment(&mut self, from: (i32, i32), to: (i32, i32), diameter: usize, color: Color32, erase: bool) {
        let (w, h) = (self.w, self.h);
        let value = if erase { [0; 4] } else { straight_rgba(color) };
        if value[3] == 0 && self.marks.rgba.is_empty() {
            // Erasing (or painting transparency) over an unallocated layer changes nothing.
            return;
        }
        self.marks.ensure_allocated(w, h);
        let marks = &mut self.marks;
        let disc = Disc::of_diameter(diameter, w, h);
        for_each_stamp(from, to, disc, w, h, |cx, cy| marks.stamp_disc(w, h, cx, cy, disc, value));
    }

    /// Fills the half-open `boxes` of the MARKS layer with `color`, or erases them to
    /// transparent. A box is clipped to the layer first, so a stale box cannot index past it.
    /// `hollow_rect_boxes` produces exactly what this consumes.
    pub fn paint_marks_boxes(&mut self, boxes: &[DirtyBox], color: Color32, erase: bool) {
        let (w, h) = (self.w, self.h);
        let value = if erase { [0; 4] } else { straight_rgba(color) };
        if value[3] == 0 && self.marks.rgba.is_empty() {
            return;
        }
        self.marks.ensure_allocated(w, h);
        for &(x0, y0, x1, y1) in boxes {
            let (x1, y1) = (x1.min(w), y1.min(h));
            if x0 < x1 && y0 < y1 {
                self.marks.fill_box(w, (x0, y0, x1, y1), value);
            }
        }
    }

    /// Snapshots the marks layer so the next marks stroke or rectangle can be undone. Call it
    /// once when the gesture begins; it shares the one history with the mask strokes.
    pub fn push_marks_undo(&mut self) {
        let rgba = (self.marks.set_px != 0).then(|| self.marks.rgba.clone());
        self.push_step(UndoStep::Marks { rgba });
    }

    /// Appends `step`, dropping the oldest snapshots past `MAX_UNDO_STEPS` or `MAX_UNDO_BYTES`
    /// — always keeping the one just pushed.
    fn push_step(&mut self, step: UndoStep) {
        self.undo.push(step);
        if self.undo.len() > MAX_UNDO_STEPS {
            self.undo.remove(0);
        }
        let mut total: usize = self.undo.iter().map(UndoStep::byte_len).sum();
        while total > MAX_UNDO_BYTES && self.undo.len() > 1 {
            total = total.saturating_sub(self.undo.remove(0).byte_len());
        }
    }

    /// Painted pixel count of layer `idx`, or `0` when `idx` is out of range.
    #[must_use]
    pub fn layer_set_px(&self, idx: usize) -> usize {
        self.layers.get(idx).map_or(0, |layer| layer.set_px)
    }

    /// The L8 buffer of layer `idx` (`0` or `255` per pixel, row-major), or an empty slice when
    /// `idx` is out of range. This is what a consumer puts on the wire.
    #[must_use]
    pub fn bytes(&self, idx: usize) -> &[u8] {
        self.layers
            .get(idx)
            .map_or(&[][..], |layer| layer.bytes.as_slice())
    }

    /// Paints one brush segment from `from` to `to` into the ACTIVE layer, writing `255` (paint) or
    /// `0` (erase). Coordinates are mask pixels and may lie outside the mask; the stroke is clipped.
    ///
    /// `radius` comes from the frame's `MaskBrush` — this type owns no radius policy — and is a
    /// RADIUS (`Disc::of_radius`: `2r + 1` pixels across, `0` treated as `1`, capped to the
    /// mask's longest side).
    ///
    /// Cost is proportional to the segment's length in mask pixels; a segment whose bounding box
    /// misses the mask entirely costs nothing.
    pub fn paint_segment(&mut self, from: (i32, i32), to: (i32, i32), radius: usize, erase: bool) {
        let (w, h) = (self.w, self.h);
        let Some(layer) = self.layers.get_mut(self.active) else {
            return;
        };
        let value = if erase { 0u8 } else { 255u8 };
        let disc = Disc::of_radius(radius, w, h);
        for_each_stamp(from, to, disc, w, h, |cx, cy| layer.stamp_disc(w, h, cx, cy, disc, value));
    }

    /// Replaces the ACTIVE layer with `alpha` — one byte per pixel, row-major, non-zero meaning
    /// "set" — and returns whether it was written.
    ///
    /// This is how a mask that came from somewhere other than the brush (a backend detector, for
    /// instance) enters the stack, and it deliberately goes through the same door a stroke does:
    /// the previous contents are SNAPSHOTTED first, so the whole fill is one undo step and erases
    /// like anything painted by hand. Nothing else changes — the other layers, the active index
    /// and the geometry are untouched.
    ///
    /// `alpha` is binarized to `0`/`255` on the way in, which is the layer's own invariant and
    /// what keeps the set-pixel counter (the frame's lock signal) exact.
    ///
    /// Returns `false`, having changed nothing and taken no snapshot, when `alpha` does not hold
    /// exactly `width * height` bytes or the active index is out of range: a mask of the wrong
    /// shape must be refused rather than stretched over the layer, because every consumer indexes
    /// both with the same stride.
    pub fn set_active_from_alpha(&mut self, alpha: &[u8]) -> bool {
        let (w, h) = (self.w, self.h);
        if alpha.len() != w.saturating_mul(h) {
            return false;
        }
        let Some(layer) = self.layers.get(self.active) else {
            return false;
        };
        if layer.bytes.len() != alpha.len() {
            // The stack's own invariant, restated where writing past it would corrupt the counter.
            runtime_log::log_error(format!(
                "[region-edit-v2] layer {} holds {} bytes but the stack is {w}x{h}; the generated mask is refused",
                self.active,
                layer.bytes.len()
            ));
            return false;
        }
        self.push_undo();
        let Some(layer) = self.layers.get_mut(self.active) else {
            return false;
        };
        let mut set_px = 0usize;
        for (dst, src) in layer.bytes.iter_mut().zip(alpha) {
            let value = if *src == 0 { 0u8 } else { 255u8 };
            *dst = value;
            set_px += usize::from(value != 0);
        }
        layer.set_px = set_px;
        layer.rebuild_preview(w, h);
        true
    }

    /// Sets every pixel of the ACTIVE layer that its painted pixels fully enclose and returns
    /// how many pixels were newly set (`ms_raster::fill_enclosed`: the background is flooded
    /// 4-connected from the layer's border, so a loop closed only by the frame edge encloses
    /// nothing).
    ///
    /// The fill is computed on a copy first: when nothing is enclosed (`Ok(0)`) the layer, its
    /// preview and the undo history are left exactly as they were. Otherwise the previous
    /// buffer becomes ONE undo step (moved, not copied again), the filled pixels are written as
    /// `255` — the layer's own `0`/`255` invariant — and the counter grows by exactly the
    /// returned count. The other layers, the marks and the active index are untouched. A stack
    /// without layers answers `Ok(0)`.
    ///
    /// # Errors
    /// `RasterError::LengthMismatch` when the active layer's buffer does not hold `w * h` bytes
    /// (a broken stack invariant); nothing is changed then.
    pub fn fill_enclosed_in_active(&mut self) -> Result<usize, ms_raster::RasterError> {
        let (w, h) = (self.w, self.h);
        let active = self.active;
        let Some(layer) = self.layers.get_mut(active) else {
            return Ok(0);
        };
        let mut filled_bytes = layer.bytes.clone();
        let filled = ms_raster::fill_enclosed(&mut filled_bytes, w, h)?;
        if filled == 0 {
            return Ok(0);
        }
        let previous = std::mem::replace(&mut layer.bytes, filled_bytes);
        let previous_set_px = layer.set_px;
        // Every newly filled pixel was 0 and is now 255, so the counter follows exactly.
        layer.set_px = previous_set_px.saturating_add(filled);
        layer.rebuild_preview(w, h);
        self.push_step(UndoStep::Mask { layer: active, bytes: previous, set_px: previous_set_px });
        Ok(filled)
    }

    /// Clears EVERY mask layer and the marks, and drops the undo history.
    ///
    /// The history goes because a snapshot covers one layer only (`push_undo`) and could not
    /// restore the layers this just cleared; a partial resurrection would be worse than none.
    pub fn clear_all(&mut self) {
        let (w, h) = (self.w, self.h);
        for layer in &mut self.layers {
            layer.clear(w, h);
        }
        self.marks.release();
        self.undo.clear();
    }

    /// Snapshots the ACTIVE mask layer so the next stroke can be undone. Call it once when a
    /// stroke begins, not per pointer move. Past `MAX_UNDO_STEPS` (or `MAX_UNDO_BYTES`) the
    /// oldest snapshot is dropped.
    pub fn push_undo(&mut self) {
        let Some(layer) = self.layers.get(self.active) else {
            return;
        };
        let step = UndoStep::Mask { layer: self.active, bytes: layer.bytes.clone(), set_px: layer.set_px };
        self.push_step(step);
    }

    /// Restores the most recent snapshot and returns `true`; returns `false` when the history is
    /// empty, leaving the stack untouched.
    ///
    /// The snapshot is applied to the layer it was taken from — a mask layer, not necessarily the
    /// active one, or the marks. Buffer, counter and preview are restored together — a stale
    /// counter would silently corrupt the frame's lock state (D4), so the preview is rebuilt
    /// from the restored buffer rather than trusted to have been saved alongside it.
    pub fn undo(&mut self) -> bool {
        let Some(step) = self.undo.pop() else {
            return false;
        };
        let (w, h) = (self.w, self.h);
        match step {
            UndoStep::Mask { layer: idx, bytes, set_px } => {
                let Some(layer) = self.layers.get_mut(idx) else {
                    return false;
                };
                if bytes.len() != layer.bytes.len() {
                    // `resize` clears the history, so this cannot happen; report it instead of
                    // writing a buffer of the wrong length.
                    runtime_log::log_error(format!(
                        "[region-edit-v2] undo snapshot of layer {idx} has {} bytes but the layer holds {}; the snapshot is discarded",
                        bytes.len(),
                        layer.bytes.len()
                    ));
                    return false;
                }
                layer.bytes = bytes;
                layer.set_px = set_px;
                layer.rebuild_preview(w, h);
            }
            UndoStep::Marks { rgba: None } => self.marks.release(),
            UndoStep::Marks { rgba: Some(rgba) } => {
                let expected = w.saturating_mul(h).saturating_mul(4);
                if rgba.len() != expected {
                    // Same invariant as above: `resize` clears the history.
                    runtime_log::log_error(format!(
                        "[region-edit-v2] undo snapshot of the marks has {} bytes but a {w}x{h} layer needs {expected}; the snapshot is discarded",
                        rgba.len()
                    ));
                    return false;
                }
                self.marks.rgba = rgba;
                self.marks.rebuild_from_rgba(w, h);
            }
        }
        true
    }

    /// Uploads or patches the tiles of the marks and of every mask layer (`upload_preview`).
    /// Call once per frame before `draw_marks` / `draw_masks`, on the GUI thread.
    pub fn ensure_textures(&mut self, ctx: &egui::Context) {
        let marks = &mut self.marks;
        upload_preview(ctx, &mut marks.tiles, &mut marks.dirty, &marks.preview, || "marks layer".to_owned());
        for (idx, layer) in self.layers.iter_mut().enumerate() {
            layer.ensure_texture(ctx, idx);
        }
    }

    /// Paints only the marks layer into `rect` — the BOTTOM of the stack: the frame paints it,
    /// then a live marks-rectangle preview, then `draw_masks`.
    ///
    /// The ORDER IS THE LAYERING: egui exposes no blend mode, so overlays are stacked exactly the
    /// way `draw_mask_editor_image` stacks them in `tools/base.rs` — several `Painter::image` calls
    /// at the same rect, each drawn over the previous (a layer's tiles never overlap each other,
    /// so the tiling keeps that order). The marks lie UNDER the masks (the masks are translucent,
    /// so a mark stays visible through them). Not drawn before it is uploaded or after a tiling
    /// error; `&mut` only records the paint frame on the tiles.
    pub fn draw_marks(&mut self, painter: &egui::Painter, rect: Rect) {
        self.marks.tiles.paint(painter, rect);
    }

    /// Paints only the mask layers into `rect`, in index order, over the marks: a higher index
    /// sits on top. Tiles not uploaded yet, and layers whose tiling failed, are skipped.
    pub fn draw_masks(&mut self, painter: &egui::Painter, rect: Rect) {
        for layer in &mut self.layers {
            layer.tiles.paint(painter, rect);
        }
    }
}

// ---------------------------------------------------------------------------------------
// The processed result
// ---------------------------------------------------------------------------------------

/// A consumer's processed image, held until the tool merges it into the clean overlay.
///
/// It owns the pixels and its GPU tiles and nothing else: it does not know how to apply itself.
/// Applying belongs to the tool, which must first refuse a result whose `size` differs from the
/// frame rect — `CanvasView::replace_overlay_region_px` silently nearest-rescales and overwrites
/// alpha (D7 of the design).
///
/// The pixels sit behind an `Arc` so a one-tile upload shares them with the layer instead of
/// copying the whole image on the GUI thread (egui's `ImageData` is an `Arc<ColorImage>`); a
/// frame larger than one tile is uploaded as per-tile crops.
pub struct ResultLayer {
    image: Arc<egui::ColorImage>,
    tiles: TiledLayer,
    /// The id of the image stream the current pixels belong to (`Lineage`), `None` for an
    /// image of no stream. Only a replacement of the SAME lineage may upload a patch.
    lineage: Option<u64>,
}

/// Where a replacement result image comes from (`ResultLayer::replace_image`): a stream of
/// images that are equal outside each one's `patch`.
#[derive(Debug)]
pub struct Lineage {
    /// The stream's id, unique per stream for the layer's lifetime (the host's pending result).
    pub id: u64,
    /// The part of the image that can differ from the previous image of the same stream; every
    /// pixel outside it is guaranteed equal. `None`: anything may differ. Its pixels must equal
    /// the new image's pixels inside it: the upload crops the tile parts from the whole image.
    pub patch: Option<ResultPatch>,
}

/// A rectangle of a result image: `image` holds exactly its pixels, `pos` is its top-left
/// corner in the whole image.
#[derive(Debug)]
pub struct ResultPatch {
    /// Top-left corner of the rectangle in the whole image, px.
    pub pos: [usize; 2],
    /// The rectangle's pixels.
    pub image: egui::ColorImage,
}

impl ResultPatch {
    /// Whether the patch is non-empty and lies inside an image of `size`.
    fn fits(&self, size: [usize; 2]) -> bool {
        let [x, y] = self.pos;
        let [w, h] = self.image.size;
        w > 0 && h > 0 && x.checked_add(w).is_some_and(|end| end <= size[0]) && y.checked_add(h).is_some_and(|end| end <= size[1])
    }
}

// A derive would print every pixel; print the geometry and the upload state.
impl std::fmt::Debug for ResultLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResultLayer")
            .field("size", &self.image.size)
            .field("tiles", &self.tiles.image.size())
            .field("tiles_failed", &self.tiles.image.is_failed())
            .finish()
    }
}

/// Texture name prefix of the result layer's tiles.
const RESULT_TEXTURE_NAME: &str = "region-edit-v2-result";

impl ResultLayer {
    /// Shares a processed image with whoever else holds it (the host's variant store). Nothing
    /// is uploaded until the layer is first drawn.
    #[must_use]
    pub fn from_shared(image: Arc<egui::ColorImage>) -> Self {
        // LINEAR, unlike the masks: this is photographic content sitting inside a page that is
        // itself drawn with LINEAR, so a different filter would make the preview stand out.
        Self { image, tiles: TiledLayer::new(RESULT_TEXTURE_NAME, TextureOptions::LINEAR), lineage: None }
    }

    /// [`Self::from_shared`] for an image nobody else holds: the tests' way to build a result.
    #[cfg(test)]
    #[must_use]
    pub fn new(image: egui::ColorImage) -> Self {
        Self::from_shared(Arc::new(image))
    }

    /// The layer with its image marked as the first of the stream `lineage` (see `Lineage`).
    #[must_use]
    pub fn in_lineage(mut self, lineage: u64) -> Self {
        self.lineage = Some(lineage);
        self
    }

    /// `[width, height]` of the result in pixels — what the tool compares against the frame rect.
    #[must_use]
    pub fn size(&self) -> [usize; 2] {
        self.image.size
    }

    /// The processed pixels, for merging into the clean overlay.
    #[must_use]
    pub fn image(&self) -> &egui::ColorImage {
        &self.image
    }

    /// The processed pixels as a shared handle, so a re-derived image can be kept beside the
    /// layer without a copy.
    #[must_use]
    pub fn shared_image(&self) -> Arc<egui::ColorImage> {
        Arc::clone(&self.image)
    }

    /// Shows `image`, an image of the same size held elsewhere, in place of the current one:
    /// every tile is re-uploaded in place by the next `ensure_texture` (same texture ids, no
    /// handle churn; a one-tile image shares its pixels, no copy). Returns `false`, having
    /// changed nothing, when the size differs.
    ///
    /// The layer adopts `lineage`, so a later patch of `image`'s own stream is valid again
    /// (`replace_image`). The host's variant switch uses it; there is one tile set per frame
    /// however many variants the host holds.
    pub fn show_shared(&mut self, image: Arc<egui::ColorImage>, lineage: Option<u64>) -> bool {
        if image.size != self.image.size {
            return false;
        }
        self.tiles.image.mark_all_dirty();
        self.image = image;
        self.lineage = lineage;
        true
    }

    /// Replaces the pending image IN PLACE with `image` of the same size, re-uploading it into the
    /// existing tiles when they were already created. Returns `false`, having changed nothing,
    /// when the size differs: a result is always exactly the frame rectangle, and a new size
    /// would mean a different result.
    ///
    /// The upload is the patch only (`TiledImage::patch`: one partial delta per resident tile the
    /// patch touches, at once) when `lineage` carries one that fits AND the current pixels belong
    /// to the same lineage: then everything outside the patch is already on the GPU. Otherwise
    /// every tile is marked for a whole re-upload by the next `ensure_texture` (same texture ids;
    /// a one-tile image shares its pixels). The layer then belongs to `lineage`'s stream (`None`:
    /// to none). A patch error is logged once and the layer stops drawing.
    ///
    /// The host's live post-process uses it to swap in a re-derived result while the user
    /// edits the post-process settings of a pending result.
    pub fn replace_image(&mut self, image: egui::ColorImage, lineage: Option<Lineage>) -> bool {
        if image.size != self.image.size {
            return false;
        }
        let image = Arc::new(image);
        let id = lineage.as_ref().map(|lineage| lineage.id);
        if self.tiles.is_resident() {
            let same_stream = id.is_some() && id == self.lineage;
            let patch = lineage.and_then(|lineage| lineage.patch).filter(|patch| same_stream && patch.fits(image.size));
            match patch {
                Some(patch) => {
                    let rect = PxRect::new(patch.pos[0], patch.pos[1], patch.image.size[0], patch.image.size[1]);
                    // A refusal is logged and latched by the owner; the layer then draws nothing.
                    self.tiles.patch(&image, rect, || "result layer".to_owned());
                }
                None => self.tiles.image.mark_all_dirty(),
            }
        }
        self.image = image;
        self.lineage = id;
        true
    }

    /// Uploads every pending tile: all of them on the first call (or after a grid change), the
    /// tiles `show_shared` / `replace_image` marked afterwards, nothing otherwise (cheap per
    /// frame). The budget is unlimited, so the result shows whole in the frame it lands. A tile
    /// covering the whole image shares the pixels; others are cropped. A grid error is logged
    /// once and the layer stops drawing; an empty image drops the tiles.
    pub fn ensure_texture(&mut self, ctx: &egui::Context) {
        let image = &self.image;
        let whole = PxRect::new(0, 0, image.size[0], image.size[1]);
        let mut source = |_: &TileGrid, _: usize, rect: PxRect| {
            if rect == whole {
                return TileContent::Image(Arc::clone(image));
            }
            match crop_color_image(image, rect) {
                Ok(tile) => TileContent::Image(Arc::new(tile)),
                // Rejected and logged once per tile by the tiling crate, never a panic.
                Err(error) => TileContent::Invalid(error.to_string()),
            }
        };
        self.tiles.sync_with(ctx, image.size, &mut source, || "result layer".to_owned());
    }

    /// Paints the result into `rect`, uploading pending tiles first. `&mut self` is what allows
    /// that lazy upload without the caller threading a `Context` through the render pass.
    pub fn draw(&mut self, painter: &egui::Painter, rect: Rect) {
        self.ensure_texture(painter.ctx());
        self.tiles.paint(painter, rect);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_widgets::tiled_image::{EDIT_TILE_SIDE, TiledImage};

    const TINT_A: Color32 = Color32::from_rgb(80, 200, 255);
    const TINT_B: Color32 = Color32::from_rgb(255, 120, 80);

    /// A two-layer stack, the geometry used by most tests.
    fn stack(w: usize, h: usize) -> MaskStack {
        MaskStack::new(w, h, &[TINT_A, TINT_B])
    }

    /// Paints the WHOLE of layer `idx`, the way a test that needs a full layer gets one now
    /// that no public fill exists: a disc of `max(w, h)` at the centre covers every corner,
    /// because half the diagonal is never larger than the longer side.
    fn fill_layer(stack: &mut MaskStack, idx: usize) {
        let (w, h) = stack.size();
        stack.set_active(idx);
        let (cx, cy) = (i32::try_from(w / 2).unwrap_or(0), i32::try_from(h / 2).unwrap_or(0));
        stack.paint_segment((cx, cy), (cx, cy), w.max(h), false);
    }

    /// Brute-force set-pixel count, the reference the O(1) counter is checked against.
    fn count_set(bytes: &[u8]) -> usize {
        bytes.iter().filter(|byte| **byte != 0).count()
    }

    /// A retint is a colour change only: the bytes, the counters, the active layer, the marks
    /// and every undo step survive it, and the previews take the new colours.
    #[test]
    fn retint_keeps_pixels_undo_and_marks() {
        let mut stack = stack(6, 4);
        stack.set_active(1);
        stack.push_undo();
        fill_layer(&mut stack, 1);
        stack.push_marks_undo();
        stack.paint_marks_segment((1, 1), (3, 1), 1, Color32::GREEN, false);
        let (bytes, set_px, marks) = (stack.bytes(1).to_vec(), stack.layer_set_px(1), stack.marks_rgba().to_vec());
        let undo_steps = stack.undo.len();
        assert!(undo_steps >= 2 && stack.marks_set_px() > 0);

        let (new_a, new_b) = (Color32::from_rgb(10, 20, 30), Color32::from_rgb(40, 50, 60));
        assert!(stack.retint(&[new_a, new_b]));

        assert_eq!((stack.bytes(1), stack.layer_set_px(1), stack.active()), (&bytes[..], set_px, 1));
        assert_eq!((stack.marks_rgba(), stack.undo.len()), (&marks[..], undo_steps), "the marks and the history stay");
        assert_eq!(stack.layers[1].set_color, preview_color(new_b));
        assert!(stack.layers[1].preview.pixels.iter().all(|pixel| *pixel == preview_color(new_b)), "the preview follows the bytes in the new colour");
        assert_eq!(stack.layers[0].set_color, preview_color(new_a));
        assert!(stack.undo(), "the marks step still undoes");
        assert!(stack.marks_is_empty());
        assert!(stack.undo(), "and so does the mask step");
        assert_eq!(stack.layer_set_px(1), 0);
        assert!(stack.layers[1].preview.pixels.iter().all(|pixel| *pixel == Color32::TRANSPARENT));
    }

    /// A tint list of another length is refused and changes nothing.
    #[test]
    fn retint_refuses_a_count_mismatch() {
        let mut stack = stack(4, 4);
        fill_layer(&mut stack, 0);
        let painted = stack.layer_set_px(0);
        assert!(!stack.retint(&[Color32::WHITE]));
        assert!(!stack.retint(&[Color32::WHITE, Color32::WHITE, Color32::WHITE]));
        assert_eq!(stack.layer_set_px(0), painted);
        assert_eq!((stack.layers[0].set_color, stack.layers[1].set_color), (preview_color(TINT_A), preview_color(TINT_B)));
    }

    /// A generated mask lands in the ACTIVE layer only, keeps its non-square stride, is
    /// binarized on the way in, and leaves the counter exact.
    #[test]
    fn a_generated_mask_fills_the_active_layer_at_the_right_stride() {
        let (w, h) = (5usize, 3usize);
        let mut stack = stack(w, h);
        stack.set_active(1);
        let mut alpha = vec![0u8; w * h];
        // Row 2, column 1: the two indices differ, so a transposed write lands elsewhere.
        alpha[2 * w + 1] = 17;
        assert!(stack.set_active_from_alpha(&alpha));

        assert_eq!(stack.bytes(1)[2 * w + 1], 255, "a non-zero byte becomes a set pixel");
        assert_eq!(count_set(stack.bytes(1)), 1);
        assert_eq!(stack.layer_set_px(1), 1, "the O(1) counter must agree");
        assert_eq!(stack.layer_set_px(0), 0, "the other layer is untouched");
        assert!(!stack.is_empty(), "the frame must see the stack as painted");
    }

    /// The fill is ONE undo step: undoing it restores the layer the brush left behind, counter
    /// included, so a generated mask erases exactly like a stroke.
    #[test]
    fn a_generated_mask_is_undone_in_one_step() {
        let mut stack = stack(4, 4);
        fill_layer(&mut stack, 0);
        let painted = stack.layer_set_px(0);
        assert!(painted > 0);

        assert!(stack.set_active_from_alpha(&[255u8; 16]));
        assert_eq!(stack.layer_set_px(0), 16);
        assert!(stack.undo());
        assert_eq!(stack.layer_set_px(0), painted);
        assert_eq!(count_set(stack.bytes(0)), painted);
    }

    /// A buffer of the wrong length is refused outright: nothing is written and no undo step is
    /// taken, so the refusal cannot be mistaken for an empty fill afterwards.
    #[test]
    fn a_generated_mask_of_the_wrong_length_is_refused() {
        let mut stack = stack(5, 3);
        assert!(!stack.set_active_from_alpha(&[255u8; 8]));
        assert_eq!(stack.layer_set_px(0), 0);
        assert!(stack.is_empty());
        assert!(!stack.undo(), "a refused fill must leave no undo step behind");
        // A transposed buffer has the right LENGTH, so it is accepted — the caller checks the
        // shape. This pins that the length check is the only guard here.
        assert!(stack.set_active_from_alpha(&[255u8; 15]));
    }

    /// Writes the 7x7 ring (walls 1 px, centre 5x5 hollow) at the origin of the active layer
    /// through the generated-mask door, then drops that snapshot so tests see only the fill's.
    fn draw_ring(stack: &mut MaskStack) {
        let (w, h) = stack.size();
        let mut alpha = vec![0u8; w * h];
        for i in 0..7 {
            for (x, y) in [(i, 0), (i, 6), (0, i), (6, i)] {
                alpha[y * w + x] = 255;
            }
        }
        assert!(stack.set_active_from_alpha(&alpha));
        stack.undo.clear();
    }

    /// The inside of a closed ring is filled, in the active layer only, with the counter and the
    /// preview exact and every value `255`.
    #[test]
    fn an_enclosed_area_fill_fills_the_inside_of_a_ring() {
        let (w, h) = (10usize, 9usize);
        let mut stack = stack(w, h);
        stack.set_active(1);
        draw_ring(&mut stack);
        assert_eq!(stack.layer_set_px(1), 24);

        assert_eq!(stack.fill_enclosed_in_active(), Ok(25));
        assert_eq!(stack.layer_set_px(1), 49);
        assert!(stack.bytes(1).iter().all(|&byte| byte == 0 || byte == 255), "the 0/255 invariant holds");
        assert_eq!(stack.bytes(1)[3 * w + 3], 255, "the ring's centre is set");
        assert_eq!(stack.bytes(1)[3 * w + 8], 0, "outside the ring stays empty");
        assert_eq!(stack.layer_set_px(0), 0, "the other layer is untouched");
        assert!(stack.marks_is_empty(), "the marks are untouched");
        assert_counters_exact(&stack);
        assert_preview_matches_bytes(&stack);
    }

    /// The fill is ONE undo step that restores the ring exactly.
    #[test]
    fn an_enclosed_area_fill_is_undone_in_one_step() {
        let mut stack = stack(10, 9);
        draw_ring(&mut stack);
        let ring = stack.bytes(0).to_vec();
        assert_eq!(stack.fill_enclosed_in_active(), Ok(25));
        assert!(stack.undo());
        assert_eq!(stack.bytes(0), ring.as_slice());
        assert_eq!(stack.layer_set_px(0), 24);
        assert!(!stack.undo(), "the fill took exactly one step");
        assert_counters_exact(&stack);
        assert_preview_matches_bytes(&stack);
    }

    /// Nothing enclosed (an open stroke, or an empty layer): nothing changes and no undo step
    /// is taken, so «Отменить мазок» still undoes the stroke before it.
    #[test]
    fn an_enclosed_area_fill_with_nothing_enclosed_is_a_no_op() {
        let mut stack = stack(12, 12);
        assert_eq!(stack.fill_enclosed_in_active(), Ok(0));
        assert!(!stack.undo(), "an empty layer took no snapshot");

        stack.push_undo();
        stack.paint_segment((2, 6), (9, 6), 1, false);
        let before = stack.bytes(0).to_vec();
        assert_eq!(stack.fill_enclosed_in_active(), Ok(0));
        assert_eq!(stack.bytes(0), before.as_slice());
        assert!(stack.undo(), "the stroke's own snapshot is still the latest");
        assert!(stack.is_empty());
        assert!(!stack.undo());
    }

    /// A stack without layers or without geometry never panics and fills nothing.
    #[test]
    fn an_enclosed_area_fill_on_a_degenerate_stack_fills_nothing() {
        assert_eq!(MaskStack::new(4, 4, &[]).fill_enclosed_in_active(), Ok(0));
        assert_eq!(stack(0, 0).fill_enclosed_in_active(), Ok(0));
    }

    /// Every counter agrees with a brute-force scan of its own buffer.
    fn assert_counters_exact(stack: &MaskStack) {
        for idx in 0..stack.layer_count() {
            assert_eq!(
                stack.layer_set_px(idx),
                count_set(stack.bytes(idx)),
                "counter of layer {idx} drifted from its buffer"
            );
        }
    }

    /// The preview is `TRANSPARENT` exactly where the buffer is zero, and the layer's tint colour
    /// everywhere else.
    fn assert_preview_matches_bytes(stack: &MaskStack) {
        for layer in &stack.layers {
            assert_eq!(layer.preview.pixels.len(), layer.bytes.len());
            for (idx, byte) in layer.bytes.iter().enumerate() {
                let expected = if *byte == 0 {
                    Color32::TRANSPARENT
                } else {
                    layer.set_color
                };
                assert_eq!(layer.preview.pixels[idx], expected, "preview pixel {idx}");
            }
        }
    }

    #[test]
    fn a_stroke_sets_pixels_and_the_counter_matches_the_buffer() {
        let mut stack = stack(32, 32);
        stack.paint_segment((8, 8), (20, 8), 3, false);
        assert!(stack.layer_set_px(0) > 0);
        assert_eq!(stack.layer_set_px(1), 0, "only the active layer is painted");
        assert_counters_exact(&stack);
        assert_preview_matches_bytes(&stack);
        // Only 0 and 255 ever reach the buffer; the counter's O(1) maintenance depends on it.
        assert!(stack.bytes(0).iter().all(|b| *b == 0 || *b == 255));
    }

    #[test]
    fn erasing_removes_pixels_and_the_counter_matches_the_buffer() {
        let mut stack = stack(32, 32);
        stack.paint_segment((16, 16), (16, 16), 6, false);
        let painted = stack.layer_set_px(0);
        assert!(painted > 0);
        stack.paint_segment((16, 16), (16, 16), 6, true);
        assert_eq!(stack.layer_set_px(0), 0);
        assert_counters_exact(&stack);
        assert_preview_matches_bytes(&stack);
    }

    #[test]
    fn a_stroke_clipped_at_the_border_writes_nothing_out_of_bounds() {
        let mut stack = stack(16, 12);
        let before = stack.bytes(0).len();
        // Starts and ends far outside the mask, in both directions, with an oversized radius.
        stack.paint_segment((-500, -500), (900, 700), 40, false);
        stack.paint_segment((15, 11), (16_000, 11), 9, false);
        stack.paint_segment((0, 0), (i32::MIN, i32::MIN), 5, true);
        stack.paint_segment((i32::MAX, i32::MIN), (i32::MIN, i32::MAX), 3, false);
        assert_eq!(stack.bytes(0).len(), before, "the buffer was resized");
        assert_counters_exact(&stack);
        assert_preview_matches_bytes(&stack);
    }

    /// The stamp window narrows the loop for segments that start and end far outside the mask; it
    /// must not drop a single stamp that would have landed on it.
    #[test]
    fn a_segment_crossing_the_mask_paints_the_whole_crossing() {
        let mut stack = stack(16, 9);
        stack.paint_segment((-1_000_000, 4), (1_000_000, 4), 1, false);
        // Radius 1 covers row 4 completely plus rows 3 and 5 minus their corners.
        for x in 0..16 {
            assert_eq!(stack.bytes(0)[4 * 16 + x], 255, "row 4, column {x}");
            assert_eq!(stack.bytes(0)[3 * 16 + x], 255, "row 3, column {x}");
            assert_eq!(stack.bytes(0)[5 * 16 + x], 255, "row 5, column {x}");
        }
        assert_eq!(stack.bytes(0)[2 * 16 + 8], 0, "row 2 is out of the brush");
        assert_counters_exact(&stack);
    }

    #[test]
    fn a_zero_length_segment_still_stamps_one_disc() {
        let mut stack = stack(16, 16);
        stack.paint_segment((8, 8), (8, 8), 1, false);
        assert_counters_exact(&stack);
        // A radius-1 disc covers the centre and its four neighbours.
        assert_eq!(stack.layer_set_px(0), 5);
        assert_eq!(stack.bytes(0)[8 * 16 + 8], 255);
    }

    /// The L8 mask the region editor's own brush would leave on the same geometry.
    ///
    /// `MaskBrush` is the shared radius/rasterisation policy this module deliberately does not
    /// duplicate; these two tests are what pins "the frame paints with the same brush".
    fn region_editor_mask(w: usize, h: usize, from: (i32, i32), to: (i32, i32), radius: usize, erase: bool) -> Vec<u8> {
        let mut brush = ms_tools::MaskBrush::default();
        brush.set_radius_px(radius);
        let mut mask = vec![if erase { 255u8 } else { 0u8 }; w * h];
        let segment = ms_tools::LineSegmentPx { x0: from.0, y0: from.1, x1: to.0, y1: to.1 };
        brush.paint_binary_mask_segment(ms_tools::BinaryMaskMut { data: &mut mask, width: w, height: h }, segment, erase);
        mask
    }

    /// A single click must set EXACTLY the pixels the region editor's brush sets: its disc
    /// fills `|dx| <= floor(sqrt(r^2 - dy^2))` and `stamp_disc` fills `dx^2 + dy^2 <= r^2`,
    /// which are the same set. Erasing is the same disc written with `0`.
    #[test]
    fn a_single_click_paints_and_erases_the_same_disc_as_the_region_editors_brush() {
        for radius in [1usize, 3, 8, 24] {
            let mut painted = stack(64, 64);
            painted.paint_segment((30, 30), (30, 30), radius, false);
            assert_eq!(painted.bytes(0), region_editor_mask(64, 64, (30, 30), (30, 30), radius, false), "paint, radius {radius}");

            let mut erased = stack(64, 64);
            fill_layer(&mut erased, 0);
            erased.paint_segment((30, 30), (30, 30), radius, true);
            assert_eq!(erased.bytes(0), region_editor_mask(64, 64, (30, 30), (30, 30), radius, true), "erase, radius {radius}");
            assert_counters_exact(&erased);
        }
    }

    /// Along a segment the frame stamps once per pixel of the longer axis while the region
    /// editor stamps every `0.45 * radius` px. The frame is therefore the DENSER of the two and
    /// can only cover more, never less — which is what "no gaps however fast the pointer moves"
    /// means. Checked on the segments where both cadences land on the same integer lattice
    /// (axis-aligned and 45 degrees), so a missing pixel could only come from the cadence.
    #[test]
    fn a_stroke_covers_everything_the_region_editors_brush_would_cover() {
        for (from, to) in [((10, 10), (50, 50)), ((50, 50), (10, 10)), ((10, 30), (50, 30)), ((30, 10), (30, 50))] {
            let mut stack = stack(64, 64);
            stack.paint_segment(from, to, 6, false);
            let reference = region_editor_mask(64, 64, from, to, 6, false);
            for (idx, (ours, theirs)) in stack.bytes(0).iter().zip(reference.iter()).enumerate() {
                assert!(*theirs == 0 || *ours == 255, "{from:?}->{to:?}: pixel {idx} is painted by the region editor but not by the frame");
            }
            assert_counters_exact(&stack);
        }
    }

    #[test]
    fn a_radius_of_zero_still_stamps_one_pixel() {
        let mut stack = stack(8, 8);
        stack.paint_segment((4, 4), (4, 4), 0, false);
        assert!(stack.layer_set_px(0) > 0, "radius 0 must behave as radius 1");
        assert_counters_exact(&stack);
    }

    #[test]
    fn a_stroke_touches_only_the_active_layer() {
        let mut stack = stack(8, 4);
        fill_layer(&mut stack, 1);
        assert_eq!(stack.layer_set_px(1), 32);
        assert_eq!(stack.layer_set_px(0), 0);
        assert!(stack.bytes(1).iter().all(|byte| *byte == 255));
        assert_counters_exact(&stack);
        assert_preview_matches_bytes(&stack);
    }

    #[test]
    fn clear_all_empties_every_layer() {
        let mut stack = stack(8, 8);
        fill_layer(&mut stack, 0);
        fill_layer(&mut stack, 1);
        assert!(!stack.is_empty());
        stack.clear_all();
        assert!(stack.is_empty());
        assert_eq!(stack.layer_set_px(0), 0);
        assert_eq!(stack.layer_set_px(1), 0);
        assert_counters_exact(&stack);
        assert_preview_matches_bytes(&stack);
    }

    #[test]
    fn is_empty_is_false_while_any_layer_holds_pixels() {
        let mut stack = stack(8, 8);
        assert!(stack.is_empty());
        stack.set_active(1);
        stack.paint_segment((4, 4), (4, 4), 2, false);
        stack.set_active(0);
        // Layer 0 — the active one — is still blank, but the stack is not empty.
        assert_eq!(stack.layer_set_px(0), 0);
        assert!(!stack.is_empty());
    }

    #[test]
    fn set_active_out_of_range_is_refused() {
        let mut stack = stack(4, 4);
        stack.set_active(1);
        stack.set_active(7);
        assert_eq!(stack.active(), 1, "an out-of-range index must be ignored");
        stack.paint_segment((2, 2), (2, 2), 1, false);
        assert!(stack.layer_set_px(1) > 0, "painting still hits layer 1");
        assert_counters_exact(&stack);
    }

    #[test]
    fn an_unknown_layer_index_reads_as_empty() {
        let stack = stack(4, 4);
        assert_eq!(stack.layer_set_px(9), 0);
        assert!(stack.bytes(9).is_empty());
    }

    #[test]
    fn resize_clears_and_re_sizes_every_layer() {
        let mut stack = stack(8, 8);
        fill_layer(&mut stack, 0);
        fill_layer(&mut stack, 1);
        stack.resize(5, 3);
        assert_eq!(stack.size(), (5, 3));
        assert!(stack.is_empty());
        for idx in 0..stack.layer_count() {
            assert_eq!(stack.bytes(idx).len(), 15);
        }
        assert_counters_exact(&stack);
        assert_preview_matches_bytes(&stack);
        // The stack stays usable at the new geometry.
        stack.paint_segment((2, 1), (2, 1), 1, false);
        assert_counters_exact(&stack);
    }

    #[test]
    fn undo_restores_buffer_counter_and_preview_exactly() {
        let mut stack = stack(24, 24);
        stack.paint_segment((4, 4), (12, 12), 2, false);
        let bytes_before = stack.bytes(0).to_vec();
        let set_px_before = stack.layer_set_px(0);
        let preview_before = stack.layers[0].preview.pixels.clone();

        stack.push_undo();
        stack.paint_segment((14, 4), (20, 20), 5, false);
        assert_ne!(stack.bytes(0), bytes_before.as_slice());

        assert!(stack.undo());
        assert_eq!(stack.bytes(0), bytes_before.as_slice());
        assert_eq!(stack.layer_set_px(0), set_px_before);
        assert_eq!(stack.layers[0].preview.pixels, preview_before);
        assert_counters_exact(&stack);
        assert_preview_matches_bytes(&stack);
    }

    #[test]
    fn undo_on_an_empty_history_changes_nothing() {
        let mut stack = stack(8, 8);
        stack.paint_segment((4, 4), (4, 4), 2, false);
        let bytes_before = stack.bytes(0).to_vec();
        let set_px_before = stack.layer_set_px(0);
        assert!(!stack.undo());
        assert_eq!(stack.bytes(0), bytes_before.as_slice());
        assert_eq!(stack.layer_set_px(0), set_px_before);
    }

    #[test]
    fn undo_of_a_stroke_on_one_layer_leaves_the_others_untouched() {
        let mut stack = stack(20, 20);
        stack.paint_segment((5, 5), (5, 5), 3, false);
        let layer0_bytes = stack.bytes(0).to_vec();
        let layer0_set_px = stack.layer_set_px(0);

        stack.set_active(1);
        stack.push_undo();
        stack.paint_segment((10, 10), (15, 15), 4, false);
        assert!(stack.layer_set_px(1) > 0);

        assert!(stack.undo());
        assert_eq!(stack.layer_set_px(1), 0);
        assert_eq!(stack.bytes(0), layer0_bytes.as_slice());
        assert_eq!(stack.layer_set_px(0), layer0_set_px);
        assert_counters_exact(&stack);
        assert_preview_matches_bytes(&stack);
    }

    #[test]
    fn undo_applies_to_the_snapshotted_layer_not_the_active_one() {
        let mut stack = stack(12, 12);
        stack.push_undo();
        stack.paint_segment((6, 6), (6, 6), 2, false);
        // The user switches layers before undoing; the snapshot must still find layer 0.
        stack.set_active(1);
        stack.paint_segment((3, 3), (3, 3), 2, false);
        let layer1_set_px = stack.layer_set_px(1);

        assert!(stack.undo());
        assert_eq!(stack.layer_set_px(0), 0);
        assert_eq!(stack.layer_set_px(1), layer1_set_px);
        assert_counters_exact(&stack);
    }

    #[test]
    fn resize_and_clear_all_drop_the_undo_history() {
        let mut stack = stack(8, 8);
        stack.push_undo();
        stack.resize(4, 4);
        assert!(
            !stack.undo(),
            "a snapshot of the previous geometry must not survive a resize"
        );

        stack.push_undo();
        stack.clear_all();
        assert!(
            !stack.undo(),
            "an active-layer snapshot cannot undo a multi-layer clear"
        );
    }

    #[test]
    fn the_undo_history_is_bounded() {
        let mut stack = stack(4, 4);
        for _ in 0..(MAX_UNDO_STEPS + 8) {
            stack.push_undo();
        }
        assert_eq!(stack.undo.len(), MAX_UNDO_STEPS);
    }

    #[test]
    fn a_stack_without_tints_has_no_layers_and_never_panics() {
        let mut stack = MaskStack::new(8, 8, &[]);
        assert_eq!(stack.layer_count(), 0);
        assert!(stack.is_empty());
        stack.set_active(0);
        stack.paint_segment((1, 1), (4, 4), 3, false);
        stack.push_undo();
        assert!(!stack.undo());
        assert!(stack.is_empty());
    }

    #[test]
    fn a_stack_with_no_geometry_never_panics() {
        let mut stack = stack(0, 0);
        stack.paint_segment((0, 0), (5, 5), 4, false);
        stack.clear_all();
        assert!(stack.is_empty());
        assert_eq!(stack.size(), (0, 0));
        assert!(stack.bytes(0).is_empty());
    }

    #[test]
    fn a_layer_tint_keeps_its_rgb_and_is_translucent_in_the_preview() {
        let stack = stack(2, 2);
        let color = stack.layers[0].set_color;
        let [r, g, b, a] = color.to_srgba_unmultiplied();
        assert_eq!([r, g, b], [80, 200, 255]);
        // 255 * 0.45, the same tinting rule as `tiled_layer::tinted_mask_pixel`.
        assert_eq!(a, 115);
        assert_ne!(stack.layers[0].set_color, stack.layers[1].set_color);
    }

    #[test]
    fn a_result_layer_reports_the_size_of_its_image() {
        let result = ResultLayer::new(egui::ColorImage::filled([7, 3], Color32::RED));
        assert_eq!(result.size(), [7, 3]);
        assert_eq!(result.image().pixels.len(), 21);
    }

    /// A replacement of the same size swaps the pixels (and the uploaded tiles); another size
    /// is refused and changes nothing.
    #[test]
    fn a_result_layer_replaces_only_an_image_of_its_own_size() {
        let ctx = egui::Context::default();
        let mut result = ResultLayer::new(egui::ColorImage::filled([4, 2], Color32::RED));
        result.ensure_texture(&ctx);
        assert!(result.tiles.is_resident(), "uploaded before the replacement");
        let first_id = tile_ids(&result.tiles);
        assert!(!result.replace_image(egui::ColorImage::filled([2, 4], Color32::BLUE), None), "a transposed size is refused");
        assert_eq!(result.image().pixels[0], Color32::RED, "a refusal changes nothing");
        assert!(result.replace_image(egui::ColorImage::filled([4, 2], Color32::BLUE), None));
        assert_eq!(result.image().pixels[0], Color32::BLUE);
        // Tiled: the whole re-upload is queued by the next `ensure_texture`, not by the replace.
        result.ensure_texture(&ctx);
        assert_eq!(tile_ids(&result.tiles), first_id, "the texture handles are kept, not re-created");
        // The queued upload of a one-tile image holds the layer's own pixels: shared, not a
        // GUI-thread copy.
        assert!(Arc::strong_count(&result.image) >= 2, "the upload shares the image");
    }

    /// A shown variant replaces the layer in one full upload sharing its pixels, and its own
    /// stream's patches are valid afterwards.
    #[test]
    fn show_shared_uploads_in_full_and_adopts_the_lineage() {
        let ctx = egui::Context::default();
        let mut result = ResultLayer::new(egui::ColorImage::filled([4, 2], Color32::RED)).in_lineage(3);
        result.ensure_texture(&ctx);
        queued_uploads(&ctx, &result.tiles);

        let shown = Arc::new(egui::ColorImage::filled([4, 2], Color32::BLUE));
        assert!(result.show_shared(Arc::clone(&shown), Some(4)));
        // Tiled: `show_shared` marks the tiles, the frame's `ensure_texture` uploads them.
        result.ensure_texture(&ctx);
        assert_eq!(queued_uploads(&ctx, &result.tiles), vec![false], "one whole upload");
        assert!(Arc::ptr_eq(&result.shared_image(), &shown), "no copy of the pixels");
        let patch = ResultPatch { pos: [1, 0], image: egui::ColorImage::filled([1, 1], Color32::GREEN) };
        assert!(result.replace_image(egui::ColorImage::filled([4, 2], Color32::BLUE), Some(Lineage { id: 4, patch: Some(patch) })));
        result.ensure_texture(&ctx);
        assert_eq!(queued_uploads(&ctx, &result.tiles), vec![true], "the adopted stream may patch");
    }

    #[test]
    fn show_shared_refuses_another_size() {
        let mut result = ResultLayer::new(egui::ColorImage::filled([4, 2], Color32::RED));
        assert!(!result.show_shared(Arc::new(egui::ColorImage::filled([2, 4], Color32::BLUE)), None));
        assert_eq!(result.image().pixels[0], Color32::RED, "a refusal changes nothing");
    }

    /// One upload queued for a tile: the tile index, `Some(pos)` (tile-local) for a partial
    /// delta or `None` for a whole one, and the uploaded size.
    type TileDelta = (usize, Option<[usize; 2]>, [usize; 2]);

    /// The texture id of every resident tile of `tiles`, by tile index.
    fn tile_ids(tiles: &TiledLayer) -> Vec<Option<egui::TextureId>> {
        tiles.image.texture().map(|texture| (0..texture.grid().len()).map(|index| texture.texture(index).map(egui::TextureHandle::id)).collect()).unwrap_or_default()
    }

    /// The upload deltas queued for the tiles of `tiles` since the last call, ordered by tile.
    fn queued_tile_uploads(ctx: &egui::Context, tiles: &TiledLayer) -> Vec<TileDelta> {
        let mut delta = ctx.tex_manager().write().take_delta();
        let mut uploads = Vec::new();
        for (index, id) in tile_ids(tiles).into_iter().enumerate() {
            let Some(deltas) = id.and_then(|id| delta.set.get(&id)) else { continue };
            uploads.extend(deltas.iter().map(|delta| (index, delta.pos, delta.image.size())));
        }
        // No painter applies them here; dropping unapplied deltas is a debug assertion.
        delta.clear();
        uploads
    }

    /// The upload deltas queued for the tiles of `tiles` since the last call: `true` per
    /// partial one.
    fn queued_uploads(ctx: &egui::Context, tiles: &TiledLayer) -> Vec<bool> {
        queued_tile_uploads(ctx, tiles).into_iter().map(|(_, pos, _)| pos.is_some()).collect()
    }

    /// A patch is uploaded alone only within one lineage, after the tiles exist; a new lineage,
    /// no lineage or a patch that does not fit uploads the whole image. Tiled: a patch is
    /// uploaded by `replace_image` itself, a whole re-upload by the next `ensure_texture`, so
    /// each step runs it before looking at the queue (a one-tile image: one delta per step).
    #[test]
    fn a_result_patch_is_uploaded_only_within_its_lineage() {
        let ctx = egui::Context::default();
        let patch = || ResultPatch { pos: [1, 0], image: egui::ColorImage::filled([2, 2], Color32::GREEN) };
        let mut result = ResultLayer::new(egui::ColorImage::filled([4, 2], Color32::RED)).in_lineage(3);
        assert!(result.replace_image(egui::ColorImage::filled([4, 2], Color32::BLUE), Some(Lineage { id: 3, patch: Some(patch()) })), "no texture yet: nothing to patch");
        assert!(queued_uploads(&ctx, &result.tiles).is_empty(), "nothing uploaded before the first draw");
        result.ensure_texture(&ctx);
        assert_eq!(queued_uploads(&ctx, &result.tiles), vec![false], "the first upload is whole");
        assert!(result.replace_image(egui::ColorImage::filled([4, 2], Color32::BLUE), Some(Lineage { id: 3, patch: Some(patch()) })));
        result.ensure_texture(&ctx);
        assert_eq!(queued_uploads(&ctx, &result.tiles), vec![true], "same lineage: the patch only");
        assert!(result.replace_image(egui::ColorImage::filled([4, 2], Color32::BLUE), Some(Lineage { id: 4, patch: Some(patch()) })));
        result.ensure_texture(&ctx);
        assert_eq!(queued_uploads(&ctx, &result.tiles), vec![false], "a new lineage uploads everything");
        let outside = ResultPatch { pos: [3, 0], image: egui::ColorImage::filled([2, 2], Color32::GREEN) };
        assert!(result.replace_image(egui::ColorImage::filled([4, 2], Color32::BLUE), Some(Lineage { id: 4, patch: Some(outside) })));
        result.ensure_texture(&ctx);
        assert_eq!(queued_uploads(&ctx, &result.tiles), vec![false], "a patch past the edge is not trusted");
        assert!(result.replace_image(egui::ColorImage::filled([4, 2], Color32::BLUE), None));
        result.ensure_texture(&ctx);
        assert_eq!(queued_uploads(&ctx, &result.tiles), vec![false], "no lineage: a whole upload");
        assert!(result.replace_image(egui::ColorImage::filled([4, 2], Color32::BLUE), Some(Lineage { id: 4, patch: Some(patch()) })));
        result.ensure_texture(&ctx);
        assert_eq!(queued_uploads(&ctx, &result.tiles), vec![false], "an image of no lineage breaks the stream");
    }

    /// A page-tall frame (1024 x 20000, far above the 2048 limit of a headless context) is
    /// uploaded as tiles, none above the backend limit, for the mask, the marks and the result.
    #[test]
    fn a_page_tall_frame_is_tiled_below_the_texture_limit() {
        let ctx = egui::Context::default();
        let cap = ms_widgets::tiled_image::max_texture_side(&ctx);
        assert_eq!(cap, 2048, "a headless context reports egui's default limit");
        let (w, h): (usize, usize) = (1024, 20_000);
        let expected_tiles = h.div_ceil(EDIT_TILE_SIDE);
        let assert_tiled = |uploads: &[TileDelta], what: &str| {
            assert_eq!(uploads.len(), expected_tiles, "{what}: one whole upload per tile");
            for (index, pos, size) in uploads {
                assert_eq!(*pos, None, "{what}: tile {index} is a whole upload");
                assert!(size[0] <= cap && size[1] <= cap, "{what}: tile {index} is {size:?}, above the {cap} limit");
            }
        };

        let mut stack = MaskStack::new(w, h, &[TINT_A]);
        stack.paint_segment((10, 10), (10, 19_990), 4, false);
        stack.paint_marks_segment((20, 10), (20, 19_990), 3, MARK_RED, false);
        stack.ensure_textures(&ctx);
        assert_tiled(&queued_tile_uploads(&ctx, &stack.layers[0].tiles), "mask");
        // The marks' deltas were taken together with the mask's above; upload them again.
        stack.marks.tiles.image.mark_all_dirty();
        stack.ensure_textures(&ctx);
        let marks = queued_tile_uploads(&ctx, &stack.marks.tiles);
        assert_eq!(marks.len(), expected_tiles, "marks: one whole re-upload per tile");
        assert!(marks.iter().all(|(_, pos, size)| pos.is_none() && size[0] <= cap && size[1] <= cap), "marks: every tile under the limit");

        let mut result = ResultLayer::new(egui::ColorImage::filled([w, h], Color32::RED));
        result.ensure_texture(&ctx);
        assert_tiled(&queued_tile_uploads(&ctx, &result.tiles), "result");
        assert!(!result.tiles.image.is_failed() && !stack.layers[0].tiles.image.is_failed() && !stack.marks.tiles.image.is_failed());
    }

    /// A brush stroke across a tile border uploads `stroke ∩ tile` as a partial delta into each
    /// of the two tiles it touches and nothing anywhere else — for a mask and for the marks.
    #[test]
    fn a_stroke_across_a_tile_border_patches_both_tiles_only() {
        let ctx = egui::Context::default();
        // Three tiles of 1024 rows; the border between tiles 0 and 1 is at y = 1024.
        let (w, h) = (8, 3000);
        let mut stack = MaskStack::new(w, h, &[TINT_A]);
        stack.paint_marks_segment((0, 0), (0, 0), 1, MARK_RED, false);
        stack.ensure_textures(&ctx);
        queued_uploads(&ctx, &stack.layers[0].tiles);

        // A radius-2 disc at (4, 1024) covers columns 2..7 and rows 1022..1027.
        stack.paint_segment((4, 1024), (4, 1024), 2, false);
        stack.ensure_textures(&ctx);
        assert_eq!(
            queued_tile_uploads(&ctx, &stack.layers[0].tiles),
            vec![(0, Some([2, 1022]), [5, 2]), (1, Some([2, 0]), [5, 3])],
            "mask: one partial delta per touched tile, tile 2 untouched"
        );

        // A 5 px wide marks dot (odd diameter, centred on the pixel) at the same anchor.
        stack.paint_marks_segment((4, 1024), (4, 1024), 5, MARK_BLUE, false);
        stack.ensure_textures(&ctx);
        assert_eq!(
            queued_tile_uploads(&ctx, &stack.marks.tiles),
            vec![(0, Some([2, 1022]), [5, 2]), (1, Some([2, 0]), [5, 3])],
            "marks: one partial delta per touched tile, tile 2 untouched"
        );
        assert!(queued_uploads(&ctx, &stack.layers[0].tiles).is_empty(), "the mask did not change");
    }

    /// A grid that cannot be built is logged once and leaves the layer drawing nothing: no
    /// panic, no single-texture fallback, nothing uploaded on later frames.
    #[test]
    fn a_tiling_error_draws_nothing_and_never_panics() {
        let ctx = egui::Context::default();
        let mut result = ResultLayer::new(egui::ColorImage::filled([4, 2], Color32::RED));
        // A zero tile side is the one grid error a small image can hit.
        result.tiles = TiledLayer { image: TiledImage::new("region-edit-v2-test", TextureOptions::LINEAR, 0) };
        result.ensure_texture(&ctx);
        assert!(result.tiles.image.is_failed(), "the error is latched");
        assert!(!result.tiles.is_resident());
        result.ensure_texture(&ctx);
        assert!(result.replace_image(egui::ColorImage::filled([4, 2], Color32::BLUE), None), "the pixels still follow");
        assert!(queued_uploads(&ctx, &result.tiles).is_empty(), "nothing is uploaded after the error");
    }

    // -----------------------------------------------------------------------------------
    // The marks layer
    // -----------------------------------------------------------------------------------

    const MARK_RED: Color32 = Color32::from_rgb(230, 30, 30);
    const MARK_BLUE: Color32 = Color32::from_rgb(20, 60, 240);

    /// The straight RGBA of marks pixel `idx`.
    fn mark_at(stack: &MaskStack, idx: usize) -> [u8; 4] {
        let at = idx * 4;
        let mut px = [0u8; 4];
        px.copy_from_slice(&stack.marks_rgba()[at..at + 4]);
        px
    }

    /// The marks counter and preview agree with a brute-force scan of the marks buffer, and
    /// every unmarked pixel is the canonical `[0, 0, 0, 0]`.
    fn assert_marks_consistent(stack: &MaskStack) {
        let rgba = stack.marks_rgba();
        assert_eq!(rgba.len(), stack.marks.preview.pixels.len() * 4);
        let mut set = 0usize;
        for (idx, px) in rgba.as_chunks::<4>().0.iter().enumerate() {
            if px[3] == 0 {
                assert_eq!(*px, [0, 0, 0, 0], "pixel {idx} is transparent but not canonical");
            } else {
                set += 1;
            }
            assert_eq!(stack.marks.preview.pixels[idx], Color32::from_rgba_unmultiplied(px[0], px[1], px[2], px[3]), "preview pixel {idx}");
        }
        assert_eq!(stack.marks_set_px(), set, "the marks counter drifted from its buffer");
    }

    /// A marks stroke paints the marks layer only: the mask layers stay empty, so «Обработать»
    /// still sees no mask while the frame sees work.
    #[test]
    fn a_marks_stroke_paints_the_marks_layer_only() {
        let mut stack = stack(32, 32);
        stack.paint_marks_segment((8, 8), (20, 8), 3, MARK_RED, false);
        assert!(stack.marks_set_px() > 0);
        assert!(stack.is_empty(), "no mask layer may be touched");
        assert!(!stack.is_blank(), "but the stack holds work");
        assert_eq!(mark_at(&stack, 8 * 32 + 14), [230, 30, 30, 255]);
        assert_marks_consistent(&stack);
        assert_counters_exact(&stack);
    }

    /// The marked pixels of a `w`-wide stack as `(x, y)` pairs, row-major.
    fn marked_pixels(stack: &MaskStack, w: usize) -> Vec<(usize, usize)> {
        (0..stack.marks_rgba().len() / 4)
            .filter(|idx| mark_at(stack, *idx)[3] != 0)
            .map(|idx| (idx % w, idx / w))
            .collect()
    }

    /// A marks dot of size `d` is exactly `d` pixels across — never the `2d + 1` of a radius,
    /// and never a plus: 1 -> one pixel, 2 -> 2x2, 3 -> 3x3, 4 -> 4x4 minus its corners. An even
    /// dot sits up-left of its anchor (`cx - d/2 ..= cx + d/2 - 1`).
    #[test]
    fn a_marks_dot_is_exactly_its_diameter_wide() {
        let square = |lo: usize, hi: usize| -> Vec<(usize, usize)> { (lo..=hi).flat_map(|y| (lo..=hi).map(move |x| (x, y))).collect() };
        let mut four = square(6, 9);
        four.retain(|p| ![(6, 6), (9, 6), (6, 9), (9, 9)].contains(p));
        let cases: [(usize, Vec<(usize, usize)>); 4] = [(1, vec![(8, 8)]), (2, square(7, 8)), (3, square(7, 9)), (4, four)];
        for (d, expected) in cases {
            let mut stack = stack(16, 16);
            stack.paint_marks_segment((8, 8), (8, 8), d, MARK_RED, false);
            assert_eq!(marked_pixels(&stack, 16), expected, "dot of size {d}");
            assert_marks_consistent(&stack);
        }
    }

    /// A horizontal marks stroke of size `d` is exactly `d` pixels tall along its whole length,
    /// and its caps reach the same `d`-wide span as a dot.
    #[test]
    fn a_horizontal_marks_stroke_is_exactly_its_diameter_wide() {
        for d in 1..=4usize {
            let mut stack = stack(48, 32);
            stack.paint_marks_segment((10, 16), (40, 16), d, MARK_RED, false);
            let (top, bottom) = (16 - d / 2, 16 + (d - 1) / 2);
            for x in 0..48 {
                let column: Vec<usize> = (0..32).filter(|y| mark_at(&stack, y * 48 + x)[3] != 0).collect();
                if (10..=40).contains(&x) {
                    assert_eq!(column, (top..=bottom).collect::<Vec<_>>(), "size {d}, column {x}");
                } else if x + d / 2 < 10 || x > 40 + (d - 1) / 2 {
                    assert!(column.is_empty(), "size {d}: column {x} lies past the caps");
                }
            }
            assert_marks_consistent(&stack);
        }
    }

    /// The mask writer is untouched by the marks' diameter rule: a mask stroke is still the
    /// union of RADIUS discs (`dx² + dy² <= r²`) at the anchors `from + delta * step / steps`,
    /// one per step of the longer axis — checked against that rule brute-forced per pixel,
    /// including segments that start and end outside the mask.
    #[test]
    fn a_mask_stroke_is_still_the_union_of_radius_discs() {
        for (from, to, radius) in [((30, 30), (30, 30), 5usize), ((3, 50), (60, 10), 4), ((-20, 10), (90, 40), 9), ((10, 10), (11, 40), 1), ((63, 0), (0, 63), 2)] {
            let mut stack = stack(64, 64);
            stack.paint_segment(from, to, radius, false);
            let (fx, fy) = (i64::from(from.0), i64::from(from.1));
            let (dx, dy) = (i64::from(to.0) - fx, i64::from(to.1) - fy);
            let steps = dx.abs().max(dy.abs());
            let anchors: Vec<(i64, i64)> = (0..=steps)
                .map(|step| if steps == 0 { (fx, fy) } else { (fx + dx * step / steps, fy + dy * step / steps) })
                .collect();
            let r = index_to_i64(radius);
            for y in 0..64usize {
                for x in 0..64usize {
                    let (px, py) = (index_to_i64(x), index_to_i64(y));
                    let inside = anchors.iter().any(|(cx, cy)| (px - cx) * (px - cx) + (py - cy) * (py - cy) <= r * r);
                    assert_eq!(stack.bytes(0)[y * 64 + x] == 255, inside, "{from:?}->{to:?} r{radius}: pixel ({x}, {y})");
                }
            }
            assert_counters_exact(&stack);
        }
    }

    /// A mark REPLACES what is under it: a second colour over the first is exactly the second,
    /// and a translucent colour does not accumulate towards opaque over itself.
    #[test]
    fn a_mark_replaces_rather_than_blends() {
        let mut stack = stack(16, 16);
        stack.paint_marks_segment((8, 8), (8, 8), 3, MARK_RED, false);
        stack.paint_marks_segment((8, 8), (8, 8), 3, MARK_BLUE, false);
        assert_eq!(mark_at(&stack, 8 * 16 + 8), [20, 60, 240, 255]);
        let translucent = Color32::from_rgba_unmultiplied(200, 0, 0, 100);
        stack.paint_marks_segment((8, 8), (8, 8), 3, translucent, false);
        stack.paint_marks_segment((8, 8), (8, 8), 3, translucent, false);
        assert_eq!(mark_at(&stack, 8 * 16 + 8)[3], translucent.to_srgba_unmultiplied()[3]);
        assert_marks_consistent(&stack);
    }

    /// Erasing writes the canonical transparent pixel and brings the counter back to zero.
    #[test]
    fn erasing_marks_leaves_transparency() {
        let mut stack = stack(16, 16);
        stack.paint_marks_segment((8, 8), (8, 8), 4, MARK_RED, false);
        stack.paint_marks_segment((8, 8), (8, 8), 6, MARK_RED, true);
        assert!(stack.marks_is_empty());
        assert!(stack.marks_rgba().iter().all(|byte| *byte == 0));
        assert_marks_consistent(&stack);
    }

    /// ONE ordered history: «Отменить мазок» takes back the latest gesture, whichever layer it
    /// went into, in reverse order across mask and marks strokes.
    #[test]
    fn undo_is_ordered_across_mask_and_marks_strokes() {
        let mut stack = stack(24, 24);
        stack.push_undo();
        stack.paint_segment((4, 4), (4, 4), 2, false);
        let mask_after_first = stack.layer_set_px(0);
        stack.push_marks_undo();
        stack.paint_marks_segment((12, 12), (12, 12), 3, MARK_RED, false);
        let marks_after_second = stack.marks_set_px();
        stack.push_undo();
        stack.paint_segment((20, 20), (20, 20), 2, false);

        assert!(stack.undo(), "third: the second mask stroke");
        assert_eq!(stack.layer_set_px(0), mask_after_first);
        assert_eq!(stack.marks_set_px(), marks_after_second, "the marks are untouched by a mask undo");
        assert!(stack.undo(), "second: the marks stroke");
        assert!(stack.marks_is_empty());
        assert_eq!(stack.layer_set_px(0), mask_after_first, "the mask is untouched by a marks undo");
        assert!(stack.undo(), "first: the first mask stroke");
        assert!(stack.is_blank());
        assert!(!stack.undo(), "nothing left");
        assert_marks_consistent(&stack);
        assert_counters_exact(&stack);
    }

    /// `clear_all` and `resize` cover the marks too: they are the user's work exactly like a mask.
    #[test]
    fn clear_all_and_resize_clear_the_marks() {
        let mut stack = stack(8, 8);
        stack.paint_marks_segment((4, 4), (4, 4), 2, MARK_RED, false);
        stack.clear_all();
        assert!(stack.marks_is_empty() && stack.is_blank());
        assert_marks_consistent(&stack);

        stack.paint_marks_segment((4, 4), (4, 4), 2, MARK_RED, false);
        stack.resize(5, 3);
        assert!(stack.marks_is_empty());
        stack.paint_marks_segment((2, 1), (2, 1), 1, MARK_RED, false);
        assert_eq!(stack.marks_rgba().len(), 5 * 3 * 4, "re-allocated at the new geometry");
        assert_marks_consistent(&stack);
    }

    /// A marks snapshot is 4 bytes per pixel, so the history is also bounded by bytes; the most
    /// recent snapshot always survives.
    #[test]
    fn the_undo_history_is_bounded_by_bytes_too() {
        let mut stack = stack(4, 4);
        stack.push_step(UndoStep::Marks { rgba: Some(vec![0; MAX_UNDO_BYTES / 2 + 1]) });
        stack.push_step(UndoStep::Marks { rgba: Some(vec![0; MAX_UNDO_BYTES / 2 + 1]) });
        assert_eq!(stack.undo.len(), 1, "two half-budget snapshots cannot both be kept");
        stack.push_step(UndoStep::Marks { rgba: Some(vec![0; MAX_UNDO_BYTES + 1]) });
        assert_eq!(stack.undo.len(), 1, "an oversized snapshot is still kept alone");
    }

    // -----------------------------------------------------------------------------------
    // The hollow rectangle
    // -----------------------------------------------------------------------------------

    /// Rasterizes `boxes` into an L8 grid for the assertions below.
    fn rasterize(w: usize, h: usize, boxes: &[DirtyBox]) -> Vec<u8> {
        let mut grid = vec![0u8; w * h];
        for &(x0, y0, x1, y1) in boxes {
            for y in y0..y1 {
                for x in x0..x1 {
                    assert_eq!(grid[y * w + x], 0, "boxes overlap at {x};{y}");
                    grid[y * w + x] = 1;
                }
            }
        }
        grid
    }

    /// The walls lie INSIDE the dragged rectangle and are exactly `thickness` pixels thick; the
    /// interior stays empty. The corners may come in any order.
    #[test]
    fn a_hollow_rectangle_has_walls_of_the_given_thickness_inside_it() {
        let (w, h) = (20usize, 16usize);
        for (a, b) in [((2, 3), (13, 12)), ((13, 12), (2, 3)), ((13, 3), (2, 12))] {
            let grid = rasterize(w, h, &hollow_rect_boxes(w, h, a, b, 2));
            for y in 0..h {
                for x in 0..w {
                    let inside = (2..=13).contains(&x) && (3..=12).contains(&y);
                    let wall = inside && (!(4..=11).contains(&x) || !(5..=10).contains(&y));
                    assert_eq!(grid[y * w + x] == 1, wall, "{a:?}->{b:?}: pixel {x};{y}");
                }
            }
        }
    }

    /// Corners outside the buffer are clamped onto it, so the walls run along the buffer edges.
    #[test]
    fn a_hollow_rectangle_is_clamped_to_the_buffer() {
        let (w, h) = (10usize, 8usize);
        let boxes = hollow_rect_boxes(w, h, (-50, -50), (500, i32::MAX), 1);
        let grid = rasterize(w, h, &boxes);
        for y in 0..h {
            for x in 0..w {
                let wall = x == 0 || y == 0 || x == w - 1 || y == h - 1;
                assert_eq!(grid[y * w + x] == 1, wall, "pixel {x};{y}");
            }
        }
        assert!(hollow_rect_boxes(0, 0, (0, 0), (5, 5), 3).is_empty(), "no buffer, no boxes");
    }

    /// Walls that would meet fill the rectangle, and a zero thickness still draws one pixel.
    #[test]
    fn a_thick_or_thin_hollow_rectangle_degrades_sensibly() {
        // 6 x 10: walls of 3 meet across the 6 px width.
        assert_eq!(hollow_rect_boxes(32, 32, (4, 4), (9, 13), 3), vec![(4, 4, 10, 14)]);
        // 8 wide, walls of 3: 2 px of interior remain, so it stays hollow.
        assert_eq!(hollow_rect_boxes(32, 32, (4, 4), (11, 13), 3).len(), 4);
        // A degenerate drag (one pixel) is one filled pixel.
        assert_eq!(hollow_rect_boxes(32, 32, (7, 7), (7, 7), 1), vec![(7, 7, 8, 8)]);
        let thin = rasterize(16, 16, &hollow_rect_boxes(16, 16, (2, 2), (9, 9), 0));
        assert_eq!(thin.iter().filter(|px| **px == 1).count(), 28, "a 1-pixel outline of an 8x8 square");
    }

    /// A drag along one axis draws a line as thick as the walls, centred on the drag, instead
    /// of a 1-pixel sliver — and it stays inside the buffer at its edge.
    #[test]
    fn a_straight_drag_draws_a_line_of_wall_thickness() {
        assert_eq!(hollow_rect_boxes(32, 32, (10, 4), (10, 20), 4), vec![(8, 4, 12, 21)]);
        assert_eq!(hollow_rect_boxes(32, 32, (3, 6), (25, 6), 4), vec![(3, 4, 26, 8)]);
        assert_eq!(hollow_rect_boxes(32, 32, (0, 4), (0, 20), 4), vec![(0, 4, 4, 21)], "clamped at the left edge");
        assert_eq!(hollow_rect_boxes(32, 32, (31, 4), (31, 20), 4), vec![(28, 4, 32, 21)], "clamped at the right edge");
    }

    /// The marks layer costs nothing until the first mark: no buffer, no texture, and a
    /// snapshot of an empty layer is a marker rather than a copy. Resize and clear release it.
    #[test]
    fn the_marks_layer_is_allocated_lazily() {
        let mut stack = stack(64, 64);
        assert!(stack.marks_rgba().is_empty(), "nothing allocated before the first mark");
        stack.paint_marks_segment((5, 5), (5, 5), 3, MARK_RED, true);
        assert!(stack.marks_rgba().is_empty(), "erasing nothing allocates nothing");
        stack.push_marks_undo();
        assert_eq!(stack.undo.last().map(UndoStep::byte_len), Some(0), "an empty layer snapshots as a marker");

        stack.paint_marks_segment((5, 5), (5, 5), 3, MARK_RED, false);
        assert_eq!(stack.marks_rgba().len(), 64 * 64 * 4);
        assert_marks_consistent(&stack);
        assert!(stack.undo(), "undoing to the marker empties the layer");
        assert!(stack.marks_is_empty() && stack.marks_rgba().is_empty());

        stack.paint_marks_segment((5, 5), (5, 5), 3, MARK_RED, false);
        stack.push_marks_undo();
        stack.paint_marks_segment((20, 20), (20, 20), 3, MARK_BLUE, false);
        let painted_once = {
            let mut probe = MaskStack::new(64, 64, &[TINT_A]);
            probe.paint_marks_segment((5, 5), (5, 5), 3, MARK_RED, false);
            probe.marks_rgba().to_vec()
        };
        assert!(stack.undo());
        assert_eq!(stack.marks_rgba(), painted_once.as_slice(), "a real snapshot restores the bytes");
        assert_marks_consistent(&stack);

        stack.resize(32, 32);
        assert!(stack.marks_rgba().is_empty(), "a resize releases the layer");
        stack.paint_marks_segment((5, 5), (5, 5), 3, MARK_RED, false);
        stack.clear_all();
        assert!(stack.marks_rgba().is_empty(), "so does clearing");
    }

    /// The rectangle boxes land in the marks layer through `paint_marks_boxes`, which clips a
    /// box that reaches past the layer instead of indexing out of it.
    #[test]
    fn marks_boxes_are_painted_and_clipped() {
        let mut stack = stack(10, 10);
        stack.paint_marks_boxes(&hollow_rect_boxes(10, 10, (1, 1), (8, 8), 1), MARK_RED, false);
        assert_eq!(stack.marks_set_px(), 28);
        stack.paint_marks_boxes(&[(5, 5, 50, 50)], MARK_BLUE, false);
        assert_eq!(mark_at(&stack, 9 * 10 + 9), [20, 60, 240, 255]);
        stack.paint_marks_boxes(&[(0, 0, 10, 10)], MARK_RED, true);
        assert!(stack.marks_is_empty());
        assert_marks_consistent(&stack);
    }
}
