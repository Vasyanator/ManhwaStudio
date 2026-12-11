/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/removal/apply.rs

Purpose:
The ONE owner of a removal layer's final clean pixel and of the chunks «Применить в клин» writes.
A layer is an opaque cutout of the WORKING PAGE `P` (clean over source, taken by the job) with the
removal applied (`R(P)` on written pixels), drawn at alpha `keep`; applying writes exactly what is
seen: `lerp(P, R(P), keep / 255)`, opaque, on written pixels with `keep > 0`. No clean is put back
on top: the clean is already inside `P`.

Key structures:
- `PartPixels`: one layer part's pixels as the composer reads them (borrowed from a snapshot).
- `ApplyRefusal`: why a page was not written.

Key functions:
- `final_pixel()`: one overlay pixel of an applied layer.
- `compose_chunk()`: one page rect's chunk over the canvas overlay, every part composed in order.
- `clean_moved()` / `part_clean_moved()`: whether the live clean differs from the clean `P` was
  made from on a pixel the layer shows (the copy is then refused: writing the stale `P` would undo
  the user's newer clean edit).
- `page_fits()`: the size check before a write; `check_page()`: every pre-write check of a page.
- `excluded_copies()`: the copies left out because one of their pages is refused (a seam copy is
  applied whole or not at all).
- `chunk_work()`: the real pixel work of composing a page's chunks (the per-frame budget unit).

Notes:
- Pure, GUI-thread callers. The chunk of a rect is composed from EVERY part of the page that
  meets it, over the ORIGINAL overlay, so two overlapping rects carry identical pixels where they
  meet and the later layer wins (D4) whatever order the canvas writes them in.
- The live clean is the canvas's (or the model's) premultiplied overlay pixel; the job's clean is
  straight. `clean_moved` compares both premultiplied with a 2-level tolerance (the rounding of
  one premultiply), never by unpremultiplying (lossy at low alpha).
*/

use eframe::egui::{self, Color32};
use image::{RgbImage, RgbaImage};
use ms_watermark::PxRect;

/// Largest per-channel difference of two premultiplied clean pixels still counted as the same
/// clean (one premultiply rounding on either side).
const CLEAN_MOVED_TOL: u8 = 2;

/// Final overlay pixel of one area pixel of an applied layer: `restored` = `R(P)`, `page` = `P`
/// (the job's working page), `keep` `0..=255` (0 where the removal did not write).
///
/// `keep == 0` -> `None` (the overlay pixel stays as it is). Otherwise the OPAQUE
/// `round(lerp(P, R, keep / 255))`: exactly what the layer drawn at alpha `keep` over the page
/// shows while the live clean still makes `P` there (`part_clean_moved` refuses the copy
/// otherwise).
#[must_use]
pub(in crate::tools::watermark_templates) fn final_pixel(restored: [u8; 3], page: [u8; 3], keep: u8) -> Option<Color32> {
    match keep {
        0 => None,
        _ => {
            let t = f32::from(keep) / 255.0;
            let mix = |p: u8, o: u8| lerp_u8(p, o, t);
            Some(Color32::from_rgb(mix(page[0], restored[0]), mix(page[1], restored[1]), mix(page[2], restored[2])))
        }
    }
}

/// `round(p + (o − p)·t)` for `t` in `0..=1`.
fn lerp_u8(p: u8, o: u8, t: f32) -> u8 {
    // Exact: a convex mix of two u8 values, rounded and clamped to `0..=255`, fits `u8`.
    (f32::from(p) + (f32::from(o) - f32::from(p)) * t).round().clamp(0.0, 255.0) as u8
}

/// One layer part's pixels as `compose_chunk` reads them.
pub(super) struct PartPixels<'a> {
    /// The part on its page, decoded page px.
    pub(super) rect: PxRect,
    /// The area row of the part's first row.
    pub(super) area_row0: u32,
    /// Area width.
    pub(super) area_w: u32,
    /// Restored pixels `R(P)`, area coordinates.
    pub(super) restored: &'a RgbImage,
    /// Written set, area row-major.
    pub(super) written: &'a [bool],
    /// Keep mask (the layer's alpha), area row-major.
    pub(super) keep: &'a [u8],
    /// The job's working page `P`, area coordinates.
    pub(super) page: &'a RgbImage,
}

