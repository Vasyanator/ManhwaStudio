/*
File: crates/ms-watermark/src/geometry.rs

Purpose:
Plain geometry and identity types shared by the library, the template maths and the store:
page identity (`PageKey`), a decoded-page rectangle (`PxRect`), the template window size
(`Frame`) and the light / dark background side (`PickBackground`, with its one
classification rule).

Notes:
All sizes are decoded-page pixels. `Frame` is validated by `Library::new` (non-zero sides, at
most `MAX_FRAME_SIDE`), so the element counts derived from a validated frame never overflow.
*/

use std::fmt;

/// Identity of one decoded page: an opaque chapter key chosen by the caller plus the page's
/// position in that chapter. Two copies are "the same copy" only within one `chapter`
/// (see `Library::offer`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PageKey {
    /// Opaque, lasting chapter identity (the engine only compares it for equality).
    pub chapter: String,
    /// Zero-based page position inside the chapter.
    pub page: u32,
}

/// An axis-aligned rectangle in decoded-page pixels: origin `(x, y)` (top-left) and size
/// `w × h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PxRect {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub w: u32,
    /// Height.
    pub h: u32,
}

/// Size of a template window (`w` columns × `h` rows). Fixed when a library is created and
/// immutable afterwards: every copy and every regression array of the library has this size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Frame {
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
    pub h: u32,
}

impl Frame {
    /// Number of pixels (`w · h`), or `None` when it does not fit `usize`. Never `None` for a
    /// frame `Library::new` accepted.
    #[must_use]
    pub fn pixel_count(self) -> Option<usize> {
        widen(self.w).checked_mul(widen(self.h))
    }

    /// Number of f64 / f32 values of one `h × w × 3` array (row-major `y, x, c`), or `None` on
    /// overflow. Never `None` for a frame `Library::new` accepted.
    #[must_use]
    pub fn value_count(self) -> Option<usize> {
        self.pixel_count()?.checked_mul(3)
    }
}

impl fmt::Display for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.w, self.h)
    }
}

/// Which side of the background range a copy (or a pick) lies on. The library needs copies on
/// both sides to separate the mark colour from its opacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PickBackground {
    /// Channel mean of the background above 128.
    Light,
    /// Channel mean of the background at most 128.
    Dark,
}

impl PickBackground {
    /// The one light / dark rule for a background colour: `Light` when the mean of its three
    /// channels is above 128 (`G:93-94`), otherwise `Dark`. A non-finite mean is `Dark`.
    #[must_use]
    pub fn from_background(bg: [f64; 3]) -> Self {
        if (bg[0] + bg[1] + bg[2]) / 3.0 > 128.0 { Self::Light } else { Self::Dark }
    }
}

// Every supported target has at least 32-bit pointers, so a `u32` always fits `usize`.
const _: () = assert!(usize::BITS >= 32);

/// Lossless `u32` -> `usize` (guarded by the compile-time assertion above).
#[must_use]
pub(crate) fn widen(value: u32) -> usize {
    // Lossless: `usize` has at least 32 bits on every target (asserted above).
    value as usize
}
