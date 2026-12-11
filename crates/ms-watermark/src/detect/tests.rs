//! Tests of the detection on the synthetic pages of `crate::test_page`.

use std::collections::BTreeSet;

use super::matched::{block_bytes, matched_map, plan_blocks, smooth_at_least, try_zeroed};
use std::sync::atomic::Ordering;

use super::*;
use crate::test_fixture::FRAME;
use crate::test_page::{BLACK, COLOURED, WHITE, fill, flat_page};

/// Clear margin of the test marks inside the frame.
const MARGIN: u32 = 6;

/// Opacity of the sharp test mark `seed` at window pixel `(x, y)`: 3 px blocks switched on by a
/// hash inside the margin (a text-like, non-periodic pattern, so a shifted window scores low;
/// the smooth mark of `test_page` is too shift-tolerant for the peak test). Seed 0 is a
/// DIFFERENT mark: horizontal 2 px stripes.
fn mark_alpha(seed: u32, x: u32, y: u32) -> f64 {
    if x < MARGIN || y < MARGIN || x >= FRAME.w - MARGIN || y >= FRAME.h - MARGIN {
        return 0.0;
    }
    if seed == 0 {
        return if (y / 2).is_multiple_of(2) { 0.35 } else { 0.0 };
    }
    let (bx, by) = (x / 3, y / 3);
    let hash = (bx.wrapping_mul(73_856_093) ^ by.wrapping_mul(19_349_663) ^ seed.wrapping_mul(83_492_791)) % 7;
    if hash < 3 { 0.35 } else { 0.0 }
}

/// Premultiplied colour of the sharp mark: light blocks with dark ones mixed in. A mark of one
/// colour would make `M` proportional to `A`, a degenerate template whose matched response is
/// undefined over a background of that colour.
fn mark_colour(seed: u32, x: u32, y: u32) -> f64 {
    let dark = ((x / 3) * 5 + (y / 3) * 3 + seed).is_multiple_of(4);
    mark_alpha(seed, x, y) * if dark { 30.0 } else { 220.0 }
}

/// The exact template of the sharp mark `seed` (same values in every channel).
fn template_of(seed: u32) -> Template {
    let mut m = Vec::new();
    let mut a = Vec::new();
    for y in 0..FRAME.h {
        for x in 0..FRAME.w {
            for _ in 0..3 {
                m.push(narrow(mark_colour(seed, x, y)));
                a.push(narrow(mark_alpha(seed, x, y)));
            }
        }
    }
    Template::from_parts(FRAME, m, a).expect("valid test arrays")
}

/// The detection template of the sharp mark 1.
fn detect_template() -> DetectTemplate {
    DetectTemplate::new(&template_of(1)).expect("the mark has detail")
}

/// Composites the sharp mark `seed` with its window origin at `origin` (the part off the page
/// is dropped): `round(m + (1 − a)·page)`.
fn paste(page: &mut RgbImage, origin: [i64; 2], seed: u32) {
    for wy in 0..FRAME.h {
        for wx in 0..FRAME.w {
            let (Ok(px), Ok(py)) = (u32::try_from(origin[0] + i64::from(wx)), u32::try_from(origin[1] + i64::from(wy))) else { continue };
            if px >= page.width() || py >= page.height() {
                continue;
            }
            let (alpha, mark) = (mark_alpha(seed, wx, wy), mark_colour(seed, wx, wy));
            let under = page.get_pixel(px, py).0;
            let out = under.map(|v| {
                let value = (mark + (1.0 - alpha) * f64::from(v)).round();
                // Rounded and within 0..=255 (a convex blend of 0..=255 values).
                u8::try_from(u32::try_from(value_to_i64(value)).unwrap_or(255)).unwrap_or(255)
            });
            page.put_pixel(px, py, image::Rgb(out));
        }
    }
}

/// A rounded value in 0..=255 as `i64`.
#[expect(clippy::cast_possible_truncation, reason = "the value is rounded and within 0..=255")]
fn value_to_i64(value: f64) -> i64 {
    value as i64
}

/// Copies of the test page on white, on black, on a coloured patch and on noise.
const W0: [i64; 2] = [100, 60];
const W1: [i64; 2] = [400, 60];
const B: [i64; 2] = [450, 220];
const C: [i64; 2] = [120, 220];
const N: [i64; 2] = [300, 330];

/// A 690 × 450 white page with a black and a coloured patch, a noise patch, and the sharp mark
/// 1 at `W0`, `W1`, `B`, `C`, `N`.
fn test_page() -> RgbImage {
    let mut page = flat_page(690, 450, WHITE);
    fill(&mut page, PxRect { x: 380, y: 170, w: 200, h: 140 }, BLACK);
    fill(&mut page, PxRect { x: 60, y: 170, w: 200, h: 140 }, COLOURED);
    let noise = noise_page(200, 110, 11);
    image::imageops::replace(&mut page, &noise, 250, 320);
    for origin in [W0, W1, B, C, N] {
        paste(&mut page, origin, 1);
    }
    page
}