impl PartPixels<'_> {
    /// The keep of area pixel `(ax, ay)`: 0 where the removal did not write it.
    fn shown_keep(&self, ax: u32, ay: u32) -> u8 {
        let Some(index) = area_index(self.area_w, ax, ay) else { return 0 };
        if self.written.get(index).copied().unwrap_or(false) { self.keep.get(index).copied().unwrap_or(0) } else { 0 }
    }
}

/// The premultiplied pixel `(x, y)` of `overlay` (`None` or past its size = transparent).
fn overlay_pixel(overlay: Option<&egui::ColorImage>, x: u32, y: u32) -> Color32 {
    let Some(overlay) = overlay else { return Color32::TRANSPARENT };
    let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y)) else { return Color32::TRANSPARENT };
    if x >= overlay.size[0] || y >= overlay.size[1] {
        return Color32::TRANSPARENT;
    }
    overlay.pixels.get(y * overlay.size[0] + x).copied().unwrap_or(Color32::TRANSPARENT)
}

/// The chunk of `rect` (page px) of a page: the canvas overlay `overlay` (premultiplied; `None` =
/// transparent) inside `rect`, then every pixel some part of `parts` shows there (written,
/// `keep > 0`) replaced by its `final_pixel`, parts in order (a later part wins). Pixels outside
/// the overlay read as transparent.
#[must_use]
pub(super) fn compose_chunk(overlay: Option<&egui::ColorImage>, rect: PxRect, parts: &[PartPixels<'_>]) -> egui::ColorImage {
    let (Ok(w), Ok(h)) = (usize::try_from(rect.w), usize::try_from(rect.h)) else {
        return egui::ColorImage::filled([0, 0], Color32::TRANSPARENT);
    };
    let mut chunk = egui::ColorImage::filled([w, h], Color32::TRANSPARENT);
    for (cy, row) in (rect.y..).zip(chunk.pixels.chunks_mut(w.max(1))) {
        for (cx, pixel) in (rect.x..).zip(row.iter_mut()) {
            *pixel = overlay_pixel(overlay, cx, cy);
        }
    }
    for part in parts {
        let Some(meet) = intersect(rect, part.rect) else { continue };
        for py in meet.y..meet.y + meet.h {
            let ay = py - part.rect.y + part.area_row0;
            for px in meet.x..meet.x + meet.w {
                let ax = px - part.rect.x;
                let keep = part.shown_keep(ax, ay);
                let (Some(restored), Some(page)) = (part.restored.get_pixel_checked(ax, ay), part.page.get_pixel_checked(ax, ay)) else { continue };
                if let Some(value) = final_pixel(restored.0, page.0, keep)
                    && let Some(slot) = chunk_index(rect, w, px, py).and_then(|i| chunk.pixels.get_mut(i))
                {
                    *slot = value;
                }
            }
        }
    }
    chunk
}

/// Whether the live premultiplied clean pixel `live` differs from the straight clean pixel `job`
/// the working page was made from by more than `CLEAN_MOVED_TOL` in some premultiplied channel.
#[must_use]
pub(super) fn clean_moved(job: [u8; 4], live: Color32) -> bool {
    let job = Color32::from_rgba_unmultiplied(job[0], job[1], job[2], job[3]);
    job.to_array().iter().zip(live.to_array()).any(|(&a, b)| a.abs_diff(b) > CLEAN_MOVED_TOL)
}

/// Whether the live clean `live` (premultiplied page overlay; `None` = no clean) differs from the
/// job's clean `job` (straight, area coordinates; `None` = the area had none) on some pixel the
/// part shows (written, `keep > 0`). Pixels the layer does not show keep the live clean anyway.
#[must_use]
pub(super) fn part_clean_moved(part: &PartPixels<'_>, job: Option<&RgbaImage>, live: Option<&egui::ColorImage>) -> bool {
    (0..part.rect.h).any(|ry| {
        let ay = part.area_row0 + ry;
        (0..part.rect.w).any(|ax| {
            if part.shown_keep(ax, ay) == 0 {
                return false;
            }
            let job_px = job.and_then(|clean| clean.get_pixel_checked(ax, ay)).map_or([0; 4], |pixel| pixel.0);
            clean_moved(job_px, overlay_pixel(live, part.rect.x + ax, part.rect.y + ry))
        })
    })
}

/// Row-major index of area pixel `(x, y)` in an area `area_w` wide.
fn area_index(area_w: u32, x: u32, y: u32) -> Option<usize> {
    let index = u64::from(y) * u64::from(area_w) + u64::from(x);
    usize::try_from(index).ok()
}

/// Index of page pixel `(x, y)` in the chunk of `rect` (`w` wide).
fn chunk_index(rect: PxRect, w: usize, x: u32, y: u32) -> Option<usize> {
    let (dx, dy) = (usize::try_from(x - rect.x).ok()?, usize::try_from(y - rect.y).ok()?);
    dy.checked_mul(w)?.checked_add(dx)
}

/// The overlap of two rects, `None` when empty.
pub(super) fn intersect(a: PxRect, b: PxRect) -> Option<PxRect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.x.saturating_add(a.w).min(b.x.saturating_add(b.w));
    let y1 = a.y.saturating_add(a.h).min(b.y.saturating_add(b.h));
    (x1 > x0 && y1 > y0).then(|| PxRect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
}

/// Why «Применить в клин» did not write a page (its layers stay).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tools::watermark_templates) enum ApplyRefusal {
    /// The canvas or the clean model holds the page at another size than the one the layers were
    /// cut from (the write would rescale them).
    SizeMismatch { expected: [u32; 2], found: [usize; 2] },
    /// The canvas has not laid the page out yet (its size is unknown).
    NotLaidOut,
    /// The page had a clean when the removal ran, but neither the canvas nor the model holds it now
    /// (it was never loaded): writing would replace it with the patches alone.
    CleanNotLoaded,
    /// The page's layers were cut from pages of different sizes (the page changed between runs).
    MixedSizes,
    /// The canvas wrote `written` of `total` rects (`0`: nothing changed; otherwise the written
    /// rects are one undo step and the page's layers stay).
    Write { written: usize, total: usize },
}

