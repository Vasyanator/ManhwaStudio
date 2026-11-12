/*
File: crates/ms-text-render/src/raster.rs

Purpose:
Low-level raster / image helpers shared by every layout mode: swash glyph sampling,
alpha / source-over blending, scaled and rotated bitmap glyph drawing (color-glyph
fallback and bitmap measurement / bounds only; monochrome glyphs are rasterized from
outlines in `vector.rs`), bilinear image sampling, bounds tracking, cooperative
cancellation (`is_cancelled`) and alpha trimming. Shared across modes: a semantic change
here is audited against every caller.

Main responsibilities:
- keep swash sampling and alpha blending out of the pipeline;
- validate dimensions / buffer lengths before indexing (no panics on bad shapes);
- the shared GLOBAL ROTATION pass (`RigidPlacement` + `rotate_placements_about_centroid`):
  `TextRenderParams.global_rotation_deg` rotates every glyph placement rigidly about the
  layout centroid while still vector, adds the angle to each glyph's own rotation, and
  the canvas grows to the rotated bounds (no clipping). Horizontal routes through
  `pipeline::rotated::render_horizontal_rotated`, formula / on-path / shape / custom lines
  rotate their `transforms` in `formula/render/` (custom vector lines drop their fixed
  canvas), vertical rotates its placements in `layout/vertical.rs`
  (`vertical_layout_centroid`). The matrix (`[cos -sin; sin cos]`, screen y-down)
  matches the typing tab's Ctrl+wheel overlay rotation
  (`ms-tab-typing/src/tab/mesh_geometry.rs::default_overlay_quad_scene`), so a positive
  angle turns text the same visual direction.

Key structures:
- RgbaCanvasView / RgbaView: mutable canvas and read-only RGBA8 image views
  (also the effect layers' blit views, `effects::image_ops`).
- SwashGlyphView: a borrowed swash glyph image for the unscaled blit.
- RotatedRect / RotatedGlyphPose: Copy geometry of the rotated bounds and the
  rotated bitmap draw (passed by value on the per-glyph path).

Notes:
- `include_scaled_rect_bounds` and `draw_scaled_glyph_rgba` take the glyph's
  ALREADY SCALED rect, never the unscaled box plus a scale. The vertical anchor of
  the height scale differs per path (baseline for horizontal/rotated text, box
  centre for the vertical cells), so the choice is made by the caller and bounds
  and draw can never disagree about it — see the GLYPH HEIGHT SCALE contract in
  `MODULE_README.md`. The rotated helpers (`rotated_rect_world_bounds`,
  `include_rotated_rect_bounds`, `draw_rotated_scaled_glyph_rgba`) re-pin the rect
  to their own `dst_center` and are therefore anchor-agnostic.
- `trim_rendered_image_to_alpha_bounds` moves `extra` and the vector-warp
  `warp_anchor` with its crop; `center_on_warp_anchor` is the single finishing
  step of a warped render (pads so the warp-box centre is the image centre; see
  the PLACEMENT rule in `outline_warp.rs`'s header).
*/

use super::pipeline::GlyphScaleSettings;
use ms_log::runtime_log;
use super::types::{RenderedTextImage, shifted_layout_origin};
use cosmic_text::SwashContent;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy)]
pub(crate) struct PixelBounds {
    pub(crate) min_x: i32,
    pub(crate) min_y: i32,
    pub(crate) max_x: i32,
    pub(crate) max_y: i32,
    pub(crate) initialized: bool,
}

impl PixelBounds {
    #[must_use]
    pub(crate) fn empty() -> Self {
        Self {
            min_x: 0,
            min_y: 0,
            max_x: 0,
            max_y: 0,
            initialized: false,
        }
    }

    pub(crate) fn include_rect(&mut self, x: i32, y: i32, width: i32, height: i32) {
        if width <= 0 || height <= 0 {
            return;
        }

        let rect_max_x = x.saturating_add(width);
        let rect_max_y = y.saturating_add(height);
        if !self.initialized {
            self.min_x = x;
            self.min_y = y;
            self.max_x = rect_max_x;
            self.max_y = rect_max_y;
            self.initialized = true;
            return;
        }

        self.min_x = self.min_x.min(x);
        self.min_y = self.min_y.min(y);
        self.max_x = self.max_x.max(rect_max_x);
        self.max_y = self.max_y.max(rect_max_y);
    }

    /// Grow the bounds to contain the world point `(x, y)`.
    ///
    /// The point is enclosed in its `floor()..ceil()` integer cell so the pixel
    /// under it is fully inside the bounds. Non-finite coordinates are ignored.
    /// Used to grow the canvas to a mesh-warped extent (see
    /// `outline_warp::OutlineWarp::grow_bounds`).
    pub(crate) fn include_point(&mut self, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let min_x = x.floor() as i32;
        let min_y = y.floor() as i32;
        // At least one pixel wide/tall so a point on an integer boundary still
        // contributes a covered cell.
        let width = ((x.ceil() as i32) - min_x).max(1);
        let height = ((y.ceil() as i32) - min_y).max(1);
        self.include_rect(min_x, min_y, width, height);
    }
}

