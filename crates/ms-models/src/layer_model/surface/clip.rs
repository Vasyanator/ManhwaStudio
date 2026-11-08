/*
File: crates/ms-models/src/layer_model/surface/clip.rs

Purpose:
Anti-aliased coverage of a transformation layer's outline in page pixels, the input of the outline
clip a consumer applies to a bound, warp-enabled layer (alpha × coverage sampled through the
layer's materialized mesh, the same seam as the page mask clip). Pure; the consumer caches the
result per (surface uid, outline).

How: the outline is rasterized at `supersample`× resolution with the project's one polygon
rasterizer (`ms_raster::fill_polygon_spans`, even-odd) and box-averaged back down with
`ms_raster::downscale_box`, in horizontal stripes so the supersampled buffer stays small. Only the
outline's bounding box (clamped to the page) is computed; every pixel outside it has coverage 0.

Key items: `outline_coverage`, `OutlineCoverage`, `ClipError`.
*/

use ms_raster::{RasterError, downscale_box, fill_polygon_spans};

/// Output rows per stripe: bounds the supersampled scratch buffer to
/// `bbox_width * s * STRIPE_ROWS * s` bytes.
const STRIPE_ROWS: usize = 64;

/// Why the coverage could not be computed.
#[derive(Debug, thiserror::Error)]
pub enum ClipError {
    /// `supersample` was 0, or larger than 15 (a 16×16 block no longer averages exactly in `u8`).
    #[error("supersample factor {0} must be in 1..=15")]
    InvalidSupersample(u8),
    /// A buffer size overflowed `usize`.
    #[error("coverage buffer size overflows")]
    SizeOverflow,
    /// The box downscale refused its input (an internal shape mismatch).
    #[error("coverage downscale failed: {0}")]
    Raster(#[from] RasterError),
}

/// Anti-aliased coverage (0 = outside, 255 = fully inside) of an outline over a page, stored only for
/// the outline's bounding box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutlineCoverage {
    /// Top-left page pixel of the stored box.
    pub origin: [usize; 2],
    /// `[width, height]` of the stored box in pixels (0 when the outline misses the page).
    pub size: [usize; 2],
    /// Row-major coverage of the box, `size[0] * size[1]` bytes.
    pub alpha: Vec<u8>,
}

impl OutlineCoverage {
    /// Coverage of page pixel `(x, y)`; 0 outside the stored box.
    #[must_use]
    pub fn at(&self, x: usize, y: usize) -> u8 {
        let (Some(dx), Some(dy)) = (x.checked_sub(self.origin[0]), y.checked_sub(self.origin[1])) else {
            return 0;
        };
        if dx >= self.size[0] || dy >= self.size[1] {
            return 0;
        }
        self.alpha.get(dy * self.size[0] + dx).copied().unwrap_or(0)
    }
}

/// The coverage of `outline_px` (page px, implicitly closed, even-odd) on a page of `page_size`
/// (`[width, height]`), anti-aliased by `supersample`² samples per pixel.
///
/// # Errors
/// [`ClipError::InvalidSupersample`] for a factor outside `1..=15`; [`ClipError::SizeOverflow`] when
/// a buffer size overflows.
pub fn outline_coverage(outline_px: &[[f32; 2]], page_size: [usize; 2], supersample: u8) -> Result<OutlineCoverage, ClipError> {
    if supersample == 0 || supersample > 15 {
        return Err(ClipError::InvalidSupersample(supersample));
    }
    let s = usize::from(supersample);
    let empty = OutlineCoverage { origin: [0, 0], size: [0, 0], alpha: Vec::new() };
    let Some((x0, y0, x1, y1)) = clamped_bbox(outline_px, page_size) else {
        return Ok(empty);
    };
    let (width, height) = (x1 - x0, y1 - y0);
    let mut alpha = vec![0_u8; width.checked_mul(height).ok_or(ClipError::SizeOverflow)?];
    let ss_width = width.checked_mul(s).ok_or(ClipError::SizeOverflow)?;
    let mut stripe_y = 0;
    while stripe_y < height {
        let rows = STRIPE_ROWS.min(height - stripe_y);
        let ss_rows = rows * s;
        let mut scratch = vec![0_u8; ss_width.checked_mul(ss_rows).ok_or(ClipError::SizeOverflow)?];
        // Supersampled stripe coordinates: page point (x, y) -> ((x - x0) * s, (y - y0 - stripe_y) * s).
        // `fill_polygon_spans` samples a row at its centre (`y + 0.5`) but a column at its integer
        // `x`; shifting x by half a sample puts every sample at its sub-pixel centre, so coverage is
        // symmetric on both sides. Page sides are far below 2^24, so `usize as f32` is exact.
        let (ox, oy, sf) = (x0 as f32, (y0 + stripe_y) as f32, f32::from(supersample));
        let points: Vec<(f32, f32)> = outline_px.iter().map(|p| ((p[0] - ox) * sf - 0.5, (p[1] - oy) * sf)).collect();
        fill_polygon_spans(&points, ss_width, ss_rows, |y, from, to| {
            let row = y * ss_width;
            scratch[row + from..=row + to].fill(u8::MAX);
        });
        let stripe = downscale_box(&scratch, ss_width, ss_rows, 1, s)?;
        let start = stripe_y * width;
        alpha[start..start + stripe.len()].copy_from_slice(&stripe);
        stripe_y += rows;
    }
    Ok(OutlineCoverage { origin: [x0, y0], size: [width, height], alpha })
}

/// The outline's pixel bounding box clamped to the page, as half-open `(x0, y0, x1, y1)`; `None`
/// when it misses the page, is empty, or holds a non-finite point.
fn clamped_bbox(outline_px: &[[f32; 2]], page_size: [usize; 2]) -> Option<(usize, usize, usize, usize)> {
    if outline_px.len() < 3 || outline_px.iter().flatten().any(|v| !v.is_finite()) {
        return None;
    }
    let (min, max) = super::geometry::polygon_bounds(outline_px)?;
    // Saturating float -> int casts: negative values clamp to 0 and huge ones to usize::MAX, which
    // the `min` against the page side then bounds.
    let clamp = |v: f32, side: usize| (v.max(0.0) as usize).min(side);
    let (x0, y0) = (clamp(min[0].floor(), page_size[0]), clamp(min[1].floor(), page_size[1]));
    let (x1, y1) = (clamp(max[0].ceil(), page_size[0]), clamp(max[1].ceil(), page_size[1]));
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1, y1))
}