impl std::fmt::Display for ApplyRefusal {
    /// Diagnostic (English) text for log lines; the panel localizes.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SizeMismatch { expected, found } => write!(f, "page is {}x{} on the canvas, the layers were cut at {}x{}", found[0], found[1], expected[0], expected[1]),
            Self::NotLaidOut => write!(f, "the canvas has not laid the page out"),
            Self::CleanNotLoaded => write!(f, "the page's clean is not loaded"),
            Self::MixedSizes => write!(f, "the page's layers were cut at different page sizes"),
            Self::Write { written, total } => write!(f, "the canvas wrote {written} of {total} rects"),
        }
    }
}

/// Size check before a write (the canvas and the model would RESCALE a chunk into a page of
/// another size, tools/patch precedent): the size the canvas writes at (`canvas_size` = its overlay
/// size, else its layout size) must be known and equal `page_size`, and the model's remembered size
/// `model_size`, when known, too.
///
/// # Errors
/// `ApplyRefusal::NotLaidOut` without a canvas size, `ApplyRefusal::SizeMismatch` for a size that
/// differs.
pub(super) fn page_fits(page_size: [u32; 2], model_size: Option<[usize; 2]>, canvas_size: Option<[usize; 2]>) -> Result<(), ApplyRefusal> {
    let expected = page_size.map(|side| usize::try_from(side).unwrap_or(usize::MAX));
    let canvas = canvas_size.ok_or(ApplyRefusal::NotLaidOut)?;
    for found in std::iter::once(canvas).chain(model_size) {
        if found != expected {
            return Err(ApplyRefusal::SizeMismatch { expected: page_size, found });
        }
    }
    Ok(())
}

/// What the GUI knows about a page before writing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PageFacts {
    /// The clean model's remembered size of the page.
    pub(super) model_size: Option<[usize; 2]>,
    /// The size the canvas writes at: its overlay size, else its layout size.
    pub(super) canvas_size: Option<[usize; 2]>,
    /// The canvas or the model holds the page's clean pixels.
    pub(super) clean_held: bool,
}

/// One part as `check_page` sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PartFacts {
    /// The decoded size of the page the part was cut from.
    pub(super) page_size: [u32; 2],
    /// `AreaPart::clean_pixels`.
    pub(super) clean_pixels: bool,
}