pub(crate) fn sample_swash_pixel(
    content: &SwashContent,
    data: &[u8],
    glyph_width: usize,
    x: usize,
    y: usize,
    text_color: [u8; 4],
) -> (u8, u8, u8, u8) {
    let pixel_idx = y.saturating_mul(glyph_width).saturating_add(x);
    let tint_alpha = f32::from(text_color[3]) / 255.0;
    match content {
        SwashContent::Mask | SwashContent::SubpixelMask => {
            let alpha = sample_swash_alpha(content, data, glyph_width, x, y);
            let out_a = (f32::from(alpha) * tint_alpha).round().clamp(0.0, 255.0) as u8;
            (text_color[0], text_color[1], text_color[2], out_a)
        }
        SwashContent::Color => {
            let base = pixel_idx.saturating_mul(4);
            let r = data.get(base).copied().unwrap_or(u8::MAX);
            let g = data.get(base + 1).copied().unwrap_or(u8::MAX);
            let b = data.get(base + 2).copied().unwrap_or(u8::MAX);
            let a = sample_swash_alpha(content, data, glyph_width, x, y);
            let tint_r = ((u16::from(r) * u16::from(text_color[0])) / 255) as u8;
            let tint_g = ((u16::from(g) * u16::from(text_color[1])) / 255) as u8;
            let tint_b = ((u16::from(b) * u16::from(text_color[2])) / 255) as u8;
            let out_a = (f32::from(a) * tint_alpha).round().clamp(0.0, 255.0) as u8;
            (tint_r, tint_g, tint_b, out_a)
        }
    }
}

#[must_use]
pub(crate) fn sample_swash_alpha(
    content: &SwashContent,
    data: &[u8],
    glyph_width: usize,
    x: usize,
    y: usize,
) -> u8 {
    let pixel_idx = y.saturating_mul(glyph_width).saturating_add(x);
    match content {
        SwashContent::Mask => data.get(pixel_idx).copied().unwrap_or(0),
        SwashContent::SubpixelMask => {
            let base = pixel_idx.saturating_mul(3);
            let r = data.get(base).copied().unwrap_or(0);
            let g = data.get(base + 1).copied().unwrap_or(0);
            let b = data.get(base + 2).copied().unwrap_or(0);
            r.max(g).max(b)
        }
        SwashContent::Color => {
            let base = pixel_idx.saturating_mul(4);
            data.get(base + 3).copied().unwrap_or(0)
        }
    }
}

pub(crate) fn blend_pixel_over(dst: &mut [u8], src_r: u8, src_g: u8, src_b: u8, src_a: u8) {
    let src_a_f = f32::from(src_a) / 255.0;
    if src_a_f <= f32::EPSILON {
        return;
    }

    let dst_r_f = f32::from(dst[0]) / 255.0;
    let dst_g_f = f32::from(dst[1]) / 255.0;
    let dst_b_f = f32::from(dst[2]) / 255.0;
    let dst_a_f = f32::from(dst[3]) / 255.0;

    let src_r_f = f32::from(src_r) / 255.0;
    let src_g_f = f32::from(src_g) / 255.0;
    let src_b_f = f32::from(src_b) / 255.0;

    let out_a = src_a_f + dst_a_f * (1.0 - src_a_f);
    if out_a <= f32::EPSILON {
        return;
    }

    let out_r = (src_r_f * src_a_f + dst_r_f * dst_a_f * (1.0 - src_a_f)) / out_a;
    let out_g = (src_g_f * src_a_f + dst_g_f * dst_a_f * (1.0 - src_a_f)) / out_a;
    let out_b = (src_b_f * src_a_f + dst_b_f * dst_a_f * (1.0 - src_a_f)) / out_a;

    dst[0] = (out_r * 255.0).round().clamp(0.0, 255.0) as u8;
    dst[1] = (out_g * 255.0).round().clamp(0.0, 255.0) as u8;
    dst[2] = (out_b * 255.0).round().clamp(0.0, 255.0) as u8;
    dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

#[must_use]
pub(crate) fn is_cancelled(cancel: Option<(&Arc<AtomicU64>, u64)>) -> bool {
    cancel.is_some_and(|(token, expected)| token.load(Ordering::Acquire) != expected)
}

#[must_use]
pub(crate) fn build_glyph_rgba_buffer(
    content: &SwashContent,
    data: &[u8],
    glyph_w: usize,
    glyph_h: usize,
    text_color: [u8; 4],
) -> Vec<u8> {
    let mut out = vec![0u8; glyph_w.saturating_mul(glyph_h).saturating_mul(4)];
    for gy in 0..glyph_h {
        for gx in 0..glyph_w {
            let (r, g, b, a) = sample_swash_pixel(content, data, glyph_w, gx, gy, text_color);
            let idx = (gy * glyph_w + gx) * 4;
            out[idx] = r;
            out[idx + 1] = g;
            out[idx + 2] = b;
            out[idx + 3] = a;
        }
    }
    out
}

/// Grow `bounds` to cover an already SCALED, axis-aligned glyph rect.
///
/// `scaled_rect` is `(left, top, width, height)` in content px, as returned by
/// `GlyphScaleSettings::scaled_rect` (box-centre anchor, cell-placed paths) or
/// `GlyphScaleSettings::scaled_rect_about_baseline` (baseline anchor, the
/// baseline-laid paths). The rect is taken pre-scaled rather than scaled here so
/// the vertical ANCHOR is a decision each call site states explicitly — bounds
/// and the draw pass must always pick the same one.
pub(crate) fn include_scaled_rect_bounds(
    bounds: &mut PixelBounds,
    scaled_rect: (f32, f32, f32, f32),
) {
    let (scaled_left, scaled_top, scaled_width, scaled_height) = scaled_rect;
    bounds.include_rect(
        scaled_left.floor() as i32,
        scaled_top.floor() as i32,
        scaled_width.ceil() as i32,
        scaled_height.ceil() as i32,
    );
}

/// A mutable straight-alpha RGBA8 canvas: `rgba` holds `width * height * 4`
/// bytes, row-major. Writers clip to `width` x `height`.
pub(crate) struct RgbaCanvasView<'a> {
    pub(crate) rgba: &'a mut [u8],
    pub(crate) width: usize,
    pub(crate) height: usize,
}

