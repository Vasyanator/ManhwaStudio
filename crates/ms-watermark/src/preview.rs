/*
File: crates/ms-watermark/src/preview.rs

Purpose:
The one renderer of a template's previews (the UI and the store never re-derive them): the
mark over mid grey and the normalized opacity map, each at most `PREVIEW_MAX_SIDE` px per side.

Notes:
- Mark: `m + (1 − a)·128` per channel, i.e. the mark composited over grey 128.
- Opacity: `mean_c a / max_px(mean_c a) · 255` (all zero for a fully transparent template).
- A frame larger than `PREVIEW_MAX_SIDE` is box-downscaled by the integer factor
  `ceil(max_side / PREVIEW_MAX_SIDE)` (`ms_raster::downscale_box`); the right and bottom edges
  are first padded by repeating the last column / row up to a multiple of the factor, so no
  pixel is dropped and no side becomes zero.
*/

use image::{GrayImage, RgbImage};

use crate::constants::PREVIEW_MAX_SIDE;
use crate::geometry::widen;
use crate::template::Template;

/// The two previews of a template.
#[derive(Debug, Clone)]
pub struct TemplatePreviews {
    /// The mark composited over grey 128.
    pub mark_on_grey: RgbImage,
    /// Channel-mean opacity scaled so the largest value is 255.
    pub alpha: GrayImage,
}

/// Renders both previews of `template`, each at most [`PREVIEW_MAX_SIDE`] px per side.
///
/// # Panics
/// Never: the buffers are built to exactly the sizes the image constructors and
/// `ms_raster::downscale_box` check (see the invariant comments inside).
#[must_use]
pub fn render_previews(template: &Template) -> TemplatePreviews {
    let frame = template.frame();
    let (m, a) = (template.m(), template.a());
    let mark: Vec<u8> = m.iter().zip(a).map(|(&mark, &alpha)| round_to_u8(f64::from(mark) + (1.0 - f64::from(alpha)) * 128.0)).collect();
    let mean_alpha: Vec<f64> = a.as_chunks::<3>().0.iter().map(|alpha| (f64::from(alpha[0]) + f64::from(alpha[1]) + f64::from(alpha[2])) / 3.0).collect();
    let peak = mean_alpha.iter().copied().fold(0.0f64, f64::max);
    let alpha: Vec<u8> = mean_alpha.iter().map(|&value| if peak > 0.0 { round_to_u8(value / peak * 255.0) } else { 0 }).collect();

    let factor = widen(frame.w.max(frame.h).div_ceil(PREVIEW_MAX_SIDE)).max(1);
    let (mark_w, mark_h, mark) = downscale(&mark, widen(frame.w), widen(frame.h), 3, factor);
    let (alpha_w, alpha_h, alpha) = downscale(&alpha, widen(frame.w), widen(frame.h), 1, factor);
    // Invariant: `downscale` returns exactly `w · h · channels` bytes for the sizes it
    // reports, which is all `from_raw` checks.
    let mark_on_grey = RgbImage::from_raw(to_u32(mark_w), to_u32(mark_h), mark).expect("downscale returns w·h·3 bytes");
    let alpha = GrayImage::from_raw(to_u32(alpha_w), to_u32(alpha_h), alpha).expect("downscale returns w·h bytes");
    TemplatePreviews { mark_on_grey, alpha }
}

/// Pads `src` (`width × height × channels`) by edge repetition up to a multiple of `factor`
/// and box-downscales it. Returns `(width, height, bytes)` of the result.
fn downscale(src: &[u8], width: usize, height: usize, channels: usize, factor: usize) -> (usize, usize, Vec<u8>) {
    if factor <= 1 {
        return (width, height, src.to_vec());
    }
    let padded_w = width.div_ceil(factor) * factor;
    let padded_h = height.div_ceil(factor) * factor;
    let mut padded = Vec::with_capacity(padded_w * padded_h * channels);
    for y in 0..padded_h {
        let row = &src[y.min(height - 1) * width * channels..][..width * channels];
        padded.extend_from_slice(row);
        let last = &row[(width - 1) * channels..];
        for _ in width..padded_w {
            padded.extend_from_slice(last);
        }
    }
    // Invariant: 1 <= channels <= 4, factor >= 1, the buffer is exactly
    // `padded_w · padded_h · channels` bytes and both sides are multiples of `factor`, which
    // are every precondition `downscale_box` checks.
    let out = ms_raster::downscale_box(&padded, padded_w, padded_h, channels, factor).expect("padded buffer meets every downscale_box precondition");
    (padded_w / factor, padded_h / factor, out)
}

/// Rounds and clamps a value to `0..=255`.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "clamped to 0..=255 and rounded just above; `as` saturates a NaN to 0")]
fn round_to_u8(value: f64) -> u8 {
    value.clamp(0.0, 255.0).round() as u8
}

/// A preview side as `u32`: at most the frame side, which is a `u32`.
fn to_u32(side: usize) -> u32 {
    // Invariant: a preview side never exceeds its frame side, itself a `u32`.
    u32::try_from(side).expect("a preview side is at most its u32 frame side")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Frame;
    use crate::test_fixture::{fixture_library, fixture_library_with_frame};

    #[test]
    fn previews_of_a_small_frame_keep_its_size_and_span_the_range() {
        let library = fixture_library();
        let template = library.template().expect("fixture library has contrast");
        let previews = render_previews(&template);
        let frame = template.frame();
        assert_eq!(previews.mark_on_grey.dimensions(), (frame.w, frame.h));
        assert_eq!(previews.alpha.dimensions(), (frame.w, frame.h));
        let alpha = previews.alpha.as_raw();
        assert_eq!(alpha.iter().copied().max(), Some(255), "the opacity peak maps to 255");
        assert_eq!(alpha.iter().copied().min(), Some(0), "outside pixels map to 0");
        // An outside pixel (corner) shows plain grey.
        assert!(previews.mark_on_grey.get_pixel(0, 0).0.iter().all(|&v| v.abs_diff(128) <= 1));
    }

    #[test]
    fn previews_of_a_large_frame_are_downscaled_by_an_integer_factor() {
        let library = fixture_library_with_frame(Frame { w: 600, h: 301 });
        let template = library.template().expect("fixture library has contrast");
        let previews = render_previews(&template);
        // factor = ceil(600 / 256) = 3; 301 rows pad to 303.
        assert_eq!(previews.mark_on_grey.dimensions(), (200, 101));
        assert_eq!(previews.alpha.dimensions(), (200, 101));
        assert!(previews.mark_on_grey.width() <= PREVIEW_MAX_SIDE && previews.mark_on_grey.height() <= PREVIEW_MAX_SIDE);
        assert!(previews.alpha.as_raw().iter().any(|&v| v > 200));
    }

    #[test]
    fn a_transparent_template_has_a_black_alpha_preview() {
        let library = fixture_library();
        let template = library.template().expect("fixture library has contrast");
        let clear = Template::from_arrays(template.frame(), vec![0.0; template.m().len()], vec![0.0; template.a().len()]);
        let previews = render_previews(&clear);
        assert!(previews.alpha.as_raw().iter().all(|&v| v == 0));
        assert!(previews.mark_on_grey.as_raw().iter().all(|&v| v == 128));
    }
}