/// Every check before a page is written, in order: the parts agree on the page size
/// (`MixedSizes`), a page whose clean held real pixels when the removal ran is held by the canvas
/// or the model (`CleanNotLoaded`), the sizes fit (`page_fits`). `parts` must not be empty.
///
/// # Errors
/// The first refusal found.
pub(super) fn check_page(parts: &[PartFacts], facts: PageFacts) -> Result<(), ApplyRefusal> {
    let page_size = parts.first().map_or([0, 0], |part| part.page_size);
    if parts.iter().any(|part| part.page_size != page_size) {
        return Err(ApplyRefusal::MixedSizes);
    }
    if !facts.clean_held && parts.iter().any(|part| part.clean_pixels) {
        return Err(ApplyRefusal::CleanNotLoaded);
    }
    page_fits(page_size, facts.model_size, facts.canvas_size)
}

/// The copies an apply leaves out: every copy with a part on a `refused` page (`copies` = each
/// copy's pages). A seam copy is therefore never written on one page while its other page keeps
/// its layer.
pub(super) fn excluded_copies<K: Clone + Eq + std::hash::Hash>(copies: &[(K, Vec<usize>)], refused: &std::collections::BTreeSet<usize>) -> std::collections::HashSet<K> {
    copies.iter().filter(|(_, pages)| pages.iter().any(|page| refused.contains(page))).map(|(key, _)| key.clone()).collect()
}

