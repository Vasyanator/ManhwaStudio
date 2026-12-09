/*
File: crates/ms-raster/src/page_limits.rs

Purpose:
The one owner of the largest page the application accepts: the per-side and total-pixel bounds
and the check every page producer (stitch planner) and page reader (the page decoder in
`ms_page_ops::page_decode`, text detection, region masks) applies.

Key items:
- `MAX_PAGE_SIDE_PX`: inclusive bound on a page's width and height (65535, the JPEG side limit,
  so every accepted page can still be saved as PNG and JPEG).
- `MAX_PAGE_PIXELS`: inclusive bound on `width * height` (200 M pixels; an RGBA8 buffer of that
  size is ~800 MB).
- `check_page_size()` / `PageSizeError`: the typed check.

Notes:
Pure numbers, no I/O and no `image` dependency, so it is reachable from level 0 / 1 crates
(`ms-text-detect`). Callers turn `PageSizeError` into their own user-facing message.
*/

/// Inclusive bound on either side of a page, in pixels. 65535 is the JPEG format's side limit.
pub const MAX_PAGE_SIDE_PX: u32 = 65_535;

/// Inclusive bound on a page's area, `width * height`, in pixels.
pub const MAX_PAGE_PIXELS: u64 = 200_000_000;

/// Why a page size is outside the accepted range. Every variant carries the rejected size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PageSizeError {
    /// The width or the height is zero.
    #[error("page size {width}x{height} has a zero side")]
    ZeroSide {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
    },
    /// The width or the height exceeds [`MAX_PAGE_SIDE_PX`].
    #[error("page size {width}x{height} exceeds the {max_side}-pixel side limit")]
    SideTooLarge {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// The bound, [`MAX_PAGE_SIDE_PX`].
        max_side: u32,
    },
    /// `width * height` exceeds [`MAX_PAGE_PIXELS`].
    #[error("page size {width}x{height} exceeds the {max_pixels}-pixel area limit")]
    TooManyPixels {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// The bound, [`MAX_PAGE_PIXELS`].
        max_pixels: u64,
    },
}

impl PageSizeError {
    /// The rejected `[width, height]`, whichever rule refused it.
    #[must_use]
    pub fn size(self) -> [u32; 2] {
        match self {
            Self::ZeroSide { width, height } | Self::SideTooLarge { width, height, .. } | Self::TooManyPixels { width, height, .. } => [width, height],
        }
    }
}

/// Checks a page size against the page limits.
///
/// Accepts exactly `1..=MAX_PAGE_SIDE_PX` per side with `width * height <= MAX_PAGE_PIXELS`.
///
/// # Errors
/// - [`PageSizeError::ZeroSide`] when a side is zero (checked first);
/// - [`PageSizeError::SideTooLarge`] when a side exceeds [`MAX_PAGE_SIDE_PX`];
/// - [`PageSizeError::TooManyPixels`] when the area exceeds [`MAX_PAGE_PIXELS`].
pub fn check_page_size(width: u32, height: u32) -> Result<(), PageSizeError> {
    if width == 0 || height == 0 {
        return Err(PageSizeError::ZeroSide { width, height });
    }
    if width > MAX_PAGE_SIDE_PX || height > MAX_PAGE_SIDE_PX {
        return Err(PageSizeError::SideTooLarge { width, height, max_side: MAX_PAGE_SIDE_PX });
    }
    // u32 * u32 always fits u64.
    if u64::from(width) * u64::from(height) > MAX_PAGE_PIXELS {
        return Err(PageSizeError::TooManyPixels { width, height, max_pixels: MAX_PAGE_PIXELS });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_have_the_decided_values() {
        assert_eq!(MAX_PAGE_SIDE_PX, 65_535);
        assert_eq!(MAX_PAGE_PIXELS, 200_000_000);
    }

    #[test]
    fn accepts_the_bounds_inclusively() {
        assert_eq!(check_page_size(1, 1), Ok(()));
        assert_eq!(check_page_size(MAX_PAGE_SIDE_PX, 1), Ok(()));
        assert_eq!(check_page_size(1, MAX_PAGE_SIDE_PX), Ok(()));
        // 20000 x 10000 is exactly the area bound; a 4000 x 34000 webtoon page is well inside.
        assert_eq!(check_page_size(20_000, 10_000), Ok(()));
        assert_eq!(check_page_size(4_000, 34_000), Ok(()));
    }

    #[test]
    fn rejects_each_rule_with_its_variant() {
        assert_eq!(check_page_size(0, 5), Err(PageSizeError::ZeroSide { width: 0, height: 5 }));
        assert_eq!(check_page_size(5, 0), Err(PageSizeError::ZeroSide { width: 5, height: 0 }));
        assert_eq!(check_page_size(1, 70_000), Err(PageSizeError::SideTooLarge { width: 1, height: 70_000, max_side: MAX_PAGE_SIDE_PX }));
        assert_eq!(check_page_size(MAX_PAGE_SIDE_PX + 1, 1), Err(PageSizeError::SideTooLarge { width: 65_536, height: 1, max_side: MAX_PAGE_SIDE_PX }));
        assert_eq!(check_page_size(20_001, 10_000), Err(PageSizeError::TooManyPixels { width: 20_001, height: 10_000, max_pixels: MAX_PAGE_PIXELS }));
        assert_eq!(check_page_size(u32::MAX, u32::MAX).map_err(PageSizeError::size), Err([u32::MAX, u32::MAX]));
    }
}
