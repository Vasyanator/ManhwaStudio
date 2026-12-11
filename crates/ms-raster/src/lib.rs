/*
File: crates/ms-raster/src/lib.rs

Purpose:
Crate root of `ms-raster`: generic raster primitives that the project implements exactly once.

Exports:
- `fill_polygon_spans`: even-odd scanline rasterization of a closed polygon into horizontal spans
  (the PS-editor lasso, the cleaning tools and the patch core; re-exported by `ms-tools` at its
  historical path `ms_tools::fill_polygon_spans`).
- `dilate_square`: square (Chebyshev) binary dilation with independent x/y radii, O(w*h) for any
  radius.
- `fill_enclosed`: hole filling of a binary mask — every unset pixel the mask fully encloses
  (4-connected background flooded from the border) becomes 255 (autoclean letter interiors, the
  area editor's «Заполнить обведённое»).
- `otsu_threshold`: the Otsu threshold of a `u8` sample set, `None` when no split exists.
- `upscale_replicate` / `downscale_box`: integer-factor pixel replication and box-average
  downscale of interleaved 1..=4-channel `u8` rasters; an exact (bit-for-bit) inverse pair.
- `rgba_over_white_to_rgb`: straight RGBA8 composited over opaque white into RGB8 (PDF image
  streams, JPEG saves).
- `straight_over_pixel` / `straight_rgba_over_rgba` / `straight_rgba_over_rgb`: the straight-RGBA8
  source-over rule (`f32`, the typing tab's historical bytes) per pixel and in place over RGBA8 /
  opaque RGB8 buffers.
- `squared_distance_to_mask` / `squared_distance_with_costs` + `EDT_COST_INF` / `EDT_MAX_DIMENSION`: the exact
  Euclidean (Felzenszwalb-Huttenlocher) squared distance transform in `f32`, over a `u8` mask or
  a sub-pixel seed-cost field (text-render glow / dry-media effects, region post-processing).
- `RasterError`: the typed buffer-shape / parameter error.
- `page_limits` (module): the one owner of the largest accepted page — `MAX_PAGE_SIDE_PX`,
  `MAX_PAGE_PIXELS`, `check_page_size` / `PageSizeError`.

Notes:
Level 0 crate: std + `thiserror` only, GUI-free and wasm-safe. Callers own output formats
(0/1, 0/255, in-place, `bool`) through thin adapters; the rules themselves live only here.
*/

#![warn(clippy::all)]
#![warn(clippy::pedantic)]

mod alpha;
mod distance;
mod fill;
mod morph;
mod otsu;
// A module, not item re-exports: callers name the owner (`ms_raster::page_limits::MAX_PAGE_PIXELS`).
pub mod page_limits;
mod polygon;
mod scale;

pub use alpha::{rgba_over_white_to_rgb, straight_over_pixel, straight_rgba_over_rgb, straight_rgba_over_rgba};
pub use distance::{EDT_COST_INF, EDT_MAX_DIMENSION, squared_distance_to_mask, squared_distance_with_costs};
pub use fill::fill_enclosed;
pub use morph::dilate_square;
pub use otsu::otsu_threshold;
pub use polygon::fill_polygon_spans;
pub use scale::{downscale_box, upscale_replicate};

/// Errors of the buffer-taking primitives in this crate.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RasterError {
    /// `len` does not equal `width * height`. Also returned when `width * height` overflows
    /// `usize`, since no buffer can have that length.
    #[error("raster buffer length {len} does not match {width}x{height}")]
    LengthMismatch {
        /// Declared width in pixels.
        width: usize,
        /// Declared height in pixels.
        height: usize,
        /// Actual buffer length in elements.
        len: usize,
    },
    /// `len` does not equal `width * height * channels` for an interleaved buffer. Also returned
    /// when that product overflows `usize`.
    #[error("raster buffer length {len} does not match {width}x{height} with {channels} channels")]
    InterleavedLengthMismatch {
        /// Declared width in pixels.
        width: usize,
        /// Declared height in pixels.
        height: usize,
        /// Declared interleaved channels per pixel.
        channels: usize,
        /// Actual buffer length in bytes.
        len: usize,
    },
    /// The channel count is outside the supported `1..=4`.
    #[error("unsupported channel count {channels}, expected 1..=4")]
    InvalidChannels {
        /// The rejected channel count.
        channels: usize,
    },
    /// The integer scale factor is zero.
    #[error("invalid scale factor {factor}, expected at least 1")]
    InvalidFactor {
        /// The rejected factor.
        factor: usize,
    },
    /// A box downscale was asked for a size that is not a multiple of the factor; the remainder
    /// is never cropped silently.
    #[error("raster size {width}x{height} is not divisible by the scale factor {factor}")]
    NotDivisible {
        /// Source width in pixels.
        width: usize,
        /// Source height in pixels.
        height: usize,
        /// The scale factor.
        factor: usize,
    },
    /// The scaled output size overflows `usize`.
    #[error("scaling {width}x{height} with {channels} channels by {factor} overflows the address space")]
    SizeOverflow {
        /// Source width in pixels.
        width: usize,
        /// Source height in pixels.
        height: usize,
        /// Interleaved channels per pixel.
        channels: usize,
        /// The scale factor.
        factor: usize,
    },
    /// An interleaved buffer of unknown size is not a whole number of `channels`-byte pixels.
    #[error("raster buffer length {len} is not a whole number of {channels}-byte pixels")]
    NotWholePixels {
        /// Actual buffer length in bytes.
        len: usize,
        /// Bytes per pixel the primitive expects.
        channels: usize,
    },
    /// Two interleaved buffers composited pixel for pixel hold different pixel counts.
    #[error("destination holds {dst} pixels but source holds {src}")]
    PixelCountMismatch {
        /// Pixels in the destination buffer.
        dst: usize,
        /// Pixels in the source buffer.
        src: usize,
    },
    /// A width or height exceeds the domain a primitive computes exactly in (the distance
    /// transform: `EDT_MAX_DIMENSION`, the exact-`f32` coordinate range).
    #[error("raster size {width}x{height} exceeds the supported {max} pixels per dimension")]
    DimensionTooLarge {
        /// Declared width in pixels.
        width: usize,
        /// Declared height in pixels.
        height: usize,
        /// The largest accepted width or height.
        max: usize,
    },
}
