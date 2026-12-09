/*
File: crates/ms-widgets/src/tiled_image/fit.rs

Purpose:
The one rule "scale an image size down so its long side fits a bound, keeping the aspect": the
size a bounded preview (image-bubble preview, character editor preview, ...) is decoded or
resized to before it is shown.

Key functions:
- `fit_within`: the bounded size, never upscaled, never a zero side

Notes:
Pure integer math (no float rounding), usable on workers. It lives here rather than in the
GUI-free `ms-raster` because its callers (`ms-canvas`, `ms-tabs-simple`) reach `ms-widgets` but
have no `ms-raster` edge.
*/

/// The size of a `width` x `height` image scaled DOWN (never up) so its long side is at most
/// `max_side`, aspect kept: each side becomes `side * max_side / long` rounded to nearest (ties
/// up) and at least 1. A size whose long side already fits is returned unchanged (a zero-sized
/// one included). `max_side` below 1 counts as 1; a bound above `u32::MAX` never limits.
#[must_use]
pub fn fit_within(width: u32, height: u32, max_side: usize) -> (u32, u32) {
    let long = width.max(height);
    let max_side = u32::try_from(max_side.max(1)).unwrap_or(u32::MAX);
    if long <= max_side {
        return (width, height);
    }
    let scale = |side: u32| -> u32 {
        let scaled = (u64::from(side) * u64::from(max_side) + u64::from(long) / 2) / u64::from(long);
        // `side <= long`, so `scaled <= max_side`, which fits u32; the fallback is unreachable.
        u32::try_from(scaled).unwrap_or(max_side).max(1)
    };
    (scale(width), scale(height))
}