fn origins(found: &PageDetections) -> BTreeSet<[i64; 2]> {
    found.detections.iter().map(|d| [i64::from(d.x), i64::from(d.y)]).collect()
}

fn run(t: &DetectTemplate, page: &RgbImage, next: Option<&RgbImage>) -> PageDetections {
    detect_page(t, page, next, &AtomicBool::new(false)).expect("detection runs")
}

/// A deterministic textured page (LCG noise plus a gradient), `w × h`.
fn noise_page(w: u32, h: u32, seed: u64) -> RgbImage {
    let mut state = seed;
    RgbImage::from_fn(w, h, |x, y| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        let noise = u32::try_from((state >> 33) % 60).unwrap_or(0);
        let v = u8::try_from((noise + (x + 2 * y) % 150) % 256).unwrap_or(0);
        image::Rgb([v, v.wrapping_add(7), v / 2])
    })
}

#[test]
fn cell_grid_covers_the_frame_row_major() {
    let t = detect_template();
    let grid = t.cell_grid();
    // 60 × 40: 5 columns of 12, rows of 12, 12, 12, 4.
    assert_eq!(grid.len(), 20);
    assert_eq!(grid[0].rect, PxRect { x: 0, y: 0, w: 12, h: 12 });
    assert_eq!(grid[4].rect, PxRect { x: 48, y: 0, w: 12, h: 12 });
    assert_eq!(grid[19].rect, PxRect { x: 48, y: 36, w: 12, h: 4 });
    let area: u32 = grid.iter().map(|c| c.rect.w * c.rect.h).sum();
    assert_eq!(area, FRAME.w * FRAME.h);
    assert_eq!(grid.iter().filter(|c| c.kept).count(), t.kept_cell_count());
    assert!(t.kept_cell_count() >= MIN_INFORMATIVE_CELLS);
    assert_eq!(t.frame(), FRAME);
}

#[test]
fn setup_refuses_templates_without_detail_or_cells() {
    let values = FRAME.value_count().expect("small frame");
    let flat = Template::from_parts(FRAME, vec![0.0; values], vec![0.0; values]).expect("valid arrays");
    assert_eq!(DetectTemplate::new(&flat).err(), Some(DetectSetupError::NoDetail));
    // A 12 × 12 frame is one cell: never enough informative cells.
    let small = Frame { w: 12, h: 12 };
    let n = small.value_count().expect("small frame");
    let a: Vec<f32> = (0..n).map(|i| if (i / 3) % 5 == 0 { 0.3 } else { 0.0 }).collect();
    let m: Vec<f32> = a.iter().map(|&v| v * 200.0).collect();
    let one_cell = Template::from_parts(small, m, a).expect("valid arrays");
    assert_eq!(DetectTemplate::new(&one_cell).err(), Some(DetectSetupError::TooFewCells { kept: 1, needed: MIN_INFORMATIVE_CELLS }));
}

/// The FFT matched map (several blocks under a small budget) equals the direct correlation of
/// the page high-pass.
#[test]
fn fft_matched_map_equals_direct_correlation() {
    let t = detect_template();
    let page = noise_page(97, 150, 7);
    let mut marked = page.clone();
    paste(&mut marked, [20, 70], 1);
    let rows = PageRows { page: &marked, next: None, page_h: 150, width: 97, height: 150 };
    // Blocks of at most 60 rows: several blocks over 150 rows.
    let budget = block_bytes(60, smooth_at_least(97), 97);
    let plan = plan_blocks(97, 150, t.h, budget, budget).expect("fits");
    assert!(plan.fft_rows < 150 && plan.fft_rows >= t.h);
    let map = matched_map(&t, &rows, budget, budget, &AtomicBool::new(false)).expect("map");
    let lum: Vec<f64> = marked.pixels().map(|p| (f64::from(p[0]) + f64::from(p[1]) + f64::from(p[2])) / 3.0).collect();
    let o = high_pass(&lum, 97, 150);
    assert_eq!((map.rows, map.cols), (150 - t.h + 1, 97 - t.w + 1));
    for y in 0..map.rows {
        for x in 0..map.cols {
            let (mut om, mut oa) = (0.0f64, 0.0f64);
            for i in 0..t.h {
                for j in 0..t.w {
                    let v = o[(y + i) * 97 + x + j];
                    om += v * t.m_hp[i * t.w + j];
                    oa += v * t.a_hp[i * t.w + j];
                }
            }
            let direct = t.matched_value(om, oa);
            let fft = map.values[y * map.cols + x];
            assert!((direct - fft).abs() <= 1e-5 * direct.abs().max(1.0), "({x}, {y}): direct {direct}, fft {fft}");
        }
    }
    // The pasted copy is the map's maximum.
    let best = (0..map.values.len()).max_by(|&a, &b| map.values[a].total_cmp(&map.values[b])).expect("non-empty");
    assert_eq!((best % map.cols, best / map.cols), (20, 70));
}

