/*
File: src/tabs/typing/render_next/effects/image_ops.rs

Purpose:
Общие image/math helper'ы для post-effects нового рендера typing.

Main responsibilities:
- держать blur/dilate/blend helpers и EDT-адаптеры отдельно от конкретных эффектов;
- переиспользоваться несколькими effect-модулями без копипасты;
- содержать локальные тесты на безопасные image helper'ы.

Notes:
This file also owns the alpha-composition math shared by stroke and glow: `source_peak_alpha`
(the source-opacity estimate that separates contour coverage from baked-in text transparency),
`required_under_alpha_for_total_alpha` (the source-over inversion used to place a layer UNDER a
partially transparent source) and `under_layer_coverage_gain` (the same inversion expressed as a
multiplier, which is what keeps opaque sources bit-exact). One owner, because "how much of a
layer survives under this pixel" was previously answered separately per effect.

Dilation comes in two production forms, both taking four independent per-side extents:
`dilate_alpha_rect` (separable sliding-window maximum, O(width*height)) and
`dilate_alpha_ellipse` (per-quadrant semi-axes, exact lattice inequality — deliberately not the
cv2 element of `ms_region_postprocess::dilate_ellipse`; O(width*height*(up+down+1))). The legacy
iterated `dilate_alpha_max_filter3` is test-only now and serves as the reference the
rectangle equivalence golden compares against.

The Euclidean distance transform itself is owned by `ms_raster` (`squared_distance_*`); this file
keeps only the two `pub(crate)` adapters the glow and dry-media effects call, which map an
invalid shape onto the module's historical all-INF / empty fallback. Their output is pinned bit
for bit by `edt_characterization_is_bit_exact`.
*/

use super::super::raster::{RgbaCanvasView, RgbaView, blend_pixel_over};
#[cfg(test)]
use super::super::types::RenderedTextImage;
use rayon::prelude::*;
use std::collections::VecDeque;

/// Composites a straight-alpha RGBA `src` buffer over `dst` in place, pixel for pixel.
///
/// Both buffers are interpreted as packed unmultiplied RGBA. Each output pixel is
/// computed independently from the read-only `src`, so the work is parallelized by
/// row-aligned 4-byte pixel chunks; the result is bit-identical to a sequential pass.
pub(crate) fn blend_full_image_over(dst: &mut [u8], src: &[u8]) {
    let pixel_count = (dst.len() / 4).min(src.len() / 4);
    let dst_pixels = &mut dst[..pixel_count * 4];
    // Each destination pixel depends only on the matching src pixel (no scatter,
    // no shared mutable state), so per-pixel parallelism is exact-equality safe.
    dst_pixels
        .par_chunks_mut(4)
        .enumerate()
        .for_each(|(idx, dst_pixel)| {
            let base = idx * 4;
            let src_a = src[base + 3];
            if src_a == 0 {
                return;
            }
            blend_pixel_over(dst_pixel, src[base], src[base + 1], src[base + 2], src_a);
        });
}

/// Gaussian-blurs an unmultiplied RGBA buffer in place using a separable two-pass kernel.
///
/// `sigma` is the Gaussian standard deviation in pixels. Each color channel is blurred
/// independently in straight (non-premultiplied) space, replicating the kernel construction
/// and edge handling of `image::imageops::blur` (image 0.25): the kernel size is derived from
/// `image`'s `kernel_size_from_sigma` formula, the weights are an `image`-identical normalized
/// Gaussian, the intermediate horizontal pass is kept in `f32` (not re-quantized), and edges
/// replicate (clamp-to-edge). The horizontal pass is parallelized over output rows and the
/// vertical pass over output rows; both passes read from an immutable source, so the result
/// is deterministic and has the no-full-clone property (the only auxiliary buffer is a
/// transient `f32` scratch, not a copy of the output).
///
/// Visual-equivalence note: this separable kernel matches `image::imageops::blur` within a
/// 2/255 per-channel tolerance across the production sigma range (golden test
/// `separable_blur_matches_image_blur_within_tolerance`, verified sigma ∈
/// {0.35, 0.5, 1.0, 1.5, 2.4, 4.0, 8.0}, measured max 0/255 for both the RGBA and alpha paths).
pub(crate) fn gaussian_blur_rgba_in_place(rgba: &mut [u8], width: u32, height: u32, sigma: f32) {
    if sigma <= f32::EPSILON || width == 0 || height == 0 {
        return;
    }
    let expected_len = width as usize * height as usize * 4;
    if rgba.len() != expected_len {
        return;
    }
    separable_gaussian_blur_interleaved(rgba, width as usize, height as usize, 4, sigma);
}

/// Gaussian-blurs a single-channel (alpha) buffer in place using a separable two-pass kernel.
///
/// Mirrors `gaussian_blur_rgba_in_place` for 1-byte-per-pixel data; same kernel, edge
/// handling, and parallelization strategy.
pub(crate) fn gaussian_blur_alpha_in_place(alpha: &mut [u8], width: u32, height: u32, sigma: f32) {
    if sigma <= f32::EPSILON || width == 0 || height == 0 {
        return;
    }
    let expected_len = width as usize * height as usize;
    if alpha.len() != expected_len {
        return;
    }
    separable_gaussian_blur_interleaved(alpha, width as usize, height as usize, 1, sigma);
}

/// Gaussian-blurs a single-channel `f32` alpha field in place using the separable kernel.
///
/// Same kernel construction and replicate (clamp-to-edge) handling as
/// `gaussian_blur_alpha_in_place`, but the data stays in `f32` end to end: there is no
/// intermediate or final quantization to `u8`. Callers that must blur a pre-composite
/// glow/alpha field without introducing banding blur here and round to `u8` only once,
/// at composite time. Determinism and the parallel/sequential equivalence hold because
/// every output element is a pure function of the immutable input.
pub(crate) fn gaussian_blur_alpha_f32_in_place(
    alpha: &mut [f32],
    width: u32,
    height: u32,
    sigma: f32,
) {
    if sigma <= f32::EPSILON || width == 0 || height == 0 {
        return;
    }
    let expected_len = width as usize * height as usize;
    if alpha.len() != expected_len {
        return;
    }
    separable_gaussian_blur_f32(alpha, width as usize, height as usize, sigma);
}

/// Half-width, in pixels, of the separable Gaussian kernel used for `sigma`.
///
/// A caller that blurs a padded canvas must expand its padding by this many pixels so the
/// blur tail is not clipped at the canvas rim. Returns `0` for a non-positive `sigma`
/// (no blur is applied there). The `usize -> u32` conversion saturates, so a required
/// padding can never be silently dropped to zero; production glow sigmas (clamped <= 2.0)
/// yield single-digit radii, far from the saturation point.
#[must_use]
pub(crate) fn gaussian_blur_kernel_radius(sigma: f32) -> u32 {
    if sigma <= f32::EPSILON {
        return 0;
    }
    u32::try_from(image_kernel_size_from_sigma(sigma) / 2).unwrap_or(u32::MAX)
}

/// Derives the odd 1D kernel size for `sigma`, identical to image 0.25's
/// `GaussianBlurParameters::kernel_size_from_sigma`.
///
/// Returns `max(3, floor((((sigma - 0.8) / 0.3 + 1) * 2) + 1))` bumped to the next odd value.
/// `sigma` must be `> 0`; production blur sigmas are always positive.
fn image_kernel_size_from_sigma(sigma: f32) -> usize {
    // Mirror image's formula verbatim, including the `.max(3.) as u32` truncation toward zero.
    let possible = (((sigma - 0.8) / 0.3 + 1.0) * 2.0 + 1.0).max(3.0);
    // `possible` is a small positive value here, so the truncating cast cannot lose data.
    let possible = possible as usize;
    if possible.is_multiple_of(2) {
        possible + 1
    } else {
        possible
    }
}

/// Builds a normalized 1D Gaussian kernel matching image 0.25's `get_gaussian_kernel_1d`.
///
/// The kernel has `kernel_size` taps with integer center `mean = kernel_size / 2`; weight at
/// index `x` is `exp(-0.5 * ((x - mean) / sigma)^2) * 1 / (sqrt(2*PI) * sigma)`, normalized so
/// the taps sum to 1. This reproduces image's exact weights (same scale factor and ordering)
/// so the convolution stays within tolerance, including the slight asymmetry image inherits
/// from the integer `mean` when `kernel_size` is odd (here it is centered, so symmetric).
fn gaussian_kernel_1d(sigma: f32) -> Vec<f32> {
    let kernel_size = image_kernel_size_from_sigma(sigma);
    let mut kernel = vec![0.0f32; kernel_size];
    let scale = 1.0 / ((2.0 * std::f32::consts::PI).sqrt() * sigma);
    // image uses integer division for the mean; for odd kernel_size this is the true center.
    let mean = (kernel_size / 2) as f32;
    let mut sum = 0.0f32;
    for (x, weight) in kernel.iter_mut().enumerate() {
        let d = (x as f32 - mean) / sigma;
        let w = (-0.5 * d * d).exp() * scale;
        *weight = w;
        sum += w;
    }
    if sum != 0.0 {
        let inv = 1.0 / sum;
        for w in &mut kernel {
            *w *= inv;
        }
    }
    kernel
}

