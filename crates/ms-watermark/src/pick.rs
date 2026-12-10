/*
File: crates/ms-watermark/src/pick.rs

Purpose:
The rules for one user pick (a rectangle dragged around one copy of the mark): its validity on
the page (inside, `MIN_PICK_SIDE..=MAX_PICK_SIDE` per side), its background side (light /
dark, from the border-ring median), and the context rectangle a build needs cut around it.
The cleaning tool never re-derives any of these.

Main items:
- `classify_pick`: per-channel median of the `BORDER_RING_PX` ring, then
  `PickBackground::from_background` (deviation from the prototype's `crop[0, 0]`, `G:92`).
- `validate_pick_rect`, `pick_context_rect`, `PickError`.
- `ring_background`: the ring median itself (also the pick background of `build_initial`).

Notes:
The context margin follows from the build's geometry (explore-algo S1.3-S1.5): a pick's window
starts at most `FRAME_MARGIN` before the reference's mark box, shifted by the crop alignment
(±`ALIGN_SEARCH`) and the re-alignment (±`REALIGN_LIGHT`, the larger of the two), and it may
be as large as the largest pick plus the margins. Growing every side by
`(largest pick side − own side) + ALIGN_SEARCH + REALIGN_LIGHT + FRAME_MARGIN` covers every
window position a build can read.
*/

use image::RgbImage;

use crate::constants::{ALIGN_SEARCH, BORDER_RING_PX, FRAME_MARGIN, MAX_PICK_SIDE, MIN_PICK_SIDE, REALIGN_LIGHT};
use crate::geometry::{PickBackground, PxRect};
use crate::median::channel_medians;

/// A borrowed pick crop: the dragged rectangle's pixels, decoded-page px.
#[derive(Debug, Clone, Copy)]
pub struct PickCrop<'a> {
    /// The crop pixels.
    pub rgb: &'a RgbImage,
}

/// Why a pick rectangle or crop is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PickError {
    /// The rectangle does not lie fully inside its page.
    #[error("the pick rectangle is not inside the page")]
    OutsidePage,
    /// A side is below [`MIN_PICK_SIDE`].
    #[error("the pick is {w}x{h} px, each side must be at least {min} px")]
    TooSmall {
        /// Width of the pick.
        w: u32,
        /// Height of the pick.
        h: u32,
        /// The minimum side.
        min: u32,
    },
    /// A side is above [`MAX_PICK_SIDE`].
    #[error("the pick is {w}x{h} px, each side must be at most {max} px")]
    TooLarge {
        /// Width of the pick.
        w: u32,
        /// Height of the pick.
        h: u32,
        /// The maximum side.
        max: u32,
    },
}

/// Checks a pick's size: each side within `MIN_PICK_SIDE..=MAX_PICK_SIDE`.
fn check_size(w: u32, h: u32) -> Result<(), PickError> {
    if w < MIN_PICK_SIDE || h < MIN_PICK_SIDE {
        return Err(PickError::TooSmall { w, h, min: MIN_PICK_SIDE });
    }
    if w > MAX_PICK_SIDE || h > MAX_PICK_SIDE {
        return Err(PickError::TooLarge { w, h, max: MAX_PICK_SIDE });
    }
    Ok(())
}

/// The light / dark side of a pick crop: the per-channel median of its `BORDER_RING_PX` wide
/// border ring, classified by [`PickBackground::from_background`].
///
/// # Errors
/// [`PickError::TooSmall`] / [`PickError::TooLarge`] when the crop's size is not a valid pick
/// size.
pub fn classify_pick(crop: &RgbImage) -> Result<PickBackground, PickError> {
    check_size(crop.width(), crop.height())?;
    Ok(PickBackground::from_background(ring_background(crop)))
}

/// The per-channel median of the `BORDER_RING_PX` wide border ring of `crop` (the whole crop
/// when it is thinner than two rings). `[0.0; 3]` for an empty crop.
#[must_use]
pub(crate) fn ring_background(crop: &RgbImage) -> [f64; 3] {
    let (w, h) = crop.dimensions();
    let in_ring = |x: u32, y: u32| x < BORDER_RING_PX || y < BORDER_RING_PX || x + BORDER_RING_PX >= w || y + BORDER_RING_PX >= h;
    channel_medians(crop.enumerate_pixels().filter(|&(x, y, _)| in_ring(x, y)).map(|(_, _, pixel)| &pixel.0)).unwrap_or([0.0; 3])
}

/// Checks that `rect` lies inside a `page_w × page_h` page and has a valid pick size.
///
/// # Errors
/// [`PickError::OutsidePage`] first, then [`PickError::TooSmall`] / [`PickError::TooLarge`].
pub fn validate_pick_rect(rect: PxRect, page_w: u32, page_h: u32) -> Result<(), PickError> {
    let right = rect.x.checked_add(rect.w).ok_or(PickError::OutsidePage)?;
    let bottom = rect.y.checked_add(rect.h).ok_or(PickError::OutsidePage)?;
    if right > page_w || bottom > page_h {
        return Err(PickError::OutsidePage);
    }
    check_size(rect.w, rect.h)
}

