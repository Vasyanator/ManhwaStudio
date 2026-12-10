/*
File: crates/ms-watermark/src/grow.rs

Purpose:
Library growth from search results (`F:191-199`): the pool copies are offered flattest first
(`flat_std` ascending, so the capped groups fill with the cleanest copies), each with its
outside-median background; `NotFlat` copies are only reported. One pass, not iterated.

Notes:
- At most `MAX_POOL` pool copies (the flattest) are offered; the rest are dropped unreported
  (their number is `found − offers − not_flat`). The caller bounds memory by what it keeps per
  page; this cap only bounds the offer work.
- All-or-nothing: every pool copy is checked against the library frame and the background
  range BEFORE the first offer, so an error leaves the library unchanged.
*/

use crate::constants::MAX_POOL;
use crate::geometry::Frame;
use crate::library::{CopyWindow, Library, LibraryError, OfferOutcome, RefKind};
use crate::search::{FoundCopy, FoundVerdict};

/// What [`grow`] did.
#[derive(Debug, Clone)]
pub struct GrowthReport {
    /// Every offered pool copy (its window taken) with the library's answer, in offer order.
    pub offers: Vec<(FoundCopy, OfferOutcome)>,
    /// The copies whose surroundings were not flat enough (never offered).
    pub not_flat: Vec<FoundCopy>,
}

/// Offers the pool copies of `found` to `library`, flattest first (see the file header).
///
/// # Errors
/// [`LibraryError::FrameMismatch`] when a pool copy's window is missing or has another size
/// than the frame, [`LibraryError::BadBackground`] for an invalid background; the library is
/// then unchanged.
pub fn grow(library: &mut Library, found: Vec<FoundCopy>) -> Result<GrowthReport, LibraryError> {
    let (mut pool, not_flat): (Vec<FoundCopy>, Vec<FoundCopy>) = found.into_iter().partition(|copy| match copy.verdict {
        FoundVerdict::Pool => true,
        FoundVerdict::NotFlat => false,
    });
    // Stable: equal flatness keeps the scan order.
    pool.sort_by(|a, b| a.flat_std.total_cmp(&b.flat_std));
    pool.truncate(MAX_POOL);
    let expected = library.frame();
    for copy in &pool {
        let got = copy.window.as_ref().map_or(Frame { w: 0, h: 0 }, |w| Frame { w: w.width(), h: w.height() });
        if got != expected {
            return Err(LibraryError::FrameMismatch { expected, got });
        }
        if !copy.bg.iter().all(|v| v.is_finite() && (0.0..=255.0).contains(v)) {
            return Err(LibraryError::BadBackground { bg: copy.bg });
        }
    }
    let mut offers = Vec::with_capacity(pool.len());
    for mut copy in pool {
        let window = copy.window.take().unwrap_or_default();
        let outcome = library.offer(CopyWindow { key: copy.key.clone(), x: copy.x, y: copy.y, kind: RefKind::Auto, window, bg: copy.bg })?;
        offers.push((copy, outcome));
    }
    Ok(GrowthReport { offers, not_flat })
}

#[cfg(test)]
mod tests;