#[test]
fn finds_the_copies_on_any_background() {
    let t = detect_template();
    let found = run(&t, &test_page(), None);
    let at = origins(&found);
    assert_eq!(at, BTreeSet::from([W0, W1, B, C, N]));
    for d in &found.detections {
        assert!(d.median >= 0.7 && d.median <= 1.5 && d.side <= 0.2 && d.agree >= 0.7, "{d:?}");
        assert_eq!(d.cells.len(), t.kept_cell_count());
        assert!(!d.extends_below);
        assert_eq!(d.informative, u32::try_from(d.cells.iter().filter(|c| c.informative).count()).unwrap_or(0));
    }
    assert_eq!(found.context_rows, 0);
}

#[test]
fn rejects_a_different_mark_and_plain_texture() {
    let t = detect_template();
    let mut page = noise_page(300, 200, 3);
    paste(&mut page, [40, 50], 0);
    let mut white = flat_page(300, 200, WHITE);
    paste(&mut white, [150, 100], 0);
    let on_noise = run(&t, &page, None);
    assert!(on_noise.detections.is_empty(), "{:?}", on_noise.detections);
    let on_white = run(&t, &white, None);
    assert!(on_white.detections.is_empty(), "{:?}", on_white.detections);
}

/// A copy whose window crosses the seam is found on the upper page only with the next page as
/// context; the lower page's own result never holds it at a negative origin.
#[test]
fn next_page_context_finds_a_copy_across_the_seam() {
    let t = detect_template();
    let mut strip = flat_page(300, 400, WHITE);
    paste(&mut strip, [100, 180], 1); // rows 180..220, seam at 200
    paste(&mut strip, [30, 300], 1); // fully on the lower page
    let upper = image::imageops::crop_imm(&strip, 0, 0, 300, 200).to_image();
    let lower = image::imageops::crop_imm(&strip, 0, 200, 300, 200).to_image();
    let alone = run(&t, &upper, None);
    assert!(alone.detections.is_empty(), "{:?}", origins(&alone));
    let with_context = run(&t, &upper, Some(&lower));
    assert_eq!(with_context.context_rows, 40 + 7 + 13);
    assert_eq!(origins(&with_context), BTreeSet::from([[100, 180]]));
    assert!(with_context.detections[0].extends_below);
    // A next page of another width is not used.
    let narrow = image::imageops::crop_imm(&lower, 0, 0, 299, 200).to_image();
    let other = run(&t, &upper, Some(&narrow));
    assert_eq!(other.context_rows, 0);
    assert_eq!(other.detections, []);
    // The lower page keeps its own copy only (the crossing one's origin is on the upper page).
    let mut below = run(&t, &lower, None);
    assert!(origins(&below).contains(&[30, 100]));
    let dropped = drop_seam_duplicates(t.frame(), &with_context.detections, 200, &mut below.detections);
    assert!(origins(&below).contains(&[30, 100]));
    assert!(below.detections.iter().all(|d| d.y >= 20 || d.x.abs_diff(100) >= 60), "dropped {dropped}");
}

fn detection(x: u32, y: u32) -> Detection {
    Detection { x, y, median: 1.0, side: -0.5, agree: 1.0, informative: 10, matched: 0.9, extends_below: false, cells: Vec::new() }
}

#[test]
fn confidence_is_the_agreement_share() {
    let mut d = detection(0, 0);
    d.agree = 0.75;
    assert!((d.confidence() - 0.75).abs() < f32::EPSILON);
    // The share is a fraction of cells: an out-of-range value never leaves `0..=1`.
    d.agree = 1.5;
    assert!((d.confidence() - 1.0).abs() < f32::EPSILON);
    d.agree = -0.1;
    assert!(d.confidence().abs() < f32::EPSILON);
}

#[test]
fn seam_duplicates_lose_to_the_earlier_page() {
    let frame = Frame { w: 60, h: 40 };
    // Previous page 200 rows: a copy at y 180 reaches 20 rows into the next page; one at y 100
    // does not reach it.
    let previous = [detection(100, 180), detection(10, 100)];
    let mut next = vec![
        detection(102, 3),  // strip y 203: |Δy| 23 < 40, |Δx| 2 < 60 -> duplicate
        detection(161, 3),  // |Δx| 61 >= 60 -> kept
        detection(100, 20), // strip y 220: |Δy| 40 -> kept
        detection(10, 0),   // the y-100 copy ends at 140: kept
    ];
    let dropped = drop_seam_duplicates(frame, &previous, 200, &mut next);
    assert_eq!(dropped, 1);
    assert_eq!(next.iter().map(|d| (d.x, d.y)).collect::<Vec<_>>(), vec![(161, 3), (100, 20), (10, 0)]);
    assert_eq!(drop_seam_duplicates(frame, &[], 200, &mut next), 0);
}