/// A read-only straight-alpha RGBA8 image (a glyph bitmap or an effect layer):
/// `rgba` holds `width * height * 4` bytes, row-major.
#[derive(Clone, Copy)]
pub(crate) struct RgbaView<'a> {
    pub(crate) rgba: &'a [u8],
    pub(crate) width: usize,
    pub(crate) height: usize,
}

/// A swash glyph image (mask, subpixel mask or colour bitmap) borrowed for an
/// unscaled blit: `data` is `width * height` texels in `content`'s format.
#[derive(Clone, Copy)]
pub(crate) struct SwashGlyphView<'a> {
    pub(crate) content: SwashContent,
    pub(crate) data: &'a [u8],
    pub(crate) width: usize,
    pub(crate) height: usize,
}

/// An axis-aligned glyph rect `(left, top, width, height)` in content px,
/// turned rigidly by `rotation_rad` about its own centre and re-pinned so that
/// centre sits at `dst_center` (world px).
#[derive(Debug, Clone, Copy)]
pub(crate) struct RotatedRect {
    pub(crate) rect: (f32, f32, f32, f32),
    pub(crate) dst_center: [f32; 2],
    pub(crate) rotation_rad: f32,
}

/// Where [`draw_rotated_scaled_glyph_rgba`] puts a glyph bitmap: the unscaled
/// bitmap's top-left in content px (`src_left`/`src_top`), its per-axis scale,
/// and the world centre and rotation it is turned to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RotatedGlyphPose {
    pub(crate) src_left: f32,
    pub(crate) src_top: f32,
    pub(crate) scale: GlyphScaleSettings,
    pub(crate) dst_center: [f32; 2],
    pub(crate) rotation_rad: f32,
}

/// Blit a color/bitmap-fallback glyph into `dst_rect` by reverse bilinear sampling.
///
/// `dst_rect` is the glyph's already SCALED destination box in CANVAS px —
/// `(left, top, width, height)` — so the caller owns the vertical anchor
/// (box centre on the cell-placed paths, baseline on the baseline-laid ones) and
/// bounds/draw can never disagree about it. `glyph_scale` must be the same scale
/// the rect was built with: only its `width_mul`/`height_mul` are used, to invert
/// the mapping back into glyph-local pixels.
pub(crate) fn draw_scaled_glyph_rgba(
    canvas: &mut RgbaCanvasView<'_>,
    glyph: RgbaView<'_>,
    dst_rect: (f32, f32, f32, f32),
    glyph_scale: GlyphScaleSettings,
) {
    let (scaled_left, scaled_top, scaled_width, scaled_height) = dst_rect;
    let dst_min_x = scaled_left.floor() as i32;
    let dst_max_x = (scaled_left + scaled_width).ceil() as i32;
    let dst_min_y = scaled_top.floor() as i32;
    let dst_max_y = (scaled_top + scaled_height).ceil() as i32;
    let src_center_x = glyph.width as f32 * 0.5;
    let src_center_y = glyph.height as f32 * 0.5;
    let scaled_center_x = scaled_left + scaled_width * 0.5;
    let scaled_center_y = scaled_top + scaled_height * 0.5;

    for dst_y in dst_min_y..dst_max_y {
        if dst_y < 0 || dst_y >= canvas.height as i32 {
            continue;
        }
        for dst_x in dst_min_x..dst_max_x {
            if dst_x < 0 || dst_x >= canvas.width as i32 {
                continue;
            }

            let local_x = ((dst_x as f32 + 0.5 - scaled_center_x) / glyph_scale.width_mul)
                + src_center_x
                - 0.5;
            let local_y = ((dst_y as f32 + 0.5 - scaled_center_y) / glyph_scale.height_mul)
                + src_center_y
                - 0.5;
            let (src_r, src_g, src_b, src_a) =
                bilinear_sample_rgba(glyph.rgba, glyph.width, glyph.height, local_x, local_y);
            if src_a == 0 {
                continue;
            }
            let dst_idx = ((dst_y as usize * canvas.width) + dst_x as usize) * 4;
            blend_pixel_over(
                &mut canvas.rgba[dst_idx..dst_idx + 4],
                src_r,
                src_g,
                src_b,
                src_a,
            );
        }
    }
}

