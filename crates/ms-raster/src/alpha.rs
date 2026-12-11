/*
File: crates/ms-raster/src/alpha.rs

Purpose:
The project's alpha compositing rules over 8-bit straight (un-premultiplied) RGBA: flattening onto
an opaque WHITE backdrop for every output format that has no alpha channel (the typing tab's PDF
image streams, JPEG saves), and the straight-RGBA source-over rule (the typing tab's export,
auto-typing and mask analysis; the watermark detection's page + clean composite).

Key functions:
- `rgba_over_white_to_rgb()`: appends the RGB8 composite of an RGBA8 span to a buffer.
- `component_over_white()` (private): the per-component rule and its rounding.
- `straight_over_pixel()`: one straight RGBA8 pixel over another, in `f32`.
- `straight_rgba_over_rgba()` / `straight_rgba_over_rgb()`: that rule in place over interleaved
  RGBA8 / opaque RGB8 buffers.

Notes:
White because a page without transparency shows unpainted area as paper: compositing over black
or dropping alpha would leave a dark fringe on every antialiased edge. The rounding (`+ 127`,
then integer division by 255) is part of the contract: exported bytes must not change when a
caller moves onto this owner.
The source-over rule is the typing tab's historical `f32` arithmetic, kept bit for bit (its
operation order included): typing PNG / PDF / PSD exports are byte-level outputs. Premultiplied
`Color32` blends (cleaning, PS editor, OCR crops) are different rules on a different input type and
deliberately do not use it (`MODULE_README.md`).
*/

use crate::RasterError;

/// Bytes per interleaved RGBA8 pixel.
const RGBA_CHANNELS: usize = 4;

/// Composites the straight-RGBA8 pixels of `rgba` over opaque white and APPENDS them to `dst` as
/// RGB8, three bytes per input pixel, in input order. Existing bytes of `dst` are kept, so a
/// caller can stream a page row by row through one reused buffer.
///
/// Each component becomes `round(c * a / 255 + 255 * (255 - a) / 255)` in integer arithmetic
/// (`(c * a + 255 * (255 - a) + 127) / 255`): `a == 255` passes `c` through, `a == 0` yields 255.
///
/// # Errors
/// `RasterError::NotWholePixels` when `rgba.len()` is not a multiple of 4; `dst` is then left
/// unchanged.
pub fn rgba_over_white_to_rgb(rgba: &[u8], dst: &mut Vec<u8>) -> Result<(), RasterError> {
    if !rgba.len().is_multiple_of(RGBA_CHANNELS) {
        return Err(RasterError::NotWholePixels { len: rgba.len(), channels: RGBA_CHANNELS });
    }
    dst.reserve(rgba.len() / RGBA_CHANNELS * 3);
    for pixel in rgba.as_chunks::<RGBA_CHANNELS>().0 {
        // Indexing is safe: `as_chunks` yields arrays of exactly four bytes.
        let alpha = pixel[3];
        dst.push(component_over_white(pixel[0], alpha));
        dst.push(component_over_white(pixel[1], alpha));
        dst.push(component_over_white(pixel[2], alpha));
    }
    Ok(())
}

/// Composites one 8-bit colour component with straight `alpha` over white, rounded to nearest.
#[must_use]
fn component_over_white(component: u8, alpha: u8) -> u8 {
    let alpha = u32::from(alpha);
    // Largest possible numerator is 255 * 255 + 127, so u32 cannot overflow; `+ 127` makes the
    // division by 255 round to nearest instead of truncating.
    let weighted = u32::from(component) * alpha + 255 * (255 - alpha);
    let rounded = (weighted + 127) / 255;
    // `rounded` is provably <= 255 (the numerator is at most 255 * 255 + 127); the fallback only
    // keeps this path panic-free.
    u8::try_from(rounded).unwrap_or(u8::MAX)
}

/// Bytes per interleaved RGB8 pixel.
const RGB_CHANNELS: usize = 3;