/// Runs a separable Gaussian blur over an interleaved `channels`-per-pixel buffer in place.
///
/// Each channel is convolved independently in straight space, matching `image::imageops::blur`
/// (image 0.25): the horizontal pass result is kept in `f32` (NOT re-quantized to `u8`) before
/// the vertical pass, edges use replicate (clamp index to `0..len-1`) handling, and the final
/// value is rounded half-away-from-zero (matching image's `f32::round`) and clamped to `0..=255`.
/// The horizontal pass writes an `f32` scratch parallelized over rows; the vertical pass reads
/// the immutable scratch and writes back into `buffer`, parallelized over rows.
fn separable_gaussian_blur_interleaved(
    buffer: &mut [u8],
    width: usize,
    height: usize,
    channels: usize,
    sigma: f32,
) {
    let kernel = gaussian_kernel_1d(sigma);
    // image uses `kernel_size / 2` (integer) as the anchor offset; for the odd kernel
    // produced here this equals (len - 1) / 2, the symmetric center.
    let radius = kernel.len() / 2;
    let row_stride = width * channels;

    // Horizontal pass: read `buffer`, write `f32` scratch. Keeping the intermediate in f32
    // (instead of rounding to u8) is required to match image's two-pass f32 accumulation.
    let mut scratch = vec![0.0f32; buffer.len()];
    scratch
        .par_chunks_mut(row_stride)
        .enumerate()
        .for_each(|(y, out_row)| {
            let in_row = &buffer[y * row_stride..(y + 1) * row_stride];
            for x in 0..width {
                for c in 0..channels {
                    let mut acc = 0.0f32;
                    for (k, &w) in kernel.iter().enumerate() {
                        // Clamp the sample column to the row bounds (replicate edges).
                        let sx = (x as isize + k as isize - radius as isize)
                            .clamp(0, width as isize - 1) as usize;
                        acc += w * f32::from(in_row[sx * channels + c]);
                    }
                    out_row[x * channels + c] = acc;
                }
            }
        });

    // Vertical pass: read the f32 `scratch`, write `buffer`. Output rows are independent; the
    // vertical neighbors are gathered from the immutable `scratch` buffer.
    buffer
        .par_chunks_mut(row_stride)
        .enumerate()
        .for_each(|(y, out_row)| {
            for x in 0..width {
                for c in 0..channels {
                    let mut acc = 0.0f32;
                    for (k, &w) in kernel.iter().enumerate() {
                        // Clamp the sample row to the image bounds (replicate edges).
                        let sy = (y as isize + k as isize - radius as isize)
                            .clamp(0, height as isize - 1)
                            as usize;
                        acc += w * scratch[sy * row_stride + x * channels + c];
                    }
                    // image rounds half-away-from-zero via f32::round, then casts to u8.
                    out_row[x * channels + c] = acc.round().clamp(0.0, 255.0) as u8;
                }
            }
        });
}

/// Runs a separable Gaussian blur over a single-channel `f32` buffer in place.
///
/// Identical kernel and replicate-edge handling to `separable_gaussian_blur_interleaved`
/// (channels = 1) but keeps full `f32` precision throughout: the horizontal pass writes an
/// `f32` scratch, the vertical pass reads it and writes back into `buffer` with no rounding
/// or clamping. Both passes are parallelized over rows and read from an immutable source, so
/// the result is deterministic and bit-identical between the parallel and a sequential pass.
fn separable_gaussian_blur_f32(buffer: &mut [f32], width: usize, height: usize, sigma: f32) {
    let kernel = gaussian_kernel_1d(sigma);
    let radius = kernel.len() / 2;

    // Horizontal pass: read `buffer`, write `f32` scratch.
    let mut scratch = vec![0.0f32; buffer.len()];
    scratch
        .par_chunks_mut(width)
        .enumerate()
        .for_each(|(y, out_row)| {
            let in_row = &buffer[y * width..(y + 1) * width];
            for (x, out_px) in out_row.iter_mut().enumerate() {
                let mut acc = 0.0f32;
                for (k, &w) in kernel.iter().enumerate() {
                    let sx = (x as isize + k as isize - radius as isize)
                        .clamp(0, width as isize - 1) as usize;
                    acc += w * in_row[sx];
                }
                *out_px = acc;
            }
        });

    // Vertical pass: read the immutable `scratch`, write `buffer`.
    buffer
        .par_chunks_mut(width)
        .enumerate()
        .for_each(|(y, out_row)| {
            for (x, out_px) in out_row.iter_mut().enumerate() {
                let mut acc = 0.0f32;
                for (k, &w) in kernel.iter().enumerate() {
                    let sy = (y as isize + k as isize - radius as isize)
                        .clamp(0, height as isize - 1)
                        as usize;
                    acc += w * scratch[sy * width + x];
                }
                *out_px = acc;
            }
        });
}

/// Expands `alpha` with a 3x3 max filter `iterations` times, growing opaque regions.
///
/// `alpha` is a single-channel `width * height` buffer mutated in place. Edges replicate
/// (neighbors clamp to the image bounds). Each iteration reads the previous state and
/// writes a fresh scratch buffer; the output rows of one iteration are independent and
/// parallelized, so each iteration is bit-identical to the sequential filter.
///
/// Test-only: production code dilates through `dilate_alpha_rect` (which is `O(1)` amortized
/// per pixel and supports asymmetric extents). This iterated filter is kept as the independent
/// reference the `dilate_alpha_rect` equivalence golden compares against.
#[cfg(test)]
pub(crate) fn dilate_alpha_max_filter3(
    alpha: &mut [u8],
    width: usize,
    height: usize,
    iterations: usize,
) {
    if iterations == 0 || width == 0 || height == 0 || alpha.len() != width * height {
        return;
    }
    let mut tmp = vec![0u8; alpha.len()];
    for _ in 0..iterations {
        // Output rows depend only on the read-only `alpha` snapshot of this iteration.
        tmp.par_chunks_mut(width)
            .enumerate()
            .for_each(|(y, out_row)| {
                let y0 = y.saturating_sub(1);
                let y1 = (y + 1).min(height - 1);
                for (x, out_px) in out_row.iter_mut().enumerate() {
                    let x0 = x.saturating_sub(1);
                    let x1 = (x + 1).min(width - 1);
                    let mut max_a = 0u8;
                    for ny in y0..=y1 {
                        let row = ny * width;
                        for nx in x0..=x1 {
                            max_a = max_a.max(alpha[row + nx]);
                        }
                    }
                    *out_px = max_a;
                }
            });
        alpha.copy_from_slice(tmp.as_slice());
    }
}

/// Dilates `alpha` with an axis-aligned, possibly asymmetric rectangle.
///
/// `alpha` is a single-channel `width * height` buffer mutated in place; the four extents are
/// the reach, in px, that an opaque pixel gains towards each side (`left`/`right` along x,
/// `up`/`down` along y). Because dilation mirrors its structuring element, the output at `x`
/// reads the source over `[x - right, x + left]` — a pure right-side extent therefore grows
/// the shape to the right. Out-of-image indices are dropped, which is identical to the
/// clamp-to-edge handling of `dilate_alpha_max_filter3` (repeating an edge pixel cannot change
/// a maximum). Extents beyond the image, zero extents, and zero-sized images are all handled
/// without panicking; a `width * height` mismatch leaves the buffer untouched.
///
/// The filter is separable: a horizontal sliding-window maximum followed by a vertical one
/// (run on a transposed copy so both use the same row kernel and row-parallel access). Each
/// pass is `O(1)` amortized per pixel via a monotonic index deque, so the total cost is
/// `O(width * height)` regardless of the extents. Every output row is written from a read-only
/// snapshot, so the rayon-parallel result is bit-identical to a sequential pass.
///
/// With `left == right == up == down == n` this is exactly `dilate_alpha_max_filter3(.., n)`.
pub(crate) fn dilate_alpha_rect(
    alpha: &mut [u8],
    width: usize,
    height: usize,
    left: usize,
    right: usize,
    up: usize,
    down: usize,
) {
    if width == 0 || height == 0 || alpha.len() != width * height {
        return;
    }
    // Reach past the image edge adds nothing: every wider window covers the same pixels as
    // the widest in-bounds one, so clamping keeps the result exact and bounds the work.
    let left = left.min(width - 1);
    let right = right.min(width - 1);
    let up = up.min(height - 1);
    let down = down.min(height - 1);

    if left != 0 || right != 0 {
        let source = alpha.to_vec();
        alpha
            .par_chunks_mut(width)
            .zip(source.par_chunks(width))
            .for_each(|(dst_row, src_row)| {
                let mut window = VecDeque::with_capacity(left + right + 2);
                sliding_max_row(src_row, dst_row, right, left, &mut window);
            });
    }

    if up != 0 || down != 0 {
        // Columns become rows: the vertical pass then reuses the same cache-friendly,
        // row-parallel kernel instead of striding the buffer by `width`.
        let mut transposed = vec![0u8; alpha.len()];
        transpose_u8(alpha, &mut transposed, width, height);
        let mut dilated = vec![0u8; alpha.len()];
        dilated
            .par_chunks_mut(height)
            .zip(transposed.par_chunks(height))
            .for_each(|(dst_col, src_col)| {
                let mut window = VecDeque::with_capacity(up + down + 2);
                sliding_max_row(src_col, dst_col, down, up, &mut window);
            });
        transpose_u8(&dilated, alpha, height, width);
    }
}