/// Grow `bounds` to the integer world box of a rotated (and scaled) glyph rect.
pub(crate) fn include_rotated_rect_bounds(bounds: &mut PixelBounds, rotated: RotatedRect) {
    let (min_x, min_y, max_x, max_y) = rotated_rect_world_bounds(rotated);
    let min_x_i = min_x.floor() as i32;
    let min_y_i = min_y.floor() as i32;
    let max_x_i = max_x.ceil() as i32;
    let max_y_i = max_y.ceil() as i32;
    bounds.include_rect(
        min_x_i,
        min_y_i,
        (max_x_i - min_x_i).max(1),
        (max_y_i - min_y_i).max(1),
    );
}

/// World `(min_x, min_y, max_x, max_y)` of a rect turned about its own centre and
/// placed at its `dst_center`.
pub(crate) fn rotated_rect_world_bounds(rotated: RotatedRect) -> (f32, f32, f32, f32) {
    let RotatedRect {
        rect: (src_left, src_top, src_width, src_height),
        dst_center: [dst_center_x, dst_center_y],
        rotation_rad,
    } = rotated;
    let src_center_x = src_left + src_width * 0.5;
    let src_center_y = src_top + src_height * 0.5;
    let corners = [
        (src_left, src_top),
        (src_left + src_width, src_top),
        (src_left + src_width, src_top + src_height),
        (src_left, src_top + src_height),
    ];
    let cos_a = rotation_rad.cos();
    let sin_a = rotation_rad.sin();
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for (x, y) in corners {
        let rel_x = x - src_center_x;
        let rel_y = y - src_center_y;
        let tx = dst_center_x + rel_x * cos_a - rel_y * sin_a;
        let ty = dst_center_y + rel_x * sin_a + rel_y * cos_a;
        min_x = min_x.min(tx);
        min_y = min_y.min(ty);
        max_x = max_x.max(tx);
        max_y = max_y.max(ty);
    }
    (min_x, min_y, max_x, max_y)
}

/// A glyph placement that can be rotated rigidly as part of a whole-block turn.
///
/// Implementors expose their world center and own rotation so the shared
/// `rotate_placements_about_centroid` pass can apply `global_rotation_deg`
/// identically on every layout mode (horizontal, vertical, formula/on-path,
/// custom lines). The rotation convention is the standard screen (y-down)
/// matrix `[cos -sin; sin cos]` on a positive angle — the SAME one used by the
/// Ctrl+wheel overlay post-rotation (`default_overlay_quad_scene`), so a
/// positive angle turns text the same visual direction, only crisper.
pub(crate) trait RigidPlacement {
    /// World-space rotation center (the point the placement is pinned to).
    fn placement_center(&self) -> (f32, f32);
    /// Replace the world-space center after the block rotation.
    fn set_placement_center(&mut self, x: f32, y: f32);
    /// Add `angle_rad` to the placement's own rotation.
    fn add_placement_rotation(&mut self, angle_rad: f32);
}

/// Rotate every placement rigidly about the shared centroid by `angle_rad`.
///
/// The centroid is the mean of all placement centers. Each center is rotated
/// about it and `angle_rad` is added to each placement's own rotation, so the
/// whole laid-out block turns as one rigid body. Empty input or a zero angle is
/// a no-op. The pivot (centroid) only translates the result; since the caller
/// grows the canvas to the rotated bounds and trims to alpha, the pivot choice
/// does not change the final trimmed pixels.
pub(crate) fn rotate_placements_about_centroid(
    mut placements: Vec<&mut dyn RigidPlacement>,
    angle_rad: f32,
) {
    if placements.is_empty() || angle_rad == 0.0 {
        return;
    }
    let count = placements.len() as f32;
    let (mut sum_x, mut sum_y) = (0.0f32, 0.0f32);
    for placement in &placements {
        let (x, y) = placement.placement_center();
        sum_x += x;
        sum_y += y;
    }
    let centroid_x = sum_x / count;
    let centroid_y = sum_y / count;
    let (sin_a, cos_a) = angle_rad.sin_cos();
    for placement in &mut placements {
        let (x, y) = placement.placement_center();
        let rel_x = x - centroid_x;
        let rel_y = y - centroid_y;
        placement.set_placement_center(
            centroid_x + rel_x * cos_a - rel_y * sin_a,
            centroid_y + rel_x * sin_a + rel_y * cos_a,
        );
        placement.add_placement_rotation(angle_rad);
    }
}