#[test]
fn small_pages_give_an_empty_result() {
    let t = detect_template();
    let tiny = flat_page(50, 30, WHITE);
    assert_eq!(run(&t, &tiny, None).detections, []);
    let empty = RgbImage::new(300, 0);
    assert_eq!(run(&t, &empty, None).detections, []);
    // Too short alone, but long enough with the next page: no error either.
    let short = flat_page(300, 20, WHITE);
    let found = run(&t, &short, Some(&flat_page(300, 100, WHITE)));
    assert_eq!(found.detections, []);
}

#[test]
fn cancel_stops_the_detection() {
    let t = detect_template();
    assert_eq!(detect_page(&t, &test_page(), None, &AtomicBool::new(true)), Err(DetectError::Cancelled));
}

#[test]
fn budget_errors_are_typed() {
    let t = detect_template();
    let page = test_page();
    let tiny = DetectParams { block_bytes: 1024, block_hard_bytes: 1024, ..PRODUCTION };
    match detect_page_with(&t, &page, None, &AtomicBool::new(false), &tiny) {
        Err(DetectError::PageTooWideForBudget { width, budget, needed_bytes }) => {
            assert_eq!((width, budget), (690, 1024));
            assert!(needed_bytes > budget);
        }
        other => panic!("expected PageTooWideForBudget, got {other:?}"),
    }
    assert!(matches!(try_zeroed::<f64>(usize::MAX / 4), Err(DetectError::OutOfMemory { .. })));
}

/// Many small blocks give the same detections as one block.
#[test]
fn block_size_does_not_change_the_result() {
    let t = detect_template();
    let page = test_page();
    let one = run(&t, &page, None);
    let small = DetectParams { block_bytes: block_bytes(100, smooth_at_least(690), 690), ..PRODUCTION };
    let many = detect_page_with(&t, &page, None, &AtomicBool::new(false), &small).expect("detection runs");
    assert_eq!(origins(&one), origins(&many));
    for (a, b) in one.detections.iter().zip(&many.detections) {
        assert!((a.median - b.median).abs() < 1e-6 && a.cells == b.cells);
    }
}

/// A cancel raised after the matched map stops the peak search.
#[test]
fn cancel_after_the_matched_map_stops_the_detection() {
    let t = detect_template();
    let cancel = AtomicBool::new(false);
    let flip = || cancel.store(true, Ordering::Relaxed);
    let params = DetectParams { after_map: Some(&flip), ..PRODUCTION };
    assert_eq!(detect_page_with(&t, &test_page(), None, &cancel, &params), Err(DetectError::Cancelled));
}

/// One verdict task at a time, and the smallest FFT block taken past the soft budget under the
/// hard cap, give the same result as the production knobs.
#[test]
fn bounded_verdict_tasks_and_the_hard_block_cap_keep_the_result() {
    let t = detect_template();
    let page = test_page();
    let reference = run(&t, &page, None);
    let one_task = DetectParams { verdict_bytes: 1, ..PRODUCTION };
    assert_eq!(detect_page_with(&t, &page, None, &AtomicBool::new(false), &one_task).expect("detection runs"), reference);
    let hard = DetectParams { block_bytes: 1024, ..PRODUCTION };
    let found = detect_page_with(&t, &page, None, &AtomicBool::new(false), &hard).expect("the smallest block fits the hard cap");
    assert_eq!(origins(&found), origins(&reference));
}

/// Detection plans a block for every page width and frame height the build search scans (its
/// smallest band of `h + 1` rows within `INTEGRAL_BAND_BYTES`), up to the search's widest page.
#[test]
fn detection_covers_every_page_the_search_scans() {
    use crate::constants::{INTEGRAL_BAND_BYTES, MAX_FRAME_SIDE};
    let max_side = widen(MAX_FRAME_SIDE);
    for frame_h in 1..=max_side {
        // The search's widest page for this frame: `(h + 1)·(width + 1)·48 ≤ budget`.
        let widest = INTEGRAL_BAND_BYTES / ((frame_h + 1) * 48) - 1;
        for width in [frame_h.min(widest), widest] {
            let plan = plan_blocks(width, frame_h, frame_h, DETECT_BLOCK_BYTES, DETECT_BLOCK_HARD_BYTES);
            assert!(plan.is_ok(), "frame h {frame_h}, width {width}: {plan:?}");
        }
    }
}