/// Dilates `alpha` with an ellipse whose four quadrants use the four per-side extents.
///
/// `alpha` is a single-channel `width * height` buffer mutated in place. An element offset
/// `(dx, dy)` belongs to the ellipse iff `(dx/rx)^2 + (dy/ry)^2 <= 1`, where `rx` is `right`
/// for `dx >= 0` and `left` otherwise, and `ry` is `down` for `dy >= 0` and `up` otherwise.
/// A zero semi-axis degenerates to that side's axis line only, and the centre offset is always
/// part of the element. Like `dilate_alpha_rect`, the element is mirrored when applied: the
/// output row `y` reads source row `y - dy`, so `down` grows the shape downwards.
///
/// Implemented per output row: for every `dy` the row half-widths come from
/// `ellipse_row_half_width` (exact integer arithmetic, so lattice points lying exactly on the
/// ellipse are kept), and the source
/// row's sliding-window maximum over `[-lx, rx]` is `max`-ed into the output row. Cost is
/// `O(width * height * (up + down + 1))`. Output rows read only the immutable source snapshot,
/// so the rayon-parallel result is bit-identical to a sequential pass. Zero-sized images, zero
/// extents, extents larger than the image, and a `width * height` mismatch are all handled
/// without panicking.
///
/// Deliberately a different element from `ms_region_postprocess::dilate_ellipse` (the region
/// post-processing's cv2 element, binary and symmetric, row half-widths ROUNDED half to even, so
/// at radius 6 row `dy = 2` spans ±6 where this exact inequality gives ±5): this one is
/// grey-level, asymmetric and lattice-exact, and the soft-glow outlines are pinned on it. Neither
/// may be routed through the other; `dilate_ellipse_is_not_the_cv2_element` pins the difference.
pub(crate) fn dilate_alpha_ellipse(
    alpha: &mut [u8],
    width: usize,
    height: usize,
    left: usize,
    right: usize,
    up: usize,
    down: usize,
) {
    if width == 0 || height == 0 || alpha.len() != width * height {
        return;
    }
    if left == 0 && right == 0 && up == 0 && down == 0 {
        return;
    }

    // Only the ITERATION range is clamped, never the semi-axes: `ry` shapes the ellipse and
    // must keep its requested value. Offsets past the image edge would all read the same
    // clamped edge row through a narrower window than the last in-bounds offset does, so
    // dropping them leaves the maximum unchanged.
    let dy_down_max = down.min(height - 1);
    let dy_up_max = up.min(height - 1);
    let window_capacity = left.min(width - 1) + right.min(width - 1) + 2;

    let source = alpha.to_vec();
    alpha
        .par_chunks_mut(width)
        .enumerate()
        .for_each(|(y, out_row)| {
            let mut window = VecDeque::with_capacity(window_capacity);
            let mut scratch = vec![0u8; width];
            out_row.fill(0);
            for (dy_abs, downwards) in (0..=dy_down_max)
                .map(|dy| (dy, true))
                .chain((1..=dy_up_max).map(|dy| (dy, false)))
            {
                let semi_axis_y = if downwards { down } else { up };
                // Degenerate semi-axis: only the `dy == 0` axis line belongs to the element.
                if semi_axis_y == 0 && dy_abs != 0 {
                    continue;
                }
                // `.min(width - 1)` is what actually bounds the window, so a semi-axis larger
                // than the image degenerates to a full row.
                let half_left = ellipse_row_half_width(left, semi_axis_y, dy_abs).min(width - 1);
                let half_right = ellipse_row_half_width(right, semi_axis_y, dy_abs).min(width - 1);

                let source_y = if downwards {
                    y.saturating_sub(dy_abs)
                } else {
                    y.saturating_add(dy_abs).min(height - 1)
                };
                let row_start = source_y * width;
                sliding_max_row(
                    &source[row_start..row_start + width],
                    scratch.as_mut_slice(),
                    half_right,
                    half_left,
                    &mut window,
                );
                for (out_px, &value) in out_row.iter_mut().zip(scratch.iter()) {
                    *out_px = (*out_px).max(value);
                }
            }
        });
}

/// Half-width of the ellipse row at vertical offset `dy`, in px.
///
/// Returns the largest integer `d >= 0` satisfying `(d / semi_x)^2 + (dy / semi_y)^2 <= 1`,
/// i.e. `floor(semi_x * sqrt(semi_y^2 - dy^2) / semi_y)`. It is evaluated in exact integer
/// arithmetic (`isqrt` over `u128`) rather than in floating point, because `floor` of a float
/// product drops the lattice points that sit EXACTLY on the ellipse: every Pythagorean triple
/// (`semi = 10, dy = 8, d = 6`, `semi = 5, dy = 4, d = 3`, ...) rounds to just below the
/// integer and loses a pixel, denting the outline at the affected rows.
///
/// A zero `semi_x` returns `0` (the element collapses onto the vertical axis) and a zero
/// `semi_y` degenerates to the horizontal axis line, so it returns `semi_x` at `dy == 0` and
/// `0` elsewhere. `dy > semi_y` is outside the element and returns `0`.
///
/// The `u128` products cannot overflow: both semi-axes originate from `u32` extents, and
/// `(2^32 - 1)^4 < 2^128`. The widening `usize -> u128` casts are lossless on every supported
/// target (no `From<usize> for u128` exists in `std`).
fn ellipse_row_half_width(semi_x: usize, semi_y: usize, dy: usize) -> usize {
    if semi_x == 0 {
        return 0;
    }
    if semi_y == 0 {
        return if dy == 0 { semi_x } else { 0 };
    }
    if dy >= semi_y {
        return 0;
    }
    let semi_x_sq = (semi_x as u128) * (semi_x as u128);
    let semi_y_sq = (semi_y as u128) * (semi_y as u128);
    let dy_sq = (dy as u128) * (dy as u128);
    // d * semi_y <= sqrt(semi_x^2 * (semi_y^2 - dy^2)) <=> d^2 * semi_y^2 <= semi_x^2 * (...),
    // and both sides are integers, so flooring the integer square root is exact.
    let bound = (semi_x_sq * (semi_y_sq - dy_sq)).isqrt() / (semi_y as u128);
    // `bound <= semi_x <= usize::MAX`, so the conversion cannot fail; `unwrap_or` is
    // unreachable defensive code, not error swallowing.
    usize::try_from(bound).unwrap_or(semi_x)
}

/// Writes the sliding-window maximum of `src` into `dst`: `dst[x] = max(src[x - back ..= x + forward])`.
///
/// Indices outside the row are dropped, which equals clamp-to-edge for a maximum. `window` is
/// caller-owned scratch (cleared on entry) holding source indices whose values are strictly
/// decreasing, so each element is pushed and popped at most once and the row costs `O(len)`
/// no matter how wide the window is. Only the first `min(src.len(), dst.len())` slots are
/// written; a zero-length row is a no-op.
fn sliding_max_row(
    src: &[u8],
    dst: &mut [u8],
    back: usize,
    forward: usize,
    window: &mut VecDeque<usize>,
) {
    window.clear();
    let len = src.len().min(dst.len());
    if len == 0 {
        return;
    }
    let mut next = 0usize;
    for x in 0..len {
        let end = x.saturating_add(forward).min(len - 1);
        while next <= end {
            let value = src[next];
            // Anything not larger than the incoming value can never be a future maximum.
            while window.back().is_some_and(|&idx| src[idx] <= value) {
                window.pop_back();
            }
            window.push_back(next);
            next += 1;
        }
        let start = x.saturating_sub(back);
        while window.front().is_some_and(|&idx| idx < start) {
            window.pop_front();
        }
        // The window always contains `x` itself (`start <= x <= end`), so the front exists;
        // `src[x]` is a correct lower bound and only defensive.
        dst[x] = window.front().map_or(src[x], |&idx| src[idx]);
    }
}

/// Transposes a single-channel `width * height` buffer into `dst` (`height * width`).
///
/// `dst[x * height + y] = src[y * width + x]`. Output rows are independent and parallelized;
/// a length mismatch on either buffer is a no-op.
fn transpose_u8(src: &[u8], dst: &mut [u8], width: usize, height: usize) {
    if src.len() != width * height || dst.len() != src.len() || width == 0 || height == 0 {
        return;
    }
    dst.par_chunks_mut(height).enumerate().for_each(|(x, column)| {
        for (y, out_px) in column.iter_mut().enumerate() {
            *out_px = src[y * width + x];
        }
    });
}