/// Draw a glyph bitmap scaled and turned about `pose.dst_center` (reverse sampling).
/// `canvas_offset` (`[x_offset, y_offset]`) maps content coordinates to canvas pixels.
pub(crate) fn draw_rotated_scaled_glyph_rgba(
    canvas: &mut RgbaCanvasView<'_>,
    glyph: RgbaView<'_>,
    pose: RotatedGlyphPose,
    canvas_offset: [i32; 2],
) {
    let RotatedGlyphPose {
        src_left,
        src_top,
        scale: glyph_scale,
        dst_center: [dst_center_x, dst_center_y],
        rotation_rad,
    } = pose;
    let [x_offset, y_offset] = canvas_offset;
    if glyph.width == 0 || glyph.height == 0 {
        return;
    }
    let glyph_w = glyph.width;
    let glyph_h = glyph.height;
    let src_center_x = src_left + glyph_w as f32 * 0.5;
    let src_center_y = src_top + glyph_h as f32 * 0.5;
    let cos_a = rotation_rad.cos();
    let sin_a = rotation_rad.sin();
    let (scaled_left, scaled_top, scaled_width, scaled_height) =
        glyph_scale.scaled_rect(src_left, src_top, glyph_w as f32, glyph_h as f32);
    let (min_x, min_y, max_x, max_y) = rotated_rect_world_bounds(RotatedRect {
        rect: (scaled_left, scaled_top, scaled_width, scaled_height),
        dst_center: [dst_center_x, dst_center_y],
        rotation_rad,
    });
    let out_width = canvas.width as i32;
    let out_height = canvas.height as i32;
    let dst_min_x = ((min_x + x_offset as f32).floor() as i32 - 1).max(0);
    let dst_max_x = ((max_x + x_offset as f32).ceil() as i32 + 1).min(out_width);
    let dst_min_y = ((min_y + y_offset as f32).floor() as i32 - 1).max(0);
    let dst_max_y = ((max_y + y_offset as f32).ceil() as i32 + 1).min(out_height);
    for dst_y in dst_min_y..dst_max_y {
        for dst_x in dst_min_x..dst_max_x {
            let world_x = dst_x as f32 + 0.5 - x_offset as f32;
            let world_y = dst_y as f32 + 0.5 - y_offset as f32;
            let rel_x = world_x - dst_center_x;
            let rel_y = world_y - dst_center_y;
            let rotated_x = rel_x * cos_a + rel_y * sin_a;
            let rotated_y = -rel_x * sin_a + rel_y * cos_a;
            let src_x = src_center_x + rotated_x / glyph_scale.width_mul;
            let src_y = src_center_y + rotated_y / glyph_scale.height_mul;
            let local_x = src_x - src_left - 0.5;
            let local_y = src_y - src_top - 0.5;
            let (src_r, src_g, src_b, src_a) =
                bilinear_sample_rgba(glyph.rgba, glyph_w, glyph_h, local_x, local_y);
            if src_a == 0 {
                continue;
            }
            let dst_idx = ((dst_y as usize * canvas.width) + dst_x as usize) * 4;
            blend_pixel_over(
                &mut canvas.rgba[dst_idx..dst_idx + 4],
                src_r,
                src_g,
                src_b,
                src_a,
            );
        }
    }
}

/// Blit a swash glyph image 1:1 with its top-left at canvas pixel `draw`
/// (`[x, y]`), tinting monochrome masks with `text_color`; clips to the canvas.
pub(crate) fn rasterize_unscaled_glyph(
    canvas: &mut RgbaCanvasView<'_>,
    glyph: SwashGlyphView<'_>,
    draw: [i32; 2],
    text_color: [u8; 4],
) {
    let SwashGlyphView {
        content,
        data,
        width: glyph_w,
        height: glyph_h,
    } = glyph;
    let [draw_x, draw_y] = draw;
    for gy in 0..glyph_h {
        for gx in 0..glyph_w {
            let dst_x = draw_x + i32::try_from(gx).unwrap_or(i32::MAX);
            let dst_y = draw_y + i32::try_from(gy).unwrap_or(i32::MAX);
            if dst_x < 0 || dst_y < 0 || dst_x >= canvas.width as i32 || dst_y >= canvas.height as i32 {
                continue;
            }

            let (src_r, src_g, src_b, src_a) =
                sample_swash_pixel(&content, data, glyph_w, gx, gy, text_color);
            if src_a == 0 {
                continue;
            }

            let dst_idx = ((dst_y as usize * canvas.width) + dst_x as usize) * 4;
            blend_pixel_over(&mut canvas.rgba[dst_idx..dst_idx + 4], src_r, src_g, src_b, src_a);
        }
    }
}

#[must_use]
pub(crate) fn trim_rendered_image_to_alpha_bounds(
    image: RenderedTextImage,
    keep_pad_px: u32,
) -> RenderedTextImage {
    if image.width == 0 || image.height == 0 {
        return image;
    }

    let width = image.width as usize;
    let height = image.height as usize;
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;

    for y in 0..height {
        for x in 0..width {
            let alpha = image.rgba[(y * width + x) * 4 + 3];
            if alpha == 0 {
                continue;
            }
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
            found = true;
        }
    }

    if !found {
        return image;
    }

    let keep_pad = keep_pad_px as usize;
    let crop_min_x = min_x.saturating_sub(keep_pad);
    let crop_min_y = min_y.saturating_sub(keep_pad);
    let crop_max_x = max_x.saturating_add(keep_pad).min(width.saturating_sub(1));
    let crop_max_y = max_y.saturating_add(keep_pad).min(height.saturating_sub(1));
    let crop_width = crop_max_x.saturating_sub(crop_min_x).saturating_add(1);
    let crop_height = crop_max_y.saturating_sub(crop_min_y).saturating_add(1);

    if crop_width == width && crop_height == height {
        return image;
    }

    let mut rgba = vec![0u8; crop_width.saturating_mul(crop_height).saturating_mul(4)];
    for y in 0..crop_height {
        let src_start = ((crop_min_y + y) * width + crop_min_x) * 4;
        let src_end = src_start + crop_width * 4;
        let dst_start = y * crop_width * 4;
        let dst_end = dst_start + crop_width * 4;
        rgba[dst_start..dst_end].copy_from_slice(&image.rgba[src_start..src_end]);
    }

    // Preserve the extra-info centers, shifted by the actual crop origin so they
    // stay fixed relative to the glyphs (the new top-left is `(crop_min_x,
    // crop_min_y)`). `content_origin_x/y` keep their historical reset to 0.
    let mut extra = image.extra;
    // Crop origins are image-pixel coordinates, far below f32's 2^24 integer-exact
    // range, so the usize->f32 conversion is lossless here.
    extra.shift(-(crop_min_x as f32), -(crop_min_y as f32));
    // The warp placement anchor moves with the glyphs exactly like the centers.
    let warp_anchor = image
        .warp_anchor
        .map(|[x, y]| [x - crop_min_x as f32, y - crop_min_y as f32]);
    // So does the layout origin. A crop origin beyond i64 cannot occur for a buffer
    // that fits in memory; were it to, the origin is dropped (untrackable).
    let layout_origin = i64::try_from(crop_min_x)
        .ok()
        .zip(i64::try_from(crop_min_y).ok())
        .and_then(|(dx, dy)| shifted_layout_origin(image.layout_origin, -dx, -dy));

    RenderedTextImage {
        width: crop_width as u32,
        height: crop_height as u32,
        rgba,
        warnings: image.warnings,
        content_origin_x: 0,
        content_origin_y: 0,
        extra,
        // Cropping changes pixels, not which font drew which character.
        font_fallbacks: image.font_fallbacks,
        warp_anchor,
        layout_origin,
    }
}

