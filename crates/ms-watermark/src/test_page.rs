/*
File: crates/ms-watermark/src/test_page.rs

Purpose:
Synthetic PAGES for the build and search tests (tests only): a procedural mark in the
`test_fixture` frame (60 × 40, 6 px clear margin) composited over whatever the page holds at
that place, `round(m + (1 − a)·page)`, on a 690 px wide page with flat patches and a textured
patch. No noise: the margins of every copy are exact, so the estimated opacity outside the
mark is exactly 0 and the masks are predictable.

The mark is a box with a smooth opacity (0.21-0.35), a light fill and a 2 px dark outline,
not the fixture's single-colour stripes. The dark-pick re-alignment chooses the SMOOTHEST
opacity estimate (`G:157-168`); with two background levels a misaligned copy blends two shifted
opacity maps, which is never rougher when the mark colour is uniform (triangle inequality), so
the criterion needs a mark of mixed colour, as real marks with an outline are.

Layout of `standard_page` (window origins, `[x, y]`):
- `W0` (100, 60), `W1` (400, 60), `W2` (100, 700): white 250;
- `B` (450, 320) on a black (6) patch, `C` (120, 320) on a [111, 64, 64] patch;
- `T` (450, 560) on a checker texture.
*/

use image::{Rgb, RgbImage};

use crate::geometry::{PageKey, PxRect};
use crate::initial::PickInput;
use crate::pick::pick_context_rect;
use crate::test_fixture::FRAME;

/// Page width of the synthetic pages (the golden chapters' width).
pub(crate) const PAGE_W: u32 = 690;
/// Page height of `standard_page`.
pub(crate) const PAGE_H: u32 = 800;
/// The white of the pages.
pub(crate) const WHITE: [u8; 3] = [250, 250, 250];
/// The black patch.
pub(crate) const BLACK: [u8; 3] = [6, 6, 6];
/// The coloured patch.
pub(crate) const COLOURED: [u8; 3] = [111, 64, 64];

pub(crate) const W0: [i64; 2] = [100, 60];
pub(crate) const W1: [i64; 2] = [400, 60];
pub(crate) const W2: [i64; 2] = [100, 700];
pub(crate) const B: [i64; 2] = [450, 320];
pub(crate) const C: [i64; 2] = [120, 320];
pub(crate) const T: [i64; 2] = [450, 560];

/// Clear margin of the mark inside the frame.
const MARGIN: u32 = 6;

/// True opacity of window pixel `(x, y)`, channel `c`: 0 in the margin, a smooth bump of
/// 0.21-0.35 (slightly different per channel) inside.
pub(crate) fn page_alpha(x: u32, y: u32, channel: usize) -> f64 {
    if x < MARGIN || y < MARGIN || x >= FRAME.w - MARGIN || y >= FRAME.h - MARGIN {
        return 0.0;
    }
    let u = f64::from(x - MARGIN) / f64::from(FRAME.w - 2 * MARGIN - 1);
    let v = f64::from(y - MARGIN) / f64::from(FRAME.h - 2 * MARGIN - 1);
    let bump = (std::f64::consts::PI * u).sin() * (std::f64::consts::PI * v).sin();
    0.35 * (0.6 + 0.4 * bump) * [1.0, 0.97, 0.94][channel]
}

/// True premultiplied mark colour of window pixel `(x, y)`, channel `c`: a dark outline in the
/// 2 px border of the mark box, a light fill inside.
pub(crate) fn page_mark(x: u32, y: u32, channel: usize) -> f64 {
    let outline = x < MARGIN + 2 || y < MARGIN + 2 || x + MARGIN + 2 >= FRAME.w || y + MARGIN + 2 >= FRAME.h;
    let colour = if outline { [40.0, 40.0, 40.0] } else { [220.0, 216.0, 212.0] };
    page_alpha(x, y, channel) * colour[channel]
}

/// A flat page.
pub(crate) fn flat_page(w: u32, h: u32, colour: [u8; 3]) -> RgbImage {
    RgbImage::from_pixel(w, h, Rgb(colour))
}

/// Fills a rectangle (clipped to the page).
pub(crate) fn fill(page: &mut RgbImage, rect: PxRect, colour: [u8; 3]) {
    for y in rect.y..(rect.y + rect.h).min(page.height()) {
        for x in rect.x..(rect.x + rect.w).min(page.width()) {
            page.put_pixel(x, y, Rgb(colour));
        }
    }
}