pub(crate) fn sample_rgba_premultiplied_bilinear(
    src: &[u8],
    width: usize,
    height: usize,
    x: f32,
    y: f32,
) -> (f32, f32, f32, f32) {
    if width == 0 || height == 0 {
        return (0.0, 0.0, 0.0, 0.0);
    }

    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let tx = x - x0 as f32;
    let ty = y - y0 as f32;

    let mut accum_r = 0.0f32;
    let mut accum_g = 0.0f32;
    let mut accum_b = 0.0f32;
    let mut accum_a = 0.0f32;

    let bilinear_points = [
        (x0, y0, (1.0 - tx) * (1.0 - ty)),
        (x0 + 1, y0, tx * (1.0 - ty)),
        (x0, y0 + 1, (1.0 - tx) * ty),
        (x0 + 1, y0 + 1, tx * ty),
    ];
    for (sample_x, sample_y, weight) in bilinear_points {
        if weight <= f32::EPSILON
            || sample_x < 0
            || sample_y < 0
            || sample_x >= width as i32
            || sample_y >= height as i32
        {
            continue;
        }
        let idx = (sample_y as usize * width + sample_x as usize) * 4;
        let alpha = src[idx + 3] as f32 / 255.0;
        if alpha <= f32::EPSILON {
            continue;
        }
        accum_r += (src[idx] as f32 / 255.0) * alpha * weight;
        accum_g += (src[idx + 1] as f32 / 255.0) * alpha * weight;
        accum_b += (src[idx + 2] as f32 / 255.0) * alpha * weight;
        accum_a += alpha * weight;
    }

    (accum_r, accum_g, accum_b, accum_a)
}

/// Composite `src` over `dst` with its top-left at `offset` (`[x, y]` in `dst`
/// px), scaling every source alpha by `opacity` (clamped to `0..=1`); pixels
/// outside `dst` are clipped. A zero opacity or an empty image is a no-op.
pub(crate) fn draw_image_with_opacity(
    dst: &mut RgbaCanvasView<'_>,
    src: RgbaView<'_>,
    offset: [i32; 2],
    opacity: f32,
) {
    let (dst_width, dst_height) = (dst.width, dst.height);
    let RgbaView {
        rgba: src,
        width: src_width,
        height: src_height,
    } = src;
    let [offset_x, offset_y] = offset;
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity <= f32::EPSILON
        || dst_width == 0
        || dst_height == 0
        || src_width == 0
        || src_height == 0
    {
        return;
    }

    for sy in 0..src_height {
        let dy = offset_y + sy as i32;
        if dy < 0 || dy >= dst_height as i32 {
            continue;
        }
        for sx in 0..src_width {
            let dx = offset_x + sx as i32;
            if dx < 0 || dx >= dst_width as i32 {
                continue;
            }

            let src_idx = (sy * src_width + sx) * 4;
            let src_a = src[src_idx + 3];
            if src_a == 0 {
                continue;
            }
            let out_a = ((src_a as f32) * opacity).round().clamp(0.0, 255.0) as u8;
            if out_a == 0 {
                continue;
            }

            let dst_idx = (dy as usize * dst_width + dx as usize) * 4;
            blend_pixel_over(
                &mut dst.rgba[dst_idx..dst_idx + 4],
                src[src_idx],
                src[src_idx + 1],
                src[src_idx + 2],
                out_a,
            );
        }
    }
}

/// Non-seed / unreachable sentinel of the EDT; the one owner is `ms_raster::EDT_COST_INF`.
pub(crate) use ms_raster::EDT_COST_INF;

/// Squared distance (px²) to the nearest covered (`mask[i] > 0`) pixel; unreachable pixels keep
/// `EDT_COST_INF`.
///
/// Thin adapter over `ms_raster::squared_distance_to_mask` (the one EDT owner). It keeps this
/// module's guard style for the effects: an invalid shape (a length mismatch, or a dimension
/// above `ms_raster::EDT_MAX_DIMENSION`) does not fail the render but yields an
/// all-`EDT_COST_INF` buffer of the expected size, or an empty buffer when `width * height`
/// overflows. Effect callers always pass a `width * height` mask, so the fallback is a guard,
/// not a path a render takes.
pub(crate) fn euclidean_distance_transform_to_mask(
    mask: &[u8],
    width: usize,
    height: usize,
) -> Vec<f32> {
    ms_raster::squared_distance_to_mask(mask, width, height)
        .unwrap_or_else(|_| unreachable_distance_field(width, height))
}

/// Squared distance (px²) to the nearest seed of a squared-distance cost field, biased by the
/// seed's own cost (`min_p (dx*dx + dy*dy + costs[p])`); a valid seed cost lies in
/// `[0.0, EDT_COST_INF)`, anything else is a non-seed.
///
/// Thin adapter over `ms_raster::squared_distance_with_costs` (the one EDT owner, which documents
/// the full contract) with the same invalid-shape fallback as
/// `euclidean_distance_transform_to_mask`.
pub(crate) fn euclidean_distance_transform_with_costs(
    costs: &[f32],
    width: usize,
    height: usize,
) -> Vec<f32> {
    ms_raster::squared_distance_with_costs(costs, width, height)
        .unwrap_or_else(|_| unreachable_distance_field(width, height))
}

/// The invalid-shape fallback of the EDT adapters: all `EDT_COST_INF` at the expected size, or
/// empty when the size itself overflows `usize`.
fn unreachable_distance_field(width: usize, height: usize) -> Vec<f32> {
    width
        .checked_mul(height)
        .map_or_else(Vec::new, |len| vec![EDT_COST_INF; len])
}

pub(crate) fn average_opaque_rgba(rgba: &[u8]) -> [u8; 4] {
    let mut sum_r = 0.0f32;
    let mut sum_g = 0.0f32;
    let mut sum_b = 0.0f32;
    let mut sum_a = 0.0f32;
    let mut covered = 0.0f32;

    for chunk in rgba.as_chunks::<4>().0 {
        let alpha = chunk[3] as f32 / 255.0;
        if alpha <= f32::EPSILON {
            continue;
        }
        sum_r += chunk[0] as f32 * alpha;
        sum_g += chunk[1] as f32 * alpha;
        sum_b += chunk[2] as f32 * alpha;
        sum_a += chunk[3] as f32;
        covered += alpha;
    }

    if covered <= f32::EPSILON {
        return [0, 0, 0, 255];
    }

    [
        (sum_r / covered).round().clamp(0.0, 255.0) as u8,
        (sum_g / covered).round().clamp(0.0, 255.0) as u8,
        (sum_b / covered).round().clamp(0.0, 255.0) as u8,
        (sum_a / covered).round().clamp(0.0, 255.0) as u8,
    ]
}

/// Peak alpha of an unmultiplied RGBA buffer: the maximum alpha byte over every pixel.
///
/// Post-effects only ever see a finished RGBA buffer, whose alpha already mixes two different
/// quantities: the antialiasing COVERAGE of the glyph contour and the OPACITY baked in from the
/// text color (`raster::sample_swash_pixel` multiplies the glyph mask by the tint alpha). A body
/// pixel of 50 %-transparent text and a rim pixel of opaque text are indistinguishable there.
/// The peak is the estimate that separates them again: `src_a / peak_a` is the coverage the
/// pixel would have had if the source had been fully opaque.
///
/// Returns `0` for an empty or fully transparent buffer; a caller must treat that as "no coverage
/// information at all" instead of dividing by it.
///
/// Approximation, stated rather than hidden: the peak is one global number, so it is only exact
/// when the whole source shares a single opacity. Text mixing spans of DIFFERENT alpha normalizes
/// against its most opaque span, and the more transparent spans keep their old behavior; a buffer
/// that already contains opaque pixels from an earlier effect in the chain pins the peak at 255
/// and disables the correction entirely.
#[must_use]
pub(crate) fn source_peak_alpha(rgba: &[u8]) -> u8 {
    rgba.as_chunks::<4>().0.iter()
        .map(|pixel| pixel[3])
        .max()
        .unwrap_or(0)
}