/// Composites straight RGBA8 `src` over straight RGBA8 `dst` (Porter-Duff source-over) and
/// returns the straight RGBA8 result.
///
/// `sa == 0` returns `dst` unchanged. Otherwise, with every value scaled to `0.0..=1.0` in `f32`:
/// `out_a = sa + da * (1 - sa)`, each colour `c = round((s * sa + d * da * (1 - sa)) / out_a)`
/// and `a = round(out_a * 255)`, clamped to `0..=255`. The arithmetic and its operation order are
/// a byte-level contract (typing export bytes), pinned against the pre-move copies.
#[must_use]
pub fn straight_over_pixel(dst: [u8; 4], src: [u8; 4]) -> [u8; 4] {
    if src[3] == 0 {
        return dst;
    }
    let sa = f32::from(src[3]) / 255.0;
    let da = f32::from(dst[3]) / 255.0;
    // `sa > 0` and `da * (1 - sa) >= 0`, so `out_a >= sa > 0`: the division below is defined.
    let out_a = sa + da * (1.0 - sa);
    let mut out = [0u8; 4];
    for c in 0..3 {
        let s = f32::from(src[c]) / 255.0;
        let d = f32::from(dst[c]) / 255.0;
        let value = (s * sa + d * da * (1.0 - sa)) / out_a;
        out[c] = unit_to_u8(value);
    }
    out[3] = unit_to_u8(out_a);
    out
}

/// Converts a `0.0..=1.0` value to `round(value * 255)` clamped to `0..=255`, exactly as the
/// pre-move `(v * 255.0).round().clamp(0.0, 255.0) as u8`.
#[must_use]
fn unit_to_u8(value: f32) -> u8 {
    let scaled = (value * 255.0).round().clamp(0.0, 255.0);
    // The value is clamped to `0.0..=255.0` and integral (or NaN, which `as` maps to 0), so the
    // cast neither truncates nor loses a sign; `u8: TryFrom<f32>` does not exist.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=255 and rounded just above")]
    let byte = scaled as u8;
    byte
}

/// Composites the straight RGBA8 pixels of `src` over those of `dst` in place, pixel by pixel,
/// with [`straight_over_pixel`].
///
/// # Errors
/// `RasterError::NotWholePixels` when either length is not a multiple of 4, and
/// `RasterError::PixelCountMismatch` when the two buffers hold different pixel counts; `dst` is
/// then left unchanged.
pub fn straight_rgba_over_rgba(dst: &mut [u8], src: &[u8]) -> Result<(), RasterError> {
    check_whole_pixels(dst.len(), RGBA_CHANNELS)?;
    check_whole_pixels(src.len(), RGBA_CHANNELS)?;
    check_pixel_counts(dst.len() / RGBA_CHANNELS, src.len() / RGBA_CHANNELS)?;
    for (dst_px, src_px) in dst.as_chunks_mut::<RGBA_CHANNELS>().0.iter_mut().zip(src.as_chunks::<RGBA_CHANNELS>().0) {
        *dst_px = straight_over_pixel(*dst_px, *src_px);
    }
    Ok(())
}

/// Composites the straight RGBA8 pixels of `src_rgba` over the OPAQUE RGB8 pixels of `dst_rgb`
/// in place: each result is exactly `straight_over_pixel([r, g, b, 255], src)` with its alpha
/// (always 255 over an opaque base) dropped, so it equals [`straight_rgba_over_rgba`] on an
/// opaque base by construction.
///
/// # Errors
/// `RasterError::NotWholePixels` when `dst_rgb.len()` is not a multiple of 3 or `src_rgba.len()`
/// not a multiple of 4, and `RasterError::PixelCountMismatch` when the pixel counts differ;
/// `dst_rgb` is then left unchanged.
pub fn straight_rgba_over_rgb(dst_rgb: &mut [u8], src_rgba: &[u8]) -> Result<(), RasterError> {
    check_whole_pixels(dst_rgb.len(), RGB_CHANNELS)?;
    check_whole_pixels(src_rgba.len(), RGBA_CHANNELS)?;
    check_pixel_counts(dst_rgb.len() / RGB_CHANNELS, src_rgba.len() / RGBA_CHANNELS)?;
    for (dst_px, src_px) in dst_rgb.as_chunks_mut::<RGB_CHANNELS>().0.iter_mut().zip(src_rgba.as_chunks::<RGBA_CHANNELS>().0) {
        let [r, g, b, _] = straight_over_pixel([dst_px[0], dst_px[1], dst_px[2], u8::MAX], *src_px);
        *dst_px = [r, g, b];
    }
    Ok(())
}