/// A 4 px checker texture of 100 / 160 grey in a rectangle.
fn texture(page: &mut RgbImage, rect: PxRect) {
    for y in rect.y..rect.y + rect.h {
        for x in rect.x..rect.x + rect.w {
            let v = if (x / 4 + y / 4) % 2 == 0 { 100 } else { 160 };
            page.put_pixel(x, y, Rgb([v, v, v]));
        }
    }
}

/// Composites the mark with its window origin at `origin` (may lie partly off the page; the
/// off-page part is dropped). `pattern` selects the mark: `true` = the fixture mark, `false` =
/// a different mark (a cross of the same opacity).
pub(crate) fn paste(page: &mut RgbImage, origin: [i64; 2], pattern: bool) {
    for wy in 0..FRAME.h {
        for wx in 0..FRAME.w {
            let (Ok(px), Ok(py)) = (u32::try_from(origin[0] + i64::from(wx)), u32::try_from(origin[1] + i64::from(wy))) else { continue };
            if px >= page.width() || py >= page.height() {
                continue;
            }
            let under = page.get_pixel(px, py).0;
            let out = std::array::from_fn(|c| {
                let (alpha, mark) = if pattern {
                    (page_alpha(wx, wy, c), page_mark(wx, wy, c))
                } else {
                    let on = (FRAME.h / 2).abs_diff(wy) < 4 || (FRAME.w / 2).abs_diff(wx) < 4;
                    let alpha = if on && page_alpha(wx, wy, c) > 0.0 { 0.3 } else { 0.0 };
                    (alpha, alpha * 180.0)
                };
                let value = (mark + (1.0 - alpha) * f64::from(under[c])).round().clamp(0.0, 255.0);
                // Exact: rounded and clamped to 0..=255.
                u8::try_from(value_to_i64(value)).unwrap_or(u8::MAX)
            });
            page.put_pixel(px, py, Rgb(out));
        }
    }
}

/// A rounded value in 0..=255 as `i64`.
#[expect(clippy::cast_possible_truncation, reason = "the value is rounded and within 0..=255")]
fn value_to_i64(value: f64) -> i64 {
    value as i64
}

/// The standard page (see the file header).
pub(crate) fn standard_page() -> RgbImage {
    let mut page = flat_page(PAGE_W, PAGE_H, WHITE);
    fill(&mut page, PxRect { x: 380, y: 260, w: 200, h: 160 }, BLACK);
    fill(&mut page, PxRect { x: 60, y: 260, w: 200, h: 160 }, COLOURED);
    texture(&mut page, PxRect { x: 380, y: 480, w: 200, h: 150 });
    for origin in [W0, W1, W2, B, C, T] {
        paste(&mut page, origin, true);
    }
    page
}

/// A pick rectangle around the copy at `origin`: `80 × 60`, starting `(dx, dy)` before it.
pub(crate) fn rect_around(origin: [i64; 2], dx: i64, dy: i64) -> PxRect {
    let at = |v: i64| u32::try_from(v).unwrap_or(0);
    PxRect { x: at(origin[0] - dx), y: at(origin[1] - dy), w: 80, h: 60 }
}

/// Pick inputs for `rects` on `page` (page index `page_no` of `chapter`), each with exactly its
/// `pick_context_rect` cut.
pub(crate) fn inputs(page: &RgbImage, chapter: &str, page_no: u32, rects: &[PxRect]) -> Vec<PickInput> {
    (0..rects.len())
        .map(|index| {
            let context = pick_context_rect(rects, index, page.width(), page.height()).unwrap_or(rects[index]);
            PickInput {
                key: PageKey { chapter: chapter.to_owned(), page: page_no },
                page_w: page.width(),
                page_h: page.height(),
                rect: rects[index],
                context: image::imageops::crop_imm(page, context.x, context.y, context.w, context.h).to_image(),
                context_origin: [context.x, context.y],
            }
        })
        .collect()
}

/// The standard picks: `W0` (reference), `W1`, `B`, with different offsets of the copy inside
/// the rectangle.
pub(crate) fn standard_rects() -> Vec<PxRect> {
    vec![rect_around(W0, 10, 10), rect_around(W1, 14, 7), rect_around(B, 8, 12)]
}

/// `[x, y]` of an origin as `u32`.
pub(crate) fn at(origin: [i64; 2]) -> [u32; 2] {
    origin.map(|v| u32::try_from(v).unwrap_or(0))
}

/// The standard build: `standard_rects` on `standard_page`, chapter `c1`, page 0.
pub(crate) fn standard_build(constants: crate::library::LibraryConstants) -> (RgbImage, crate::initial::InitialBuild) {
    let page = standard_page();
    let build = crate::initial::build_initial(&inputs(&page, "c1", 0, &standard_rects()), constants).expect("the standard picks build");
    (page, build)
}