/// Alpha an under-layer must carry so that compositing the source over it reaches
/// `desired_total_a` as the final alpha.
///
/// Straight-alpha source-over yields `total = source_a + under * (1 - source_a / 255)`; this is
/// that relation solved for `under`. `desired_total_a` is an alpha in `[0, 255]` and is taken as
/// `f32` so a caller does not have to round it to a byte first. Returns `0` when the source
/// already reaches the requested alpha on its own, and when the source is fully opaque and no
/// under-layer can be seen at all. The result is rounded UP, so the composite never falls short
/// of the request.
///
/// This is the ONE sanctioned way to put a layer under a partially transparent source: the layer
/// keeps being composited by the ordinary straight-alpha source-over, so the source coverage is
/// still applied exactly once and no notch appears on an antialiased rim.
#[must_use]
pub(crate) fn required_under_alpha_for_total_alpha(desired_total_a: f32, source_a: u8) -> u8 {
    if desired_total_a <= source_a as f32 || source_a == u8::MAX {
        return 0;
    }

    let source_cov = source_a as f32 / 255.0;
    let uncovered = 1.0 - source_cov;
    if uncovered <= f32::EPSILON {
        return 0;
    }

    let desired_cov = desired_total_a / 255.0;
    let needed_cov = ((desired_cov - source_cov) / uncovered).clamp(0.0, 1.0);
    (needed_cov * 255.0).ceil().clamp(0.0, 255.0) as u8
}

/// Gain applied to an under-layer's alpha so that the layer is hidden by the source's COVERAGE
/// instead of by its raw alpha.
///
/// `peak_a` comes from [`source_peak_alpha`], and coverage is `source_a / peak_a`. The returned
/// gain is `(1 - coverage) / (1 - source_a / 255)`: exactly the factor that turns the
/// straight-alpha source-over total `source_a + layer * (1 - source_a / 255)` into
/// `source_a + layer * (1 - coverage)`. It is therefore the same inversion as
/// [`required_under_alpha_for_total_alpha`], expressed as a multiplier instead of a desired total.
/// That form is what keeps the opaque case bit-exact: at `peak_a == 255` the numerator and the
/// denominator are the same `f32` expression, the gain is exactly `1.0`, and multiplying a layer
/// alpha by `1.0` changes none of its bits — going through the `u8` inversion instead would run
/// the layer through a `ceil` and could shift it by one alpha level.
///
/// The gain is in `[0, 1]` (a smaller peak means more of the pixel is covered by the source, not
/// less). It is `0` where the source is fully opaque, and `0` where the pixel sits at peak
/// opacity — there the source covers the pixel completely, however transparent it is, so nothing
/// behind it may show through.
#[must_use]
pub(crate) fn under_layer_coverage_gain(source_a: u8, peak_a: u8) -> f32 {
    if source_a == 0 {
        // No source here: the layer is unobstructed, and this is also the only input that could
        // make the ratio below a 0/0 NaN (it is the only case with peak_a == 0).
        return 1.0;
    }
    let uncovered = 1.0 - source_a as f32 / 255.0;
    if uncovered <= f32::EPSILON {
        return 0.0;
    }
    let coverage = source_a as f32 / peak_a as f32;
    ((1.0 - coverage) / uncovered).clamp(0.0, 1.0)
}

/// Deterministic value noise in `[-1, 1]`, bilinearly interpolated over an integer lattice.
///
/// `x`/`y` are pixel coordinates; `scale_px` is the lattice cell size in pixels (clamped to a
/// small positive floor). At `scale_px == 1.0` the sample coordinates land exactly on lattice
/// nodes (fractional part `0`), so the result collapses to the per-pixel hash
/// [`hash_noise_signed`]; larger scales blend neighboring nodes into smooth grain. Seed-stable:
/// identical `(seed, x, y, scale_px)` always yields the same value. Shared by `dry_media` grain
/// and `interference` static so both use one tested noise implementation.
pub(crate) fn value_noise_signed(seed: u64, x: f32, y: f32, scale_px: f32) -> f32 {
    let scale_px = scale_px.max(0.001);
    let sample_x = x / scale_px;
    let sample_y = y / scale_px;
    let x0 = sample_x.floor();
    let y0 = sample_y.floor();
    let tx = smoothstep01(sample_x - x0);
    let ty = smoothstep01(sample_y - y0);
    let ix = x0 as i32;
    let iy = y0 as i32;
    let v00 = hash_noise_signed(seed, ix, iy);
    let v10 = hash_noise_signed(seed, ix.saturating_add(1), iy);
    let v01 = hash_noise_signed(seed, ix, iy.saturating_add(1));
    let v11 = hash_noise_signed(seed, ix.saturating_add(1), iy.saturating_add(1));
    let top = lerp_f32(v00, v10, tx);
    let bottom = lerp_f32(v01, v11, tx);
    lerp_f32(top, bottom, ty)
}