/// Largest side, in px, [`center_on_warp_anchor`] may pad an image to. A warp whose
/// box centre lies so far from its ink that centring would exceed this is left
/// un-centred with a warning instead of allocating an unbounded canvas.
const MAX_WARP_ANCHOR_SIDE_PX: u32 = 16_384;

/// Leading/trailing transparent padding along one axis that moves `anchor`
/// (image px, pixel `i` spans `[i, i + 1)`) onto the centre of a `size`-px axis.
///
/// The pad difference is `round(size - 2 * anchor)`, so the anchor ends at most
/// 0.25 px from the new centre (half the rounding error of that difference); a
/// half-way tie rounds away from zero. Never crops: both pads are `>= 0`. `None`
/// for a non-finite anchor or a pad that does not fit `u32`.
#[must_use]
fn warp_anchor_axis_pads(size: u32, anchor: f32) -> Option<(u32, u32)> {
    if !anchor.is_finite() {
        return None;
    }
    // f64 keeps every u32 size and every f32 anchor exact.
    let diff = (f64::from(size) - 2.0 * f64::from(anchor)).round();
    if !diff.is_finite() || diff.abs() > f64::from(u32::MAX) {
        return None;
    }
    // Range-checked above, integral after `round`, so the conversion is exact.
    let magnitude = diff.abs() as u32;
    Some(if diff >= 0.0 { (magnitude, 0) } else { (0, magnitude) })
}

/// Finish a vector-warped render: pad `image` with transparent pixels so its
/// `warp_anchor` (the centre of the warp normalization box) becomes the image
/// centre, then clear the anchor.
///
/// Why: consumers place a text image by its CENTRE (the typing tab draws it
/// `from_center_size(center_page_px, …)`), and the authoring frame of the warp is
/// the UN-WARPED image, whose centre is the warp-box centre. A warp that grows the
/// ink asymmetrically, or translates it, would otherwise be re-centred on the
/// warped ink by the trim and drawn shifted against its preview.
///
/// Contract: never crops ink; the anchor lands within 0.25 px of the centre (see
/// [`warp_anchor_axis_pads`]); `extra` centres and `content_origin_x/y` move with
/// the content. An image without an anchor (every un-warped render) is returned
/// untouched, byte-identical. A non-finite anchor or one that would need a side
/// above [`MAX_WARP_ANCHOR_SIDE_PX`] leaves the image un-centred, logs a warning
/// and adds it to `warnings`.
#[must_use]
pub(crate) fn center_on_warp_anchor(mut image: RenderedTextImage) -> RenderedTextImage {
    let Some(anchor) = image.warp_anchor.take() else {
        return image;
    };
    let pads = warp_anchor_axis_pads(image.width, anchor[0])
        .zip(warp_anchor_axis_pads(image.height, anchor[1]))
        .and_then(|((left, right), (top, bottom))| {
            let out_width = image.width.checked_add(left)?.checked_add(right)?;
            let out_height = image.height.checked_add(top)?.checked_add(bottom)?;
            (out_width <= MAX_WARP_ANCHOR_SIDE_PX && out_height <= MAX_WARP_ANCHOR_SIDE_PX)
                .then_some((left, top, out_width, out_height))
        });
    // A buffer that does not match its dimensions cannot be re-framed row by row.
    let consistent = usize::try_from(image.width)
        .ok()
        .zip(usize::try_from(image.height).ok())
        .and_then(|(w, h)| w.checked_mul(h)?.checked_mul(4))
        == Some(image.rgba.len());
    let Some((left, top, out_width, out_height)) = pads.filter(|_| consistent) else {
        let message = format!(
            "ms_text_render::center_on_warp_anchor: warped text left un-centred: anchor {anchor:?} \
             cannot be centred in a {}x{} image ({} RGBA bytes) within {MAX_WARP_ANCHOR_SIDE_PX} px per side",
            image.width, image.height, image.rgba.len()
        );
        runtime_log::log_warn(message.clone());
        image.warnings.push(message);
        return image;
    };
    if left == 0 && top == 0 && out_width == image.width && out_height == image.height {
        return image;
    }
    // Both sides are <= MAX_WARP_ANCHOR_SIDE_PX, so every index below fits usize.
    let (src_w, src_h) = (image.width as usize, image.height as usize);
    let (dst_w, dst_h) = (out_width as usize, out_height as usize);
    let (left_px, top_px) = (left as usize, top as usize);
    let mut rgba = vec![0u8; dst_w * dst_h * 4];
    for y in 0..src_h {
        let src_start = y * src_w * 4;
        let dst_start = ((y + top_px) * dst_w + left_px) * 4;
        rgba[dst_start..dst_start + src_w * 4]
            .copy_from_slice(&image.rgba[src_start..src_start + src_w * 4]);
    }
    // Pads are <= MAX_WARP_ANCHOR_SIDE_PX, far below f32's 2^24 integer-exact range.
    image.extra.shift(left as f32, top as f32);
    image.shift_layout_origin(i64::from(left), i64::from(top));
    image.content_origin_x = image.content_origin_x.saturating_add(left);
    image.content_origin_y = image.content_origin_y.saturating_add(top);
    image.width = out_width;
    image.height = out_height;
    image.rgba = rgba;
    image
}