/// `NotWholePixels` unless `len` is a whole number of `channels`-byte pixels.
fn check_whole_pixels(len: usize, channels: usize) -> Result<(), RasterError> {
    if len.is_multiple_of(channels) { Ok(()) } else { Err(RasterError::NotWholePixels { len, channels }) }
}

/// `PixelCountMismatch` unless both buffers hold the same number of pixels.
fn check_pixel_counts(dst: usize, src: usize) -> Result<(), RasterError> {
    if dst == src { Ok(()) } else { Err(RasterError::PixelCountMismatch { dst, src }) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pre-move formula from the typing tab's PDF writer, copied verbatim as the reference
    /// the single owner must reproduce bit for bit.
    fn reference_component_over_white(component: u8, alpha: u8) -> u8 {
        let alpha = u32::from(alpha);
        let weighted = u32::from(component) * alpha + 255 * (255 - alpha);
        let rounded = (weighted + 127) / 255;
        u8::try_from(rounded).unwrap_or(u8::MAX)
    }

    /// Runs the public entry point on one pixel and returns its three RGB bytes.
    fn one_pixel(rgba: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        assert_eq!(rgba_over_white_to_rgb(&rgba, &mut out), Ok(()));
        out
    }

    #[test]
    fn every_component_and_alpha_matches_the_reference_formula() {
        for alpha in 0..=u8::MAX {
            for component in 0..=u8::MAX {
                let expected = reference_component_over_white(component, alpha);
                assert_eq!(component_over_white(component, alpha), expected, "component {component}, alpha {alpha}");
                // Through the public entry point too, with the component in each colour slot.
                assert_eq!(one_pixel([component, 0, 255, alpha])[0], expected);
                assert_eq!(one_pixel([0, component, 255, alpha])[1], expected);
                assert_eq!(one_pixel([255, 0, component, alpha])[2], expected);
            }
        }
    }

    #[test]
    fn alpha_is_composited_over_white() {
        // Opaque pixels pass through untouched.
        assert_eq!(one_pixel([10, 20, 30, 255]), vec![10, 20, 30]);
        // Fully transparent pixels become paper white.
        assert_eq!(one_pixel([10, 20, 30, 0]), vec![255, 255, 255]);
        // Half-transparent red: red stays saturated, the other channels rise halfway to white.
        assert_eq!(one_pixel([255, 0, 0, 128]), vec![255, 127, 127]);
        // Two pixels in one call keep their order.
        let mut pair = Vec::new();
        assert_eq!(rgba_over_white_to_rgb(&[0, 0, 0, 255, 255, 255, 255, 0], &mut pair), Ok(()));
        assert_eq!(pair, vec![0, 0, 0, 255, 255, 255]);
    }

    #[test]
    fn output_is_appended_after_existing_bytes() {
        let mut dst = vec![1, 2];
        assert_eq!(rgba_over_white_to_rgb(&[9, 8, 7, 255], &mut dst), Ok(()));
        assert_eq!(dst, vec![1, 2, 9, 8, 7]);
        // An empty span is a valid whole number of pixels and appends nothing.
        assert_eq!(rgba_over_white_to_rgb(&[], &mut dst), Ok(()));
        assert_eq!(dst, vec![1, 2, 9, 8, 7]);
    }

    #[test]
    fn partial_pixel_is_rejected_and_leaves_dst_unchanged() {
        let mut dst = vec![42];
        assert_eq!(rgba_over_white_to_rgb(&[1, 2, 3, 4, 5], &mut dst), Err(RasterError::NotWholePixels { len: 5, channels: 4 }));
        assert_eq!(dst, vec![42]);
    }

    /// The typing export's pre-move `blend_source_over` (`tab/export.rs`), copied verbatim
    /// (only its visibility and the lint expectations changed) as a reference.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_lossless, reason = "verbatim pre-move reference")]
    fn reference_export_blend_source_over(dst: &mut [u8], src: &[u8]) {
        if dst.len() < 4 || src.len() < 4 {
            return;
        }
        let sa = src[3] as f32 / 255.0;
        if sa <= 0.0 {
            return;
        }
        let da = dst[3] as f32 / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 0.0 {
            dst[0] = 0;
            dst[1] = 0;
            dst[2] = 0;
            dst[3] = 0;
            return;
        }

        for c in 0..3 {
            let s = src[c] as f32 / 255.0;
            let d = dst[c] as f32 / 255.0;
            let out = (s * sa + d * da * (1.0 - sa)) / out_a;
            dst[c] = (out * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        dst[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    /// The typing tab's pre-move `blend_rgba_source_over` (`auto_typing.rs` and `mask.rs` held
    /// identical copies), copied verbatim (only the lint expectations added) as a reference.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_lossless, reason = "verbatim pre-move reference")]
    fn reference_blend_rgba_source_over(dst_rgba: &mut [u8], src_rgba: &[u8]) {
        if dst_rgba.len() != src_rgba.len() || !dst_rgba.len().is_multiple_of(4) {
            return;
        }
        for i in (0..dst_rgba.len()).step_by(4) {
            let sr = src_rgba[i] as f32 / 255.0;
            let sg = src_rgba[i + 1] as f32 / 255.0;
            let sb = src_rgba[i + 2] as f32 / 255.0;
            let sa = src_rgba[i + 3] as f32 / 255.0;
            if sa <= f32::EPSILON {
                continue;
            }

            let dr = dst_rgba[i] as f32 / 255.0;
            let dg = dst_rgba[i + 1] as f32 / 255.0;
            let db = dst_rgba[i + 2] as f32 / 255.0;
            let da = dst_rgba[i + 3] as f32 / 255.0;

            let out_a = sa + da * (1.0 - sa);
            let (out_r, out_g, out_b) = if out_a <= f32::EPSILON {
                (0.0, 0.0, 0.0)
            } else {
                (
                    (sr * sa + dr * da * (1.0 - sa)) / out_a,
                    (sg * sa + dg * da * (1.0 - sa)) / out_a,
                    (sb * sa + db * da * (1.0 - sa)) / out_a,
                )
            };

            dst_rgba[i] = (out_r * 255.0).round().clamp(0.0, 255.0) as u8;
            dst_rgba[i + 1] = (out_g * 255.0).round().clamp(0.0, 255.0) as u8;
            dst_rgba[i + 2] = (out_b * 255.0).round().clamp(0.0, 255.0) as u8;
            dst_rgba[i + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    /// Channel values probed per colour channel: both ends, the midpoint pair and their neighbours.
    const PROBE_CHANNELS: [u8; 6] = [0, 1, 127, 128, 254, 255];

    /// Every `(dst, src)` colour pair from [`PROBE_CHANNELS`] whose three channels vary together
    /// and apart, crossed with every `(da, sa)` alpha pair, against both references.
    #[test]
    fn straight_over_matches_the_pre_move_copies_bit_for_bit() {
        let colours: Vec<[u8; 3]> = PROBE_CHANNELS
            .iter()
            .flat_map(|&r| PROBE_CHANNELS.iter().map(move |&g| [r, g, PROBE_CHANNELS[(usize::from(r) + usize::from(g)) % PROBE_CHANNELS.len()]]))
            .collect();
        for sa in 0..=u8::MAX {
            for da in 0..=u8::MAX {
                for (i, dst_rgb) in colours.iter().enumerate() {
                    // A fixed rotation pairs each destination colour with a different source colour.
                    let src_rgb = colours[(i * 7 + 3) % colours.len()];
                    let dst = [dst_rgb[0], dst_rgb[1], dst_rgb[2], da];
                    let src = [src_rgb[0], src_rgb[1], src_rgb[2], sa];
                    let actual = straight_over_pixel(dst, src);

                    let mut export_ref = dst;
                    reference_export_blend_source_over(&mut export_ref, &src);
                    assert_eq!(actual, export_ref, "export copy: dst {dst:?}, src {src:?}");

                    let mut buffer_ref = dst;
                    reference_blend_rgba_source_over(&mut buffer_ref, &src);
                    assert_eq!(actual, buffer_ref, "buffer copy: dst {dst:?}, src {src:?}");
                }
            }
        }
    }

    /// Every channel value of one colour channel against the export reference, for a spread of
    /// alpha pairs, so no single channel value escapes the probe set above.
    #[test]
    fn straight_over_matches_the_reference_for_every_channel_value() {
        for sa in PROBE_CHANNELS {
            for da in PROBE_CHANNELS {
                for s in 0..=u8::MAX {
                    for d in [0, 64, 200, 255] {
                        let dst = [d, 255 - d, s, da];
                        let src = [s, d, 255 - s, sa];
                        let mut reference = dst;
                        reference_export_blend_source_over(&mut reference, &src);
                        assert_eq!(straight_over_pixel(dst, src), reference, "dst {dst:?}, src {src:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn straight_rgba_over_rgba_matches_the_buffer_reference() {
        let dst: Vec<u8> = (0..=u8::MAX).flat_map(|v| [v, 255 - v, v / 2, v.wrapping_mul(37)]).collect();
        let src: Vec<u8> = (0..=u8::MAX).flat_map(|v| [v.wrapping_mul(13), v, 255 - v, v.wrapping_mul(91)]).collect();
        let mut actual = dst.clone();
        assert_eq!(straight_rgba_over_rgba(&mut actual, &src), Ok(()));
        let mut reference = dst;
        reference_blend_rgba_source_over(&mut reference, &src);
        assert_eq!(actual, reference);
        // Empty buffers are a valid zero-pixel composite.
        assert_eq!(straight_rgba_over_rgba(&mut [], &[]), Ok(()));
    }

    #[test]
    fn straight_rgba_over_rgba_rejects_bad_shapes_and_leaves_dst_unchanged() {
        let mut dst = vec![1, 2, 3, 4];
        assert_eq!(straight_rgba_over_rgba(&mut dst, &[9, 9, 9, 255, 9, 9, 9, 255]), Err(RasterError::PixelCountMismatch { dst: 1, src: 2 }));
        assert_eq!(straight_rgba_over_rgba(&mut dst, &[9, 9, 9]), Err(RasterError::NotWholePixels { len: 3, channels: 4 }));
        let mut partial = vec![1, 2, 3, 4, 5];
        assert_eq!(straight_rgba_over_rgba(&mut partial, &[9, 9, 9, 255]), Err(RasterError::NotWholePixels { len: 5, channels: 4 }));
        assert_eq!(dst, vec![1, 2, 3, 4]);
        assert_eq!(partial, vec![1, 2, 3, 4, 5]);
    }

    /// The RGB path equals the RGBA path on an opaque base, for every source alpha.
    #[test]
    fn straight_rgba_over_rgb_equals_the_rgba_path_on_an_opaque_base() {
        for sa in 0..=u8::MAX {
            for base in PROBE_CHANNELS {
                for s in PROBE_CHANNELS {
                    let src = [s, 255 - s, base, sa];
                    let mut rgb = [base, s, 255 - base];
                    assert_eq!(straight_rgba_over_rgb(&mut rgb, &src), Ok(()));
                    let mut rgba = [base, s, 255 - base, 255];
                    assert_eq!(straight_rgba_over_rgba(&mut rgba, &src), Ok(()));
                    assert_eq!(rgba[3], 255, "an opaque base stays opaque");
                    assert_eq!(rgb, [rgba[0], rgba[1], rgba[2]], "base {base}, src {src:?}");
                }
            }
        }
        // Transparent source keeps the base; opaque source replaces it.
        let mut two = [10, 20, 30, 40, 50, 60];
        assert_eq!(straight_rgba_over_rgb(&mut two, &[255, 255, 255, 0, 1, 2, 3, 255]), Ok(()));
        assert_eq!(two, [10, 20, 30, 1, 2, 3]);
    }

    #[test]
    fn straight_rgba_over_rgb_rejects_bad_shapes_and_leaves_dst_unchanged() {
        let mut dst = vec![1, 2, 3];
        assert_eq!(straight_rgba_over_rgb(&mut dst, &[]), Err(RasterError::PixelCountMismatch { dst: 1, src: 0 }));
        assert_eq!(straight_rgba_over_rgb(&mut dst, &[1, 2, 3, 4, 5]), Err(RasterError::NotWholePixels { len: 5, channels: 4 }));
        let mut partial = vec![1, 2, 3, 4];
        assert_eq!(straight_rgba_over_rgb(&mut partial, &[1, 2, 3, 4]), Err(RasterError::NotWholePixels { len: 4, channels: 3 }));
        assert_eq!(dst, vec![1, 2, 3]);
        assert_eq!(partial, vec![1, 2, 3, 4]);
    }
}