/// Deterministic per-lattice-node hash mapped to `[-1, 1)`.
///
/// A splitmix64-style avalanche of `(seed, x, y)`; the top 24 bits form the unit mantissa, so
/// the result is a stable pseudo-random value with no spatial correlation between adjacent
/// nodes. Used directly for per-pixel / per-band / per-row decorrelated decisions and as the
/// lattice sampler for [`value_noise_signed`]. Decorrelate independent features by adding
/// distinct odd constants to `seed`.
pub(crate) fn hash_noise_signed(seed: u64, x: i32, y: i32) -> f32 {
    let mut value = seed
        .wrapping_add(i32_to_u64_wrapping(x).wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .wrapping_add(i32_to_u64_wrapping(y).wrapping_mul(0xBF58_476D_1CE4_E5B9));
    value ^= value >> 30;
    value = value.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^= value >> 31;
    let unit = ((value >> 40) as f32) / ((1u64 << 24) as f32);
    unit * 2.0 - 1.0
}

/// Linear interpolation `a + (b - a) * t`.
pub(crate) fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Reinterprets an `i32` as a `u64` via sign-extension, for mixing signed coordinates into the
/// hash without a value-changing numeric cast.
pub(crate) fn i32_to_u64_wrapping(value: i32) -> u64 {
    u64::from_ne_bytes(i64::from(value).to_ne_bytes())
}

/// Smoothstep on `[0, 1]`: `3x^2 - 2x^3`, with the input clamped to the unit interval.
pub(crate) fn smoothstep01(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// FNV-1a 64 digest of a raw RGBA buffer, used by the frozen-output goldens.
///
/// Those goldens pin "this effect renders EXACTLY as it did before" for sources that must not be
/// affected by a change; a digest keeps the expectation to one number instead of a multi-kilobyte
/// byte literal. A failure means the rendered bytes moved, which for a frozen golden is a visual
/// change to every already-saved project and has to be deliberate.
#[cfg(test)]
#[must_use]
pub(crate) fn rgba_digest(rgba: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in rgba {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
#[must_use]
pub(crate) fn image_has_alpha_on_edge(image: &RenderedTextImage, inset_px: u32) -> bool {
    let width = image.width as usize;
    let height = image.height as usize;
    if width == 0 || height == 0 {
        return false;
    }
    let inset = inset_px
        .min(image.width.saturating_sub(1))
        .min(image.height.saturating_sub(1));
    let inset = inset as usize;

    for x in inset..(width - inset) {
        if image.rgba[(inset * width + x) * 4 + 3] > 0 {
            return true;
        }
        if image.rgba[((height - 1 - inset) * width + x) * 4 + 3] > 0 {
            return true;
        }
    }

    for y in inset..(height - inset) {
        if image.rgba[(y * width + inset) * 4 + 3] > 0 {
            return true;
        }
        if image.rgba[(y * width + (width - 1 - inset)) * 4 + 3] > 0 {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::{
        EDT_COST_INF, blend_full_image_over, dilate_alpha_ellipse, dilate_alpha_max_filter3,
        dilate_alpha_rect, euclidean_distance_transform_with_costs, gaussian_blur_alpha_in_place,
        gaussian_blur_rgba_in_place, image_has_alpha_on_edge, required_under_alpha_for_total_alpha,
        sample_rgba_premultiplied_bilinear, source_peak_alpha, under_layer_coverage_gain,
    };
    use crate::raster::blend_pixel_over;
    use crate::types::RenderedTextImage;

    /// Verbatim sequential reference of `blend_full_image_over` for exact-equality tests.
    fn blend_full_image_over_seq(dst: &mut [u8], src: &[u8]) {
        let pixel_count = (dst.len() / 4).min(src.len() / 4);
        for idx in 0..pixel_count {
            let base = idx * 4;
            let src_a = src[base + 3];
            if src_a == 0 {
                continue;
            }
            blend_pixel_over(
                &mut dst[base..base + 4],
                src[base],
                src[base + 1],
                src[base + 2],
                src_a,
            );
        }
    }

    /// Verbatim sequential reference of the 3x3 max dilation for exact-equality tests.
    fn dilate_alpha_max_filter3_seq(
        alpha: &mut [u8],
        width: usize,
        height: usize,
        iterations: usize,
    ) {
        if iterations == 0 || width == 0 || height == 0 || alpha.len() != width * height {
            return;
        }
        let mut tmp = vec![0u8; alpha.len()];
        for _ in 0..iterations {
            for y in 0..height {
                let y0 = y.saturating_sub(1);
                let y1 = (y + 1).min(height - 1);
                for x in 0..width {
                    let x0 = x.saturating_sub(1);
                    let x1 = (x + 1).min(width - 1);
                    let mut max_a = 0u8;
                    for ny in y0..=y1 {
                        let row = ny * width;
                        for nx in x0..=x1 {
                            max_a = max_a.max(alpha[row + nx]);
                        }
                    }
                    tmp[y * width + x] = max_a;
                }
            }
            alpha.copy_from_slice(tmp.as_slice());
        }
    }

    fn deterministic_rgba(width: usize, height: usize) -> Vec<u8> {
        let mut data = vec![0u8; width * height * 4];
        for (idx, byte) in data.iter_mut().enumerate() {
            // Cheap deterministic pseudo-pattern that exercises all channels and edges.
            *byte = ((idx.wrapping_mul(73).wrapping_add(idx / 7).wrapping_add(11)) % 256) as u8;
        }
        data
    }

    #[test]
    fn blend_full_image_over_matches_sequential() {
        let width = 17;
        let height = 13;
        let src = deterministic_rgba(width, height);
        let base = deterministic_rgba(width, height);

        let mut parallel = base.clone();
        let mut sequential = base;
        blend_full_image_over(&mut parallel, src.as_slice());
        blend_full_image_over_seq(&mut sequential, src.as_slice());

        assert_eq!(parallel, sequential);
    }

    #[test]
    fn dilate_alpha_max_filter3_matches_sequential() {
        let width = 19;
        let height = 11;
        let mut alpha: Vec<u8> = (0..width * height)
            .map(|idx| ((idx * 37 + idx / 5) % 256) as u8)
            .collect();
        let mut sequential = alpha.clone();

        dilate_alpha_max_filter3(&mut alpha, width, height, 3);
        dilate_alpha_max_filter3_seq(&mut sequential, width, height, 3);

        assert_eq!(alpha, sequential);
    }

    /// Builds an RGBA test image that stresses blur kernel truncation and edge handling:
    /// a smoothly varying base with per-pixel alpha variation PLUS a crisp 0->255 alpha step
    /// (a fully-opaque rectangle on a transparent background). The hard alpha edge exercises
    /// the high-frequency response of the kernel, where divergence from image is largest.
    fn alpha_edge_rgba(width: usize, height: usize) -> Vec<u8> {
        let mut data = vec![0u8; width * height * 4];
        let rx0 = width / 4;
        let rx1 = width - width / 4;
        let ry0 = height / 4;
        let ry1 = height - height / 4;
        for y in 0..height {
            for x in 0..width {
                let idx = (y * width + x) * 4;
                // Smoothly varying colour so every channel carries signal across the kernel.
                data[idx] = ((x * 7 + y * 3) % 256) as u8;
                data[idx + 1] = ((x * 3 + y * 11) % 256) as u8;
                data[idx + 2] = ((x * 13 + y * 5) % 256) as u8;
                // Hard 0 -> 255 alpha step: filled opaque rect on transparent background.
                let opaque = x >= rx0 && x < rx1 && y >= ry0 && y < ry1;
                data[idx + 3] = if opaque { 255 } else { 0 };
            }
        }
        data
    }

    /// Production sigma range the separable blur must match image within tolerance, covering
    /// stroke smoothing (~0.35) up to large blur radii.
    const BLUR_TEST_SIGMAS: [f32; 7] = [0.35, 0.5, 1.0, 1.5, 2.4, 4.0, 8.0];

    /// Max per-channel difference of the separable RGBA blur vs `image::imageops::blur`
    /// at `sigma` on `rgba` of size `width`x`height`.
    fn rgba_blur_max_diff(rgba: &[u8], width: u32, height: u32, sigma: f32) -> u8 {
        use image::RgbaImage;
        let reference = {
            let src = RgbaImage::from_raw(width, height, rgba.to_vec())
                .expect("RGBA buffer has width*height*4 length");
            image::imageops::blur(&src, sigma).into_raw()
        };
        let mut separable = rgba.to_vec();
        gaussian_blur_rgba_in_place(&mut separable, width, height, sigma);
        assert_eq!(separable.len(), reference.len());
        separable
            .iter()
            .zip(reference.iter())
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0)
    }

    /// Golden test for the separable blur (Task 1): asserts the separable RGBA blur stays
    /// within 2/255 of `image::imageops::blur` across the FULL production sigma range on an
    /// image with both alpha variation AND a hard 0->255 alpha edge. Measured max: 0/255.
    #[test]
    fn separable_blur_matches_image_blur_within_tolerance() {
        let width = 48u32;
        let height = 32u32;
        // Two images: a dense pseudo-random one and one with a crisp alpha step / filled rect.
        let images = [
            deterministic_rgba(width as usize, height as usize),
            alpha_edge_rgba(width as usize, height as usize),
        ];

        for rgba in &images {
            for &sigma in &BLUR_TEST_SIGMAS {
                let max_diff = rgba_blur_max_diff(rgba, width, height, sigma);
                assert!(
                    max_diff <= 2,
                    "separable RGBA blur diverged from image::imageops::blur at \
                     sigma={sigma}: max per-channel diff = {max_diff}"
                );
            }
        }
    }

    /// Golden test for the alpha-only blur path (`gaussian_blur_alpha_in_place`): asserts it
    /// matches a single-channel `image::imageops::blur` (Luma8) within 2/255 across the full
    /// sigma range on a buffer with a hard 0->255 alpha step.
    #[test]
    fn separable_alpha_blur_matches_image_blur_within_tolerance() {
        use image::GrayImage;

        let width = 48u32;
        let height = 32u32;
        // Single-channel alpha plane with a crisp 0->255 step (opaque rect on empty bg).
        let mut alpha = vec![0u8; width as usize * height as usize];
        let rx0 = width as usize / 4;
        let rx1 = width as usize - width as usize / 4;
        let ry0 = height as usize / 4;
        let ry1 = height as usize - height as usize / 4;
        for y in 0..height as usize {
            for x in 0..width as usize {
                let opaque = x >= rx0 && x < rx1 && y >= ry0 && y < ry1;
                alpha[y * width as usize + x] = if opaque { 255 } else { 0 };
            }
        }

        for &sigma in &BLUR_TEST_SIGMAS {
            let reference = {
                let src = GrayImage::from_raw(width, height, alpha.clone())
                    .expect("alpha buffer has width*height length");
                image::imageops::blur(&src, sigma).into_raw()
            };
            let mut separable = alpha.clone();
            gaussian_blur_alpha_in_place(&mut separable, width, height, sigma);
            assert_eq!(separable.len(), reference.len());
            let max_diff = separable
                .iter()
                .zip(reference.iter())
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(0);
            assert!(
                max_diff <= 2,
                "separable alpha blur diverged from image::imageops::blur at \
                 sigma={sigma}: max per-channel diff = {max_diff}"
            );
        }
    }

    #[test]
    fn separable_blur_alpha_keeps_length_and_is_finite() {
        let width = 24u32;
        let height = 16u32;
        let mut alpha: Vec<u8> = (0..(width * height))
            .map(|idx| ((idx * 13) % 256) as u8)
            .collect();
        let original_len = alpha.len();

        gaussian_blur_alpha_in_place(&mut alpha, width, height, 1.7);

        assert_eq!(alpha.len(), original_len);
    }

    #[test]
    fn image_has_alpha_on_edge_detects_bottom_touch() {
        let mut image = RenderedTextImage {
            width: 5,
            height: 5,
            rgba: vec![0; 5 * 5 * 4],
            warnings: Vec::new(),
            content_origin_x: 0,
            content_origin_y: 0,
            extra: crate::types::RenderedTextExtraInfo::default(),
            font_fallbacks: crate::types::FontFallbackReport::default(),
            warp_anchor: None,
            layout_origin: None,
        };
        image.rgba[((4 * 5) + 2) * 4 + 3] = 255;

        assert!(image_has_alpha_on_edge(&image, 0));
    }

    #[test]
    fn image_has_alpha_on_edge_respects_inset() {
        let mut image = RenderedTextImage {
            width: 5,
            height: 5,
            rgba: vec![0; 5 * 5 * 4],
            warnings: Vec::new(),
            content_origin_x: 0,
            content_origin_y: 0,
            extra: crate::types::RenderedTextExtraInfo::default(),
            font_fallbacks: crate::types::FontFallbackReport::default(),
            warp_anchor: None,
            layout_origin: None,
        };
        image.rgba[(5 + 2) * 4 + 3] = 255;

        assert!(!image_has_alpha_on_edge(&image, 0));
        assert!(image_has_alpha_on_edge(&image, 1));
    }

    /// FNV-1a 64 over the little-endian bit patterns of an `f32` buffer, length included,
    /// so two buffers digest equal only when they are bit-identical (NaN payloads and `-0.0`
    /// included) for all practical purposes.
    fn f32_bits_digest(values: &[f32]) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let len_bytes = u64::try_from(values.len()).unwrap_or(u64::MAX).to_le_bytes();
        for byte in len_bytes.into_iter().chain(values.iter().flat_map(|v| v.to_bits().to_le_bytes())) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    /// Characterization of the EDT pinned bit for bit against the pre-move implementation
    /// (the in-module Felzenszwalb copy, before it moved to `ms_raster::distance`): a random
    /// mask, a border-touching mask, an empty mask, a sub-pixel cost field and the two
    /// invalid-shape fallbacks. Any arithmetic change shows up as a digest mismatch.
    #[test]
    fn edt_characterization_is_bit_exact() {
        use super::euclidean_distance_transform_to_mask;

        // Random mask, ~1/4 covered.
        let (rw, rh) = (23usize, 17usize);
        let random_mask: Vec<u8> = pseudo_random_alpha(rw, rh, 0x5eed_0001)
            .into_iter()
            .map(|a| u8::from(a < 64))
            .collect();
        let random = euclidean_distance_transform_to_mask(&random_mask, rw, rh);
        assert_eq!(random.len(), rw * rh);

        // Border-touching mask: the four corners, a full left column and a bottom-row run.
        let (bw, bh) = (19usize, 11usize);
        let mut border_mask = vec![0u8; bw * bh];
        for y in 0..bh {
            border_mask[y * bw] = 1;
        }
        border_mask[bw - 1] = 1;
        border_mask[(bh - 1) * bw + bw - 1] = 1;
        for x in 5..9 {
            border_mask[(bh - 1) * bw + x] = 1;
        }
        let border = euclidean_distance_transform_to_mask(&border_mask, bw, bh);

        // Empty mask: every pixel unreachable.
        let empty = euclidean_distance_transform_to_mask(&[0u8; 13 * 7], 13, 7);
        assert!(empty.iter().all(|&v| v.to_bits() == EDT_COST_INF.to_bits()));

        // Sub-pixel cost field with invalid entries mixed in.
        let (cw, ch) = (16usize, 9usize);
        let mut costs = vec![EDT_COST_INF; cw * ch];
        costs[0] = 0.0;
        costs[2 * cw + 7] = 0.25;
        costs[4 * cw + 3] = 0.16;
        costs[5 * cw + 12] = 0.49;
        costs[8 * cw + 15] = 0.09;
        costs[3 * cw + 10] = f32::NAN;
        costs[6 * cw + 1] = -2.0;
        costs[7 * cw + 8] = 0.333;
        let sub_pixel = euclidean_distance_transform_with_costs(&costs, cw, ch);

        // Invalid shapes: mismatched length keeps the expected size at INF, overflow is empty.
        let mismatched = euclidean_distance_transform_with_costs(&[0.0f32; 5], 3, 3);
        assert_eq!(mismatched.len(), 9);
        assert!(mismatched.iter().all(|&v| v.to_bits() == EDT_COST_INF.to_bits()));
        assert!(euclidean_distance_transform_with_costs(&[], usize::MAX, 2).is_empty());
        assert!(euclidean_distance_transform_to_mask(&[], usize::MAX, 2).is_empty());

        let digests = [
            f32_bits_digest(&random),
            f32_bits_digest(&border),
            f32_bits_digest(&empty),
            f32_bits_digest(&sub_pixel),
        ];
        assert_eq!(digests, PINNED_EDT_DIGESTS, "EDT output bits changed: {digests:#x?}");
    }

    /// Digests of `edt_characterization_is_bit_exact`, recorded from the pre-move code.
    const PINNED_EDT_DIGESTS: [u64; 4] = [0x6e77_32e4_fc69_31ed, 0xffda_6e7b_e3b3_86c0, 0x0d23_d3a3_90ac_65a9, 0x397e_db1e_8a9b_6a46];

    /// Deterministic pseudo-random alpha image (splitmix-style LCG, no external RNG).
    fn pseudo_random_alpha(width: usize, height: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        (0..width * height)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                u8::try_from((state >> 33) & 0xFF).unwrap_or(0)
            })
            .collect()
    }

    /// A single opaque dot on an otherwise empty canvas.
    fn dot_image(width: usize, height: usize, x: usize, y: usize) -> Vec<u8> {
        let mut alpha = vec![0u8; width * height];
        alpha[y * width + x] = 255;
        alpha
    }

    /// The symmetric rectangle dilation must reproduce the legacy iterated 3x3 max filter
    /// byte for byte — this is what proves the persisted square soft-glow is preserved.
    #[test]
    fn dilate_rect_symmetric_matches_max_filter3() {
        let width = 23usize;
        let height = 17usize;
        let base = pseudo_random_alpha(width, height, 0x5EED_1234);

        for n in 0..=6usize {
            let mut rect = base.clone();
            let mut legacy = base.clone();
            dilate_alpha_rect(rect.as_mut_slice(), width, height, n, n, n, n);
            dilate_alpha_max_filter3(legacy.as_mut_slice(), width, height, n);
            assert_eq!(rect, legacy, "rect dilation differs from max-filter3 at n = {n}");
        }
    }

    /// An asymmetric rectangle must grow exactly the requested sides and nothing else.
    #[test]
    fn dilate_rect_grows_only_requested_sides() {
        let (width, height) = (15usize, 13usize);
        let (cx, cy) = (7usize, 6usize);
        let mut alpha = dot_image(width, height, cx, cy);
        dilate_alpha_rect(alpha.as_mut_slice(), width, height, 0, 3, 2, 0);

        for y in 0..height {
            for x in 0..width {
                let grown_right = x >= cx && x <= cx + 3;
                let grown_up = y + 2 >= cy && y <= cy;
                let expected = if grown_right && grown_up { 255 } else { 0 };
                assert_eq!(
                    alpha[y * width + x],
                    expected,
                    "pixel ({x},{y}) after right=3 / up=2 dilation"
                );
            }
        }
    }

    /// The ellipse element must match its analytic definition exactly (verified by dilating a
    /// single dot, where the output IS the element) and stay inside the rectangle of the same
    /// extents while still reaching all four axis extremes.
    #[test]
    fn dilate_ellipse_matches_quadrant_definition_and_fits_in_rect() {
        let (width, height) = (41usize, 33usize);
        let (cx, cy) = (20usize, 16usize);
        let (left, right, up, down) = (5usize, 8usize, 3usize, 6usize);

        let mut ellipse = dot_image(width, height, cx, cy);
        dilate_alpha_ellipse(ellipse.as_mut_slice(), width, height, left, right, up, down);
        let mut rect = dot_image(width, height, cx, cy);
        dilate_alpha_rect(rect.as_mut_slice(), width, height, left, right, up, down);

        for y in 0..height {
            for x in 0..width {
                // The predicate is evaluated in exact integer arithmetic, matching the
                // implementation's contract: `(dx/rx)^2 + (dy/ry)^2 <= 1` rewritten as
                // `dx^2 * ry^2 + dy^2 * rx^2 <= rx^2 * ry^2`. A float form would disagree on
                // the lattice points that lie exactly on the ellipse.
                let dx = x as i128 - cx as i128;
                let dy = y as i128 - cy as i128;
                let semi_x = if dx >= 0 { right } else { left } as i128;
                let semi_y = if dy >= 0 { down } else { up } as i128;
                let inside = if semi_x == 0 && semi_y == 0 {
                    dx == 0 && dy == 0
                } else if semi_x == 0 {
                    dx == 0 && dy * dy <= semi_y * semi_y
                } else if semi_y == 0 {
                    dy == 0 && dx * dx <= semi_x * semi_x
                } else {
                    dx * dx * semi_y * semi_y + dy * dy * semi_x * semi_x
                        <= semi_x * semi_x * semi_y * semi_y
                };
                let expected = if inside { 255 } else { 0 };
                assert_eq!(
                    ellipse[y * width + x],
                    expected,
                    "ellipse pixel ({x},{y}), offset ({dx},{dy})"
                );
                assert!(
                    ellipse[y * width + x] <= rect[y * width + x],
                    "ellipse pixel ({x},{y}) escapes the rectangle of the same extents"
                );
            }
        }

        // Axis extremes belong to the ellipse by construction.
        assert_eq!(ellipse[cy * width + cx + right], 255);
        assert_eq!(ellipse[cy * width + cx - left], 255);
        assert_eq!(ellipse[(cy + down) * width + cx], 255);
        assert_eq!(ellipse[(cy - up) * width + cx], 255);
        // The rectangle's corner is outside it.
        assert_eq!(ellipse[(cy + down) * width + cx + right], 0);
    }

    /// Lattice points lying EXACTLY on the ellipse must belong to the element.
    ///
    /// Every Pythagorean triple is such a point (`6^2 + 8^2 = 10^2`), and a float
    /// `floor(semi * sqrt(1 - (dy/semi)^2))` rounds just below the integer there and dents the
    /// outline by one pixel on those rows. The radii below are all common UI values.
    #[test]
    fn dilate_ellipse_keeps_points_exactly_on_the_ellipse() {
        for (radius, dy, expected_half) in [(5usize, 4usize, 3usize), (10, 8, 6), (13, 12, 5), (15, 12, 9), (20, 16, 12), (25, 20, 15)] {
            let width = 4 * radius + 3;
            let height = 4 * radius + 3;
            let (cx, cy) = (width / 2, height / 2);
            let mut alpha = dot_image(width, height, cx, cy);
            dilate_alpha_ellipse(alpha.as_mut_slice(), width, height, radius, radius, radius, radius);

            for (row, sign) in [(cy + dy, "down"), (cy - dy, "up")] {
                let half = (0..=radius)
                    .rev()
                    .find(|&dx| alpha[row * width + cx + dx] == 255)
                    .unwrap_or(0);
                assert_eq!(
                    half, expected_half,
                    "radius {radius}, dy {dy} ({sign}): row half-width {half}, expected {expected_half}"
                );
                assert_eq!(
                    alpha[row * width + cx - expected_half],
                    255,
                    "radius {radius}, dy {dy} ({sign}): the mirrored lattice point is missing"
                );
            }
        }
    }

    /// Pins the element difference to `ms_region_postprocess::dilate_ellipse` (OpenCV's
    /// `MORPH_ELLIPSE`, row half-widths `0, 3, 4, 5, 6, 6, 6, 6, 6, 5, 4, 3, 0` at radius 6): this
    /// element's rows are `floor(6 * sqrt(36 - dy^2) / 6)`, i.e. `0, 3, 4, 5, 5, 5, 6, 5, 5, 5, 4,
    /// 3, 0`, so rows `dy = ±1` and `±2` are one pixel narrower. A change that makes the two agree is a
    /// change of the glow outline, not a deduplication.
    #[test]
    fn dilate_ellipse_is_not_the_cv2_element() {
        let (width, height, centre) = (15usize, 15usize, 7usize);
        let mut ellipse = dot_image(width, height, centre, centre);
        dilate_alpha_ellipse(ellipse.as_mut_slice(), width, height, 6, 6, 6, 6);
        let half_widths: Vec<usize> = (0..height)
            .map(|y| ellipse[y * width..(y + 1) * width].iter().filter(|&&v| v == 255).count() / 2)
            .collect();
        assert_eq!(half_widths, vec![0, 0, 3, 4, 5, 5, 5, 6, 5, 5, 5, 4, 3, 0, 0]);
    }

    /// A zero vertical semi-axis degenerates to the horizontal axis line only.
    #[test]
    fn dilate_ellipse_zero_semi_axis_is_an_axis_line() {
        let (width, height) = (13usize, 9usize);
        let (cx, cy) = (6usize, 4usize);
        let mut alpha = dot_image(width, height, cx, cy);
        dilate_alpha_ellipse(alpha.as_mut_slice(), width, height, 2, 2, 0, 0);

        for y in 0..height {
            for x in 0..width {
                let expected = if y == cy && x + 2 >= cx && x <= cx + 2 {
                    255
                } else {
                    0
                };
                assert_eq!(alpha[y * width + x], expected, "pixel ({x},{y})");
            }
        }
    }

    /// Zero extents are the identity and both helpers must survive degenerate geometry:
    /// empty buffers, 1x1 / 1xN / Nx1 images, a length mismatch, and extents far larger
    /// than the image (which saturate to a full-image maximum).
    #[test]
    fn dilate_helpers_handle_degenerate_geometry() {
        let mut empty: Vec<u8> = Vec::new();
        dilate_alpha_rect(empty.as_mut_slice(), 0, 0, 4, 4, 4, 4);
        dilate_alpha_ellipse(empty.as_mut_slice(), 0, 0, 4, 4, 4, 4);
        assert!(empty.is_empty());

        let mut mismatched = vec![7u8; 5];
        dilate_alpha_rect(mismatched.as_mut_slice(), 4, 3, 1, 1, 1, 1);
        dilate_alpha_ellipse(mismatched.as_mut_slice(), 4, 3, 1, 1, 1, 1);
        assert_eq!(mismatched, vec![7u8; 5]);

        let mut identity = pseudo_random_alpha(6, 4, 0xABCD);
        let expected = identity.clone();
        dilate_alpha_rect(identity.as_mut_slice(), 6, 4, 0, 0, 0, 0);
        dilate_alpha_ellipse(identity.as_mut_slice(), 6, 4, 0, 0, 0, 0);
        assert_eq!(identity, expected);

        let mut single = vec![42u8];
        dilate_alpha_rect(single.as_mut_slice(), 1, 1, 9, 9, 9, 9);
        dilate_alpha_ellipse(single.as_mut_slice(), 1, 1, 9, 9, 9, 9);
        assert_eq!(single, vec![42u8]);

        // 1xN column and Nx1 row: an oversized extent must saturate to the whole line.
        let mut column = vec![0u8, 5, 0, 9, 0];
        dilate_alpha_rect(column.as_mut_slice(), 1, 5, 3, 3, 100, 100);
        assert_eq!(column, vec![9u8; 5]);
        let mut row = vec![0u8, 5, 0, 9, 0];
        dilate_alpha_ellipse(row.as_mut_slice(), 5, 1, 100, 100, 3, 3);
        assert_eq!(row, vec![9u8; 5]);
    }

    #[test]
    fn premultiplied_bilinear_preserves_unit_alpha_for_opaque_pixel() {
        let rgba = vec![255, 0, 0, 255];

        let (r, g, b, a) = sample_rgba_premultiplied_bilinear(rgba.as_slice(), 1, 1, 0.0, 0.0);

        assert_eq!(r, 1.0);
        assert_eq!(g, 0.0);
        assert_eq!(b, 0.0);
        assert_eq!(a, 1.0);
    }

    #[test]
    fn source_peak_alpha_reports_the_maximum_alpha_byte() {
        assert_eq!(source_peak_alpha(&[]), 0);
        assert_eq!(source_peak_alpha(&[9, 9, 9, 0, 9, 9, 9, 0]), 0);
        assert_eq!(source_peak_alpha(&[1, 2, 3, 128, 4, 5, 6, 200, 7, 8, 9, 17]), 200);
        // Alpha is the 4th byte of every pixel, never a color channel.
        assert_eq!(source_peak_alpha(&[255, 255, 255, 12]), 12);
    }

    /// Byte-exactness guard for the whole static-opacity fix: whenever the source contains at
    /// least one fully opaque pixel the coverage gain must be EXACTLY `1.0`, so multiplying a
    /// layer alpha by it cannot move a single bit. Every project authored with opaque text (and
    /// every imported opaque image) depends on this.
    #[test]
    fn coverage_gain_is_exactly_one_for_an_opaque_peak() {
        for source_a in 0..=254u8 {
            let gain = under_layer_coverage_gain(source_a, 255);
            assert_eq!(gain.to_bits(), 1.0f32.to_bits(), "source_a {source_a}");
            // ... and the multiplication the composite passes perform is then a no-op.
            for layer in [0.0f32, 1.0, 7.3125, 128.5, 254.999] {
                assert_eq!((layer * gain).to_bits(), layer.to_bits());
            }
        }
        // A fully opaque source hides anything under it.
        assert_eq!(under_layer_coverage_gain(255, 255), 0.0);
    }

    /// A source whose alpha is uniform (a translucent text color, no antialiased rim) is at peak
    /// opacity everywhere it exists, so it covers those pixels completely and nothing behind it
    /// may show through. This is the bug the gain exists to fix.
    #[test]
    fn coverage_gain_hides_the_layer_under_a_uniformly_translucent_source() {
        for alpha in 1..=255u8 {
            assert_eq!(under_layer_coverage_gain(alpha, alpha), 0.0, "alpha {alpha}");
        }
        // Absent source: the layer is fully visible whatever the peak is.
        assert_eq!(under_layer_coverage_gain(0, 0), 1.0);
        assert_eq!(under_layer_coverage_gain(0, 128), 1.0);
        // Half the peak coverage lets roughly half the layer through.
        let gain = under_layer_coverage_gain(64, 128);
        assert!((gain - 0.5 / (1.0 - 64.0 / 255.0)).abs() <= 1e-6, "gain {gain}");
    }

    /// The inverted alpha must actually reach the requested total when it is composited the
    /// ordinary way (under-layer first, source over it), and never fall short of it.
    #[test]
    fn required_under_alpha_reaches_the_requested_total() {
        for source_a in (0..=250u8).step_by(5) {
            for desired in (0..=255u8).step_by(5) {
                let under = required_under_alpha_for_total_alpha(f32::from(desired), source_a);
                let mut pixel = [0u8; 4];
                if under > 0 {
                    blend_pixel_over(&mut pixel, 10, 20, 30, under);
                }
                blend_pixel_over(&mut pixel, 200, 40, 90, source_a);
                let reached = pixel[3];
                let target = desired.max(source_a);
                assert!(
                    reached >= target.saturating_sub(1) && reached <= target.saturating_add(1),
                    "source {source_a}, desired {desired}: under {under} reached {reached}"
                );
            }
        }
        // Degenerate inputs stay at zero instead of producing a stray layer.
        assert_eq!(required_under_alpha_for_total_alpha(200.0, 255), 0);
        assert_eq!(required_under_alpha_for_total_alpha(100.0, 128), 0);
    }
}