pub(crate) fn bilinear_sample_rgba(
    rgba: &[u8],
    width: usize,
    height: usize,
    x: f32,
    y: f32,
) -> (u8, u8, u8, u8) {
    if width == 0 || height == 0 {
        return (0, 0, 0, 0);
    }
    if x < -0.5 || y < -0.5 || x > width as f32 - 0.5 || y > height as f32 - 0.5 {
        return (0, 0, 0, 0);
    }

    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let x1 = x0 + 1;
    let y1 = y0 + 1;
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;

    let c00 = rgba_pixel_at(rgba, width, height, x0, y0);
    let c10 = rgba_pixel_at(rgba, width, height, x1, y0);
    let c01 = rgba_pixel_at(rgba, width, height, x0, y1);
    let c11 = rgba_pixel_at(rgba, width, height, x1, y1);

    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;

    let mut out = [0u8; 4];
    for channel in 0..4 {
        let value = f32::from(c00[channel]) * w00
            + f32::from(c10[channel]) * w10
            + f32::from(c01[channel]) * w01
            + f32::from(c11[channel]) * w11;
        out[channel] = value.round().clamp(0.0, 255.0) as u8;
    }
    (out[0], out[1], out[2], out[3])
}

fn rgba_pixel_at(rgba: &[u8], width: usize, height: usize, x: i32, y: i32) -> [u8; 4] {
    if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
        return [0, 0, 0, 0];
    }

    let idx = ((y as usize * width) + x as usize) * 4;
    [
        *rgba.get(idx).unwrap_or(&0),
        *rgba.get(idx + 1).unwrap_or(&0),
        *rgba.get(idx + 2).unwrap_or(&0),
        *rgba.get(idx + 3).unwrap_or(&0),
    ]
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_WARP_ANCHOR_SIDE_PX, RigidPlacement, center_on_warp_anchor,
        rotate_placements_about_centroid, sample_swash_alpha, trim_rendered_image_to_alpha_bounds,
        warp_anchor_axis_pads,
    };
    use crate::types::RenderedTextImage;
    use cosmic_text::SwashContent;

    /// Minimal `RigidPlacement` for exercising the centroid rotation math.
    struct TestPlacement {
        x: f32,
        y: f32,
        rot: f32,
    }

    impl RigidPlacement for TestPlacement {
        fn placement_center(&self) -> (f32, f32) {
            (self.x, self.y)
        }
        fn set_placement_center(&mut self, x: f32, y: f32) {
            self.x = x;
            self.y = y;
        }
        fn add_placement_rotation(&mut self, angle_rad: f32) {
            self.rot += angle_rad;
        }
    }

    #[test]
    fn rotate_placements_about_centroid_turns_block_90_degrees() {
        // Two points on a horizontal line about centroid (1,0). A +90° screen
        // rotation (y-down matrix) maps the horizontal pair to a vertical pair
        // and adds the angle to each own rotation.
        let mut a = TestPlacement { x: 0.0, y: 0.0, rot: 0.0 };
        let mut b = TestPlacement { x: 2.0, y: 0.0, rot: 0.0 };
        let angle = std::f32::consts::FRAC_PI_2;
        rotate_placements_about_centroid(
            vec![&mut a as &mut dyn RigidPlacement, &mut b as &mut dyn RigidPlacement],
            angle,
        );
        // Centroid (1,0): a=(-1,0)->(1,-1), b=(1,0)->(1,1) under [cos -sin; sin cos].
        assert!((a.x - 1.0).abs() < 1e-5 && (a.y - -1.0).abs() < 1e-5, "a={:?}", (a.x, a.y));
        assert!((b.x - 1.0).abs() < 1e-5 && (b.y - 1.0).abs() < 1e-5, "b={:?}", (b.x, b.y));
        assert!((a.rot - angle).abs() < 1e-5 && (b.rot - angle).abs() < 1e-5);
    }

    #[test]
    fn rotate_placements_about_centroid_zero_angle_is_noop() {
        let mut a = TestPlacement { x: 3.0, y: 5.0, rot: 0.25 };
        rotate_placements_about_centroid(vec![&mut a as &mut dyn RigidPlacement], 0.0);
        assert_eq!((a.x, a.y, a.rot), (3.0, 5.0, 0.25));
    }

    #[test]
    fn sample_swash_alpha_handles_subpixel_content() {
        let alpha = sample_swash_alpha(&SwashContent::SubpixelMask, &[10, 25, 18], 1, 0, 0);
        assert_eq!(alpha, 25);
    }

    #[test]
    fn trim_rendered_image_crops_transparent_edges() {
        let image = RenderedTextImage {
            content_origin_x: 0,
            content_origin_y: 0,
            extra: crate::types::RenderedTextExtraInfo::default(),
            font_fallbacks: crate::types::FontFallbackReport::default(),
            width: 4,
            height: 3,
            rgba: vec![
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
                0, 0, 0, 0, 1, 2, 3, 255, 4, 5, 6, 255, 0, 0, 0, 0, //
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
            ],
            warnings: vec!["kept".to_string()],
            warp_anchor: None,
            layout_origin: None,
        };

        let trimmed = trim_rendered_image_to_alpha_bounds(image, 0);
        assert_eq!(trimmed.width, 2);
        assert_eq!(trimmed.height, 1);
        assert_eq!(trimmed.warnings, vec!["kept".to_string()]);
    }

    /// A `width x height` transparent image with one opaque pixel at `ink`.
    fn image_with_ink(width: u32, height: u32, ink: [usize; 2]) -> RenderedTextImage {
        let mut image = RenderedTextImage::transparent(width, height);
        let idx = (ink[1] * width as usize + ink[0]) * 4;
        image.rgba[idx..idx + 4].copy_from_slice(&[9, 8, 7, 255]);
        image
    }

    #[test]
    fn warp_anchor_axis_pads_put_the_anchor_on_the_centre() {
        // Anchor right of centre -> pad the right; left of centre -> pad the left.
        assert_eq!(warp_anchor_axis_pads(10, 7.0), Some((0, 4)));
        assert_eq!(warp_anchor_axis_pads(10, 2.0), Some((6, 0)));
        assert_eq!(warp_anchor_axis_pads(10, 5.0), Some((0, 0)));
        // Off-image anchors still centre (no crop, pads only).
        assert_eq!(warp_anchor_axis_pads(10, -3.0), Some((16, 0)));
        // Fractional: diff = 10 - 2*6.3 = -2.6 -> 3 trailing; the anchor then sits
        // 0.2 px from the 13-px centre, inside the documented 0.25 px.
        assert_eq!(warp_anchor_axis_pads(10, 6.3), Some((0, 3)));
        assert_eq!(warp_anchor_axis_pads(10, f32::NAN), None);
        assert_eq!(warp_anchor_axis_pads(10, f32::INFINITY), None);
    }

    #[test]
    fn center_on_warp_anchor_pads_and_moves_content_and_centers() {
        let mut image = image_with_ink(6, 4, [1, 1]);
        image.warp_anchor = Some([1.5, 3.0]);
        image.extra.mean_center = Some([1.5, 1.5]);
        let centered = center_on_warp_anchor(image);
        // x: diff = 6 - 3 = 3 -> 3 px on the left; y: diff = 4 - 6 = -2 -> 2 px below.
        assert_eq!((centered.width, centered.height), (9, 6));
        assert_eq!(centered.warp_anchor, None, "the anchor is consumed");
        assert_eq!((centered.content_origin_x, centered.content_origin_y), (3, 0));
        assert_eq!(centered.extra.mean_center, Some([4.5, 1.5]));
        let idx = (centered.width as usize + 4) * 4;
        assert_eq!(&centered.rgba[idx..idx + 4], &[9, 8, 7, 255], "ink moved by the left pad");
        assert_eq!(
            centered.rgba.iter().skip(3).step_by(4).filter(|alpha| **alpha > 0).count(),
            1,
            "padding is transparent and no ink is lost"
        );
    }

    #[test]
    fn center_on_warp_anchor_without_anchor_is_untouched() {
        let image = image_with_ink(5, 3, [2, 1]);
        let before = (image.width, image.height, image.rgba.clone());
        let after = center_on_warp_anchor(image);
        assert_eq!((after.width, after.height, after.rgba), before);
        assert!(after.warnings.is_empty());
    }

    #[test]
    fn center_on_warp_anchor_refuses_an_unbounded_canvas_with_a_warning() {
        let mut image = image_with_ink(4, 4, [0, 0]);
        image.warp_anchor = Some([-(MAX_WARP_ANCHOR_SIDE_PX as f32), 2.0]);
        let after = center_on_warp_anchor(image);
        assert_eq!((after.width, after.height), (4, 4), "left un-centred");
        assert_eq!(after.warp_anchor, None);
        assert_eq!(after.warnings.len(), 1, "the refusal is reported");
    }

    #[test]
    fn trim_shifts_the_warp_anchor_with_the_crop() {
        let mut image = image_with_ink(6, 5, [3, 2]);
        image.warp_anchor = Some([2.5, 4.0]);
        let trimmed = trim_rendered_image_to_alpha_bounds(image, 1);
        // Crop origin (2, 1).
        assert_eq!(trimmed.warp_anchor, Some([0.5, 3.0]));
    }
}