/// The pixel work of composing one chunk per rect of `rects` over all of them (`compose_chunk`):
/// per chunk its own pixels plus the pixels of every rect meeting it.
#[must_use]
pub(super) fn chunk_work(rects: &[PxRect]) -> u64 {
    rects
        .iter()
        .map(|chunk| {
            let own = u64::from(chunk.w) * u64::from(chunk.h);
            let parts: u64 = rects.iter().filter_map(|part| intersect(*chunk, *part)).map(|meet| u64::from(meet.w) * u64::from(meet.h)).sum();
            own + parts
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: [u8; 3] = [200, 100, 50];
    const P: [u8; 3] = [10, 20, 30];

    #[test]
    fn the_final_pixel_is_the_seen_blend_of_the_page_and_the_removal_opaque() {
        assert_eq!(final_pixel(R, P, 255), Some(Color32::from_rgb(200, 100, 50)), "keep 255: the restore");
        assert_eq!(final_pixel(R, P, 0), None, "keep 0: the overlay stays");
        let half = final_pixel(R, P, 128).expect("shown");
        assert_eq!(half.a(), 255, "always opaque");
        assert_eq!(half, Color32::from_rgb(105, 60, 40), "round(lerp(P, R, 128/255))");
    }

    /// Unpremultiplied colour of `overlay` composited over an opaque `base`, as the screen shows it.
    fn over(base: [f32; 3], overlay: Color32) -> [f32; 3] {
        let [r, g, b, a] = overlay.to_srgba_unmultiplied();
        let a = f32::from(a) / 255.0;
        [r, g, b].iter().zip(base).map(|(&c, b)| f32::from(c) * a + b * (1.0 - a)).collect::<Vec<_>>().try_into().expect("three channels")
    }

    /// The display (the layer `R` at alpha `keep` over the page and its unchanged clean, which
    /// show `P`) and the applied overlay over the page agree within rounding for keep 0 / 37 / 128
    /// / 255 and a clean absent, translucent or opaque (each makes its own `P`).
    #[test]
    fn display_over_the_page_equals_the_applied_pixel_over_the_page() {
        let source = [10u8, 20, 30];
        for clean in [[0u8; 4], [90, 30, 200, 77], [250, 250, 250, 255]] {
            let page = ms_raster::straight_over_pixel([source[0], source[1], source[2], 255], clean);
            let page = [page[0], page[1], page[2]];
            let live = Color32::from_rgba_unmultiplied(clean[0], clean[1], clean[2], clean[3]);
            let page_and_clean = over(source.map(f32::from), live);
            for keep in [0u8, 37, 128, 255] {
                let display = Color32::from_rgba_unmultiplied(R[0], R[1], R[2], keep);
                let shown = over(page_and_clean, display);
                let applied = final_pixel(R, page, keep).map_or(page_and_clean, |pixel| over(source.map(f32::from), pixel));
                for c in 0..3 {
                    assert!((shown[c] - applied[c]).abs() <= 2.0, "clean {clean:?} keep {keep}: {shown:?} vs {applied:?}");
                }
            }
        }
    }

    #[test]
    fn a_moved_clean_is_detected_on_shown_pixels_only() {
        assert!(!clean_moved([0; 4], Color32::TRANSPARENT));
        assert!(!clean_moved([90, 30, 200, 77], Color32::from_rgba_unmultiplied(90, 30, 200, 77)), "the same clean");
        assert!(!clean_moved([255, 255, 255, 1], Color32::from_rgba_unmultiplied(0, 0, 0, 1)), "below the tolerance at alpha 1");
        assert!(clean_moved([0; 4], Color32::WHITE), "painted since");
        assert!(clean_moved([255, 255, 255, 255], Color32::TRANSPARENT), "erased since");
        let restored = RgbImage::new(2, 1);
        let page = RgbImage::new(2, 1);
        // Pixel 0 shown, pixel 1 not written.
        let part = PartPixels { rect: rect(5, 0, 2, 1), area_row0: 0, area_w: 2, restored: &restored, written: &[true, false], keep: &[255, 255], page: &page };
        let job = RgbaImage::new(2, 1);
        let mut live = egui::ColorImage::filled([8, 1], Color32::TRANSPARENT);
        assert!(!part_clean_moved(&part, Some(&job), Some(&live)));
        live.pixels[6] = Color32::WHITE; // area pixel 1: not written, its clean stays anyway
        assert!(!part_clean_moved(&part, Some(&job), Some(&live)), "an unshown pixel does not count");
        live.pixels[5] = Color32::WHITE;
        assert!(part_clean_moved(&part, None, Some(&live)), "a shown pixel painted since");
        let hidden = PartPixels { keep: &[0, 0], ..part };
        assert!(!part_clean_moved(&hidden, None, Some(&live)), "keep 0: the brush restored the original there");
    }

    fn rect(x: u32, y: u32, w: u32, h: u32) -> PxRect {
        PxRect { x, y, w, h }
    }

    #[test]
    fn a_chunk_keeps_the_overlay_outside_the_parts_and_the_later_part_wins() {
        let overlay = egui::ColorImage::filled([10, 10], Color32::from_rgba_premultiplied(40, 40, 40, 128));
        let restored_a = RgbImage::from_pixel(4, 4, image::Rgb([200, 0, 0]));
        let restored_b = RgbImage::from_pixel(4, 4, image::Rgb([0, 200, 0]));
        let page = RgbImage::from_pixel(4, 4, image::Rgb([9, 9, 9]));
        let mut written_b = vec![true; 16];
        written_b[0] = false; // (0, 0) of B = page (3, 3): B leaves it, A's value must stay.
        let keep = vec![255u8; 16];
        let a = PartPixels { rect: rect(1, 1, 4, 4), area_row0: 0, area_w: 4, restored: &restored_a, written: &[true; 16], keep: &keep, page: &page };
        let b = PartPixels { rect: rect(3, 3, 4, 4), area_row0: 0, area_w: 4, restored: &restored_b, written: &written_b, keep: &keep, page: &page };
        let parts = [a, b];
        let chunk_a = compose_chunk(Some(&overlay), rect(1, 1, 4, 4), &parts);
        let chunk_b = compose_chunk(Some(&overlay), rect(3, 3, 4, 4), &parts);
        let at = |chunk: &egui::ColorImage, r: PxRect, x: u32, y: u32| chunk.pixels[usize::try_from((y - r.y) * r.w + (x - r.x)).expect("small")];
        let a_px = final_pixel([200, 0, 0], [9, 9, 9], 255).expect("written");
        let b_px = final_pixel([0, 200, 0], [9, 9, 9], 255).expect("written");
        assert_eq!(at(&chunk_a, rect(1, 1, 4, 4), 1, 1), a_px);
        assert_eq!(at(&chunk_a, rect(1, 1, 4, 4), 4, 4), b_px, "the later part wins on overlap");
        assert_eq!(at(&chunk_b, rect(3, 3, 4, 4), 4, 4), b_px, "both chunks agree where they meet");
        assert_eq!(at(&chunk_a, rect(1, 1, 4, 4), 3, 3), a_px, "a pixel B does not write keeps A's value");
        assert_eq!(at(&chunk_b, rect(3, 3, 4, 4), 3, 3), a_px, "…in B's chunk too");
        assert_eq!(at(&chunk_b, rect(3, 3, 4, 4), 6, 6), b_px);
        let no_overlay = compose_chunk(None, rect(0, 0, 2, 2), &[]);
        assert!(no_overlay.pixels.iter().all(|&p| p == Color32::TRANSPARENT), "no overlay, no part: transparent");
        let outside = compose_chunk(Some(&overlay), rect(8, 8, 4, 4), &[]);
        assert_eq!(outside.pixels[0], overlay.pixels[0]);
        assert_eq!(outside.pixels[15], Color32::TRANSPARENT, "past the overlay reads transparent");
    }

    #[test]
    fn a_page_fits_only_at_its_own_size() {
        assert_eq!(page_fits([10, 20], None, Some([10, 20])), Ok(()));
        assert_eq!(page_fits([10, 20], Some([10, 20]), Some([10, 20])), Ok(()));
        assert_eq!(page_fits([10, 20], None, None), Err(ApplyRefusal::NotLaidOut));
        assert_eq!(page_fits([10, 20], None, Some([20, 40])), Err(ApplyRefusal::SizeMismatch { expected: [10, 20], found: [20, 40] }));
        assert_eq!(page_fits([10, 20], Some([11, 20]), Some([10, 20])), Err(ApplyRefusal::SizeMismatch { expected: [10, 20], found: [11, 20] }), "the model's remembered size counts too");
    }

    #[test]
    fn every_refusal_class_comes_from_check_page() {
        let fine = PageFacts { model_size: Some([10, 20]), canvas_size: Some([10, 20]), clean_held: true };
        let part = PartFacts { page_size: [10, 20], clean_pixels: true };
        assert_eq!(check_page(&[part], fine), Ok(()));
        assert_eq!(check_page(&[part, PartFacts { page_size: [10, 30], clean_pixels: false }], fine), Err(ApplyRefusal::MixedSizes));
        assert_eq!(check_page(&[part], PageFacts { clean_held: false, ..fine }), Err(ApplyRefusal::CleanNotLoaded), "real clean pixels nobody holds now");
        assert_eq!(check_page(&[PartFacts { clean_pixels: false, ..part }], PageFacts { clean_held: false, model_size: None, ..fine }), Ok(()), "a transparent or undecodable clean holds nothing to lose");
        assert_eq!(check_page(&[part], PageFacts { canvas_size: None, ..fine }), Err(ApplyRefusal::NotLaidOut));
        assert_eq!(check_page(&[part], PageFacts { canvas_size: Some([5, 5]), ..fine }), Err(ApplyRefusal::SizeMismatch { expected: [10, 20], found: [5, 5] }));
    }

    /// Page 3 passes, page 4 is refused for each pre-write class: the seam copy on pages 3 / 4 is
    /// left out of BOTH pages, the copy wholly on page 3 still applies.
    #[test]
    fn a_seam_copy_whose_other_page_is_refused_is_left_out_of_both() {
        let fine = PageFacts { model_size: None, canvas_size: Some([10, 20]), clean_held: true };
        let part = PartFacts { page_size: [10, 20], clean_pixels: true };
        let refusals = [
            vec![part, PartFacts { page_size: [10, 21], clean_pixels: false }],
            vec![part],
            vec![part],
            vec![part],
        ];
        let facts = [fine, PageFacts { clean_held: false, ..fine }, PageFacts { canvas_size: None, ..fine }, PageFacts { canvas_size: Some([1, 1]), ..fine }];
        for (parts, facts) in refusals.iter().zip(facts) {
            let refusal = check_page(parts, facts).expect_err("page 4 is refused");
            assert_eq!(check_page(&[part], fine), Ok(()), "page 3 passes");
            let refused: std::collections::BTreeSet<usize> = [4].into();
            let copies = [("seam", vec![3, 4]), ("page3", vec![3]), ("page5", vec![5])];
            let excluded = excluded_copies(&copies, &refused);
            assert_eq!(excluded, ["seam"].into(), "{refusal:?}: the seam copy stays whole");
        }
    }

    #[test]
    fn chunk_work_counts_the_overlaps() {
        assert_eq!(chunk_work(&[rect(0, 0, 4, 4)]), 32, "own pixels + itself as a part");
        assert_eq!(chunk_work(&[rect(0, 0, 4, 4), rect(10, 10, 2, 2)]), 32 + 8);
        assert_eq!(chunk_work(&[rect(0, 0, 4, 4), rect(2, 2, 4, 4)]), 2 * (16 + 16 + 4));
    }

    #[test]
    fn rects_intersect() {
        assert_eq!(intersect(rect(0, 0, 4, 4), rect(2, 2, 4, 4)), Some(rect(2, 2, 2, 2)));
        assert_eq!(intersect(rect(0, 0, 2, 2), rect(2, 0, 2, 2)), None);
    }
}