/// The rectangle a build needs cut around pick `index` of `rects` (all picks of the build, in
/// build order): the pick grown on every side by `(largest pick side − own side) +
/// ALIGN_SEARCH + REALIGN_LIGHT + FRAME_MARGIN` per axis, clamped to the `page_w × page_h`
/// page of that pick. The caller cuts exactly this (or a larger) rectangle as
/// `PickInput::context`.
///
/// # Errors
/// [`PickError::OutsidePage`] for an `index` out of range or a pick outside its page, the
/// size errors of [`validate_pick_rect`] otherwise.
pub fn pick_context_rect(rects: &[PxRect], index: usize, page_w: u32, page_h: u32) -> Result<PxRect, PickError> {
    let rect = *rects.get(index).ok_or(PickError::OutsidePage)?;
    validate_pick_rect(rect, page_w, page_h)?;
    let slack = ALIGN_SEARCH + REALIGN_LIGHT + FRAME_MARGIN;
    let max_w = rects.iter().map(|r| r.w).max().unwrap_or(rect.w).max(rect.w);
    let max_h = rects.iter().map(|r| r.h).max().unwrap_or(rect.h).max(rect.h);
    // `max_w >= rect.w` (it includes the pick itself) and every term is at most a few
    // thousand for sides validated or bounded by `u32` page sizes, so the saturating ops only
    // guard against absurd foreign rectangles.
    let grow_x = (max_w - rect.w).saturating_add(slack);
    let grow_y = (max_h - rect.h).saturating_add(slack);
    let x0 = rect.x.saturating_sub(grow_x);
    let y0 = rect.y.saturating_sub(grow_y);
    let x1 = rect.x.saturating_add(rect.w).saturating_add(grow_x).min(page_w);
    let y1 = rect.y.saturating_add(rect.h).saturating_add(grow_y).min(page_h);
    Ok(PxRect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dark_corner_dot_does_not_make_a_light_crop_dark() {
        let mut crop = RgbImage::from_pixel(60, 60, image::Rgb([250, 250, 250]));
        crop.put_pixel(0, 0, image::Rgb([0, 0, 0]));
        assert_eq!(classify_pick(&crop), Ok(PickBackground::Light));
        let dark = RgbImage::from_pixel(60, 60, image::Rgb([10, 10, 10]));
        assert_eq!(classify_pick(&dark), Ok(PickBackground::Dark));
    }

    #[test]
    fn pick_rects_are_checked_for_page_and_size() {
        let ok = PxRect { x: 10, y: 10, w: 60, h: 60 };
        assert_eq!(validate_pick_rect(ok, 100, 100), Ok(()));
        assert_eq!(validate_pick_rect(ok, 69, 100), Err(PickError::OutsidePage));
        assert_eq!(validate_pick_rect(PxRect { x: u32::MAX, ..ok }, 100, 100), Err(PickError::OutsidePage));
        assert_eq!(validate_pick_rect(PxRect { w: 49, ..ok }, 100, 100), Err(PickError::TooSmall { w: 49, h: 60, min: MIN_PICK_SIDE }));
        assert_eq!(validate_pick_rect(PxRect { x: 0, y: 0, w: 1025, h: 60 }, 2000, 2000), Err(PickError::TooLarge { w: 1025, h: 60, max: MAX_PICK_SIDE }));
        assert_eq!(classify_pick(&RgbImage::new(10, 60)), Err(PickError::TooSmall { w: 10, h: 60, min: MIN_PICK_SIDE }));
    }

    #[test]
    fn the_context_covers_the_largest_pick_plus_the_search_slack_and_is_clamped() {
        let rects = [PxRect { x: 500, y: 500, w: 100, h: 80 }, PxRect { x: 300, y: 30, w: 60, h: 60 }];
        let slack = ALIGN_SEARCH + REALIGN_LIGHT + FRAME_MARGIN;
        assert_eq!(pick_context_rect(&rects, 0, 2000, 2000), Ok(PxRect { x: 500 - slack, y: 500 - slack, w: 100 + 2 * slack, h: 80 + 2 * slack }));
        // The smaller pick grows by the size difference too; the top is clamped at 0.
        let context = pick_context_rect(&rects, 1, 400, 2000).expect("valid pick");
        assert_eq!(context, PxRect { x: 300 - 40 - slack, y: 0, w: 400 - (300 - 40 - slack), h: 30 + 60 + 20 + slack });
        assert_eq!(pick_context_rect(&rects, 2, 2000, 2000), Err(PickError::OutsidePage));
    }
}
