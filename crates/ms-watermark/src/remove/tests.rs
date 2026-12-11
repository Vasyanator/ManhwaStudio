//! Tests of the removal maths on synthetic marks (`Template::from_parts`).

use image::{Rgb, RgbImage, Rgba, RgbaImage};

use super::*;
use crate::constants::{CUT_CLEAN_TOL, FILL_DILATE_MAX, OFFSET_MAX, REMOVAL_MARGIN};
use crate::geometry::Frame;

/// Template frame of every test.
const FRAME: Frame = Frame { w: 12, h: 10 };
/// Window origin inside the standard area (the margin on every side).
const WINDOW: [u32; 2] = [6, 6];
/// Standard area size: the frame grown by 6 px on every side.
const AREA: [u32; 2] = [24, 22];
/// Mark opacity of the core pixels.
const CORE_ALPHA: f32 = 0.3;
/// Mark colour (unpremultiplied) of the core pixels.
const MARK_COLOUR: f32 = 200.0;

/// Whether template pixel `(x, y)` belongs to the mark core.
fn in_core(x: u32, y: u32) -> bool {
    (3..9).contains(&x) && (3..7).contains(&y)
}

/// A 12 × 10 template: a 6 × 4 core of opacity 0.3 and colour 200, one faint pixel at (1, 1)
/// (opacity 0.003, below `OUTSIDE_ALPHA`, so outside), the rest transparent.
fn template_with_alpha(alpha: f32) -> Template {
    let mut m = Vec::new();
    let mut a = Vec::new();
    for y in 0..FRAME.h {
        for x in 0..FRAME.w {
            let value = if in_core(x, y) { alpha } else if (x, y) == (1, 1) { 0.003 } else { 0.0 };
            for _ in 0..3 {
                a.push(value);
                m.push(value * MARK_COLOUR);
            }
        }
    }
    Template::from_parts(FRAME, m, a).expect("valid synthetic template")
}

/// The standard synthetic template.
fn template() -> Template {
    template_with_alpha(CORE_ALPHA)
}

/// An area of `size` whose background is `bg(x, y)`, with the template's copy blended in at
/// `window` (`O = m + (1 − a)·bg`, rounded).
fn blended_area(template: &Template, size: [u32; 2], window: [u32; 2], bg: impl Fn(u32, u32) -> [u8; 3]) -> RgbImage {
    let (m, a) = (template.m(), template.a());
    RgbImage::from_fn(size[0], size[1], |x, y| {
        let base = bg(x, y);
        let inside = x >= window[0] && y >= window[1] && x - window[0] < FRAME.w && y - window[1] < FRAME.h;
        if !inside {
            return Rgb(base);
        }
        let t = widen((y - window[1]) * FRAME.w + (x - window[0]));
        Rgb(std::array::from_fn(|c| round_ties_even_u8(f64::from(m[t * 3 + c]) + (1.0 - f64::from(a[t * 3 + c])) * f64::from(base[c]))))
    })
}

/// An area whose working page is `page`, window at `WINDOW`.
fn area(page: &RgbImage) -> RemovalArea<'_> {
    RemovalArea { page, window: WINDOW }
}

/// `classify` of an area without clean lying wholly on the copy's own page.
fn classify_own(template: &Template, area: &RemovalArea<'_>) -> Result<Classification, RemovalError> {
    classify(template, area, None, area.page.height())
}

/// `classify` of the working page of `clean` over `source`, wholly on the copy's own page.
fn classify_with_clean(template: &Template, source: &RgbImage, clean: &RgbaImage) -> Classification {
    let page = working_page(source, clean);
    classify(template, &area(&page), Some(source), source.height()).expect("valid area")
}

/// The working page: `clean` over `source` (`ms_raster::straight_rgba_over_rgb`).
fn working_page(source: &RgbImage, clean: &RgbaImage) -> RgbImage {
    let mut page = source.clone();
    ms_raster::straight_rgba_over_rgb(&mut page, clean.as_raw()).expect("one size");
    page
}

/// Inversion parameters with strength `k`.
fn inversion(strength: f32) -> RemovalParams {
    RemovalParams { uniform_fill: false, strength, dx: 0, dy: 0, fill_dilate: 0 }
}

/// Fill parameters with dilation `fill_dilate`.
fn fill_params(fill_dilate: u8) -> RemovalParams {
    RemovalParams { uniform_fill: true, strength: 1.0, dx: 0, dy: 0, fill_dilate }
}

/// Area coordinates of every core pixel for a window at `origin`, clipped to `size`.
fn core_positions(origin: [i64; 2], size: [u32; 2]) -> Vec<[u32; 2]> {
    let mut out = Vec::new();
    for y in 0..FRAME.h {
        for x in 0..FRAME.w {
            if !in_core(x, y) {
                continue;
            }
            let (ax, ay) = (origin[0] + i64::from(x), origin[1] + i64::from(y));
            if let (Ok(ax), Ok(ay)) = (u32::try_from(ax), u32::try_from(ay))
                && ax < size[0]
                && ay < size[1]
            {
                out.push([ax, ay]);
            }
        }
    }
    out
}

/// The written pixels of a patch as area coordinates, row-major.
fn written_positions(patch: &RemovalPatch) -> Vec<[u32; 2]> {
    let width = patch.restored.width();
    patch.written.iter().enumerate().filter(|&(_, &w)| w).map(|(i, _)| [u32::try_from(i).expect("small area") % width, u32::try_from(i).expect("small area") / width]).collect()
}

#[test]
fn removal_margin_covers_offset_and_dilation() {
    assert_eq!(REMOVAL_MARGIN, u32::from(OFFSET_MAX) + u32::from(FILL_DILATE_MAX));
}

#[test]
fn inversion_is_exact_on_flat_and_gradient_backgrounds() {
    let t = template();
    let flat = |_: u32, _: u32| -> [u8; 3] { [100, 40, 220] };
    let gradient = |x: u32, y: u32| [u8::try_from(20 + 5 * x + 3 * y).expect("small"), u8::try_from(200 - 4 * x).expect("small"), u8::try_from(60 + 2 * y).expect("small")];
    for bg in [&flat as &dyn Fn(u32, u32) -> [u8; 3], &gradient] {
        let source = blended_area(&t, AREA, WINDOW, bg);
        let patch = remove_copy(&t, &area(&source), inversion(1.0)).expect("valid removal");
        for y in 0..AREA[1] {
            for x in 0..AREA[0] {
                let expected = bg(x, y);
                let got = patch.restored.get_pixel(x, y).0;
                for c in 0..3 {
                    assert!(got[c].abs_diff(expected[c]) <= 1, "({x}, {y}) channel {c}: {} vs {}", got[c], expected[c]);
                }
            }
        }
    }
}

#[test]
fn inversion_writes_exactly_the_mark_pixels() {
    let t = template();
    let source = blended_area(&t, AREA, WINDOW, |_, _| [128, 128, 128]);
    let patch = remove_copy(&t, &area(&source), inversion(1.0)).expect("valid removal");
    // The faint (1, 1) pixel is outside the mark: neither written nor changed.
    assert_eq!(written_positions(&patch), core_positions([6, 6], AREA));
    assert_eq!(patch.restored.get_pixel(7, 7), source.get_pixel(7, 7));
}

#[test]
fn strength_changes_only_mark_pixels() {
    let t = template();
    let source = blended_area(&t, AREA, WINDOW, |x, _| [u8::try_from(80 + 3 * x).expect("small"), 90, 100]);
    let base = remove_copy(&t, &area(&source), inversion(1.0)).expect("valid removal");
    let strong = remove_copy(&t, &area(&source), inversion(1.1)).expect("valid removal");
    assert_eq!(base.written, strong.written);
    let mut differing = 0;
    for (i, (a, b)) in base.restored.pixels().zip(strong.restored.pixels()).enumerate() {
        if a != b {
            assert!(base.written[i], "pixel {i} changed outside the mark");
            differing += 1;
        }
    }
    assert!(differing > 0, "strength 1.1 must change some mark pixel");
}

#[test]
fn strength_caps_opacity_at_alpha_max() {
    // Black mark (m = 0) of opacity 0.9 over 200: O = 20. With k = 1.3, k·a = 1.17 is capped to
    // 0.98, so R = 20 / 0.02 clips to 255; uncapped (1 − 1.17 < 0) it would clip to 0.
    let m = vec![0.0f32; FRAME.value_count().expect("small frame")];
    let mut a = vec![0.0f32; m.len()];
    a[..3].copy_from_slice(&[0.9; 3]);
    let t = Template::from_parts(FRAME, m, a).expect("valid template");
    let source = RgbImage::from_fn(AREA[0], AREA[1], |x, y| if [x, y] == WINDOW { Rgb([20, 20, 20]) } else { Rgb([200, 200, 200]) });
    let patch = remove_copy(&t, &area(&source), inversion(1.3)).expect("valid removal");
    assert_eq!(patch.restored.get_pixel(WINDOW[0], WINDOW[1]).0, [255, 255, 255]);
}

#[test]
fn offset_moves_the_written_set() {
    let t = template();
    let source = blended_area(&t, AREA, WINDOW, |_, _| [128, 128, 128]);
    let params = RemovalParams { dx: 1, dy: -2, ..inversion(1.0) };
    let patch = remove_copy(&t, &area(&source), params).expect("valid removal");
    assert_eq!(written_positions(&patch), core_positions([7, 4], AREA));
}

#[test]
fn fill_writes_the_dilated_mark_with_the_outside_median() {
    let t = template();
    for dilate in 0..=FILL_DILATE_MAX {
        // Outside pixels alternate 100 / 101 in equal numbers per row pair: the median is 100.5,
        // rounded half to even to 100.
        let source = blended_area(&t, AREA, WINDOW, |x, y| if (x + y) % 2 == 0 { [100, 50, 7] } else { [101, 51, 7] });
        let patch = remove_copy(&t, &area(&source), fill_params(dilate)).expect("valid removal");
        let d = i64::from(dilate);
        let expected: Vec<[u32; 2]> = (0..AREA[1])
            .flat_map(|y| (0..AREA[0]).map(move |x| [x, y]))
            .filter(|&[x, y]| core_positions([6, 6], AREA).iter().any(|&[cx, cy]| (i64::from(x) - i64::from(cx)).abs() <= d && (i64::from(y) - i64::from(cy)).abs() <= d))
            .collect();
        assert_eq!(written_positions(&patch), expected, "dilation {dilate}");
        for [x, y] in expected {
            assert_eq!(patch.restored.get_pixel(x, y).0, [100, 50, 7], "dilation {dilate} at ({x}, {y})");
        }
    }
}

#[test]
fn the_fill_and_the_inversion_work_on_the_working_page() {
    let t = template();
    let source = blended_area(&t, AREA, WINDOW, |_, _| [30, 30, 30]);
    // A white clean over the left half: the working page there is white, and the fill colour is
    // the working page's outside median (white is the majority of the window's outside pixels).
    let clean = RgbaImage::from_fn(AREA[0], AREA[1], |x, _| if x < 15 { Rgba([255, 255, 255, 255]) } else { Rgba([0, 0, 0, 0]) });
    let page = working_page(&source, &clean);
    let patch = remove_copy(&t, &area(&page), fill_params(1)).expect("valid removal");
    assert_eq!(patch.restored.get_pixel(9, 9).0, [255, 255, 255], "fill from P, not from the source");
    assert_eq!(patch.restored.get_pixel(0, 0).0, [255, 255, 255], "unwritten pixels are P");
    // The inversion of a mark pixel under the opaque clean inverts P (the "inverse ghost" the
    // cut class warns about), never the hidden source.
    let inverted = remove_copy(&t, &area(&page), inversion(1.0)).expect("valid removal");
    assert_eq!(inverted.restored.get_pixel(9, 9).0, [255, 255, 255], "(255 − 60) / 0.7 clamps to 255");
}

#[test]
fn area_clipping_writes_no_pixel_outside_the_area() {
    let t = template();
    // Window at the top edge, shifted up by 3: the first core rows fall above the area.
    let source = blended_area(&t, AREA, [6, 0], |_, _| [128, 128, 128]);
    let top = RemovalArea { window: [6, 0], ..area(&source) };
    let params = RemovalParams { dy: -3, ..inversion(1.0) };
    let patch = remove_copy(&t, &top, params).expect("valid removal");
    assert_eq!(written_positions(&patch), core_positions([6, -3], AREA));
    let fill = remove_copy(&t, &top, RemovalParams { dy: -3, ..fill_params(3) }).expect("valid removal");
    assert!(written_positions(&fill).iter().all(|&[x, y]| x < AREA[0] && y < AREA[1]));

    // A seam stack shorter than the window: the window reaches past the area's bottom row.
    let short = [AREA[0], 10];
    let source = blended_area(&t, short, [6, 4], |_, _| [128, 128, 128]);
    let bottom = RemovalArea { page: &source, window: [6, 4] };
    let patch = remove_copy(&t, &bottom, inversion(1.0)).expect("valid removal");
    assert_eq!(written_positions(&patch), core_positions([6, 4], short));
    let fill = remove_copy(&t, &bottom, fill_params(3)).expect("valid removal");
    assert_eq!(fill.written.len(), widen(short[0]) * widen(short[1]));
}

#[test]
fn classify_uniform_and_textured_at_the_flatness_thresholds() {
    let t = template();
    // One outside pixel off by 10 (inclusive threshold) is still uniform, by 11 it is not.
    for (offset, class) in [(10u8, CopyClass::Uniform), (11, CopyClass::Textured)] {
        let source = blended_area(&t, AREA, WINDOW, |x, y| if [x, y] == [6, 6] { [100 + offset, 100, 100] } else { [100, 100, 100] });
        let found = classify_own(&t, &area(&source)).expect("valid area");
        assert_eq!(found.class, class, "offset {offset}");
        assert!((found.flat_max - f64::from(offset)).abs() < 1e-12);
        assert!(!found.cut);
    }
    // A checkerboard of 99 / 101 around a median of 100 has std exactly 1.0: not flat (strict).
    let source = blended_area(&t, AREA, WINDOW, |x, y| if (x + y) % 2 == 0 { [99, 99, 99] } else { [101, 101, 101] });
    let found = classify_own(&t, &area(&source)).expect("valid area");
    assert!((found.flat_std - 1.0).abs() < 1e-12, "std {}", found.flat_std);
    assert_eq!(found.class, CopyClass::Textured);
    assert!(!RemovalParams::default_for(CopyClass::Textured).uniform_fill);
    assert!(RemovalParams::default_for(CopyClass::Uniform).uniform_fill);
}

#[test]
fn is_flat_is_strict_on_std_and_inclusive_on_max() {
    assert!(is_flat(0.99, 10.0));
    assert!(!is_flat(1.01, 10.0));
    assert!(!is_flat(0.5, 11.0));
    assert!(!is_flat(f64::NAN, f64::NAN));
}

#[test]
fn classify_measures_flatness_on_the_composite() {
    let t = template();
    let source = blended_area(&t, AREA, WINDOW, |_, _| [100, 100, 100]);
    // An opaque clean stroke over outside pixels only: the composite is no longer flat, and the
    // copy is not cut (no clean over the mark).
    let clean = RgbaImage::from_fn(AREA[0], AREA[1], |x, y| if y == 6 && x < 12 { Rgba([0, 0, 0, 255]) } else { Rgba([0, 0, 0, 0]) });
    let found = classify_with_clean(&t, &source, &clean);
    assert_eq!(found.class, CopyClass::Textured);
    assert!(!found.cut);
    assert_eq!(classify_own(&t, &area(&source)).expect("valid area").class, CopyClass::Uniform);
}

#[test]
fn cut_follows_a_clean_that_visibly_covers_the_mark() {
    let t = template();
    let source = blended_area(&t, AREA, WINDOW, |_, _| [100, 100, 100]);
    // Core pixel (3, 3) of the template is area pixel (9, 9); it shows 0.3·200 + 0.7·100 = 130.
    assert_eq!(source.get_pixel(9, 9).0, [130, 130, 130]);
    for (alpha, cut) in [(0u8, false), (1, false), (128, true), (255, true)] {
        let clean = RgbaImage::from_fn(AREA[0], AREA[1], |x, y| if [x, y] == [9, 9] { Rgba([255, 255, 255, alpha]) } else { Rgba([0, 0, 0, 0]) });
        let found = classify_with_clean(&t, &source, &clean);
        assert_eq!(found.cut, cut, "alpha {alpha}");
    }
    // A clean that reproduces the source (mark included) hides nothing: not cut, at the tolerance
    // too; one level more is cut.
    let tol = CUT_CLEAN_TOL;
    for (delta, cut) in [(0u8, false), (tol, false), (tol + 1, true)] {
        let clean = RgbaImage::from_fn(AREA[0], AREA[1], |x, y| {
            let Rgb([r, g, b]) = *source.get_pixel(x, y);
            if [x, y] == [9, 9] { Rgba([r + delta, g, b, 255]) } else { Rgba([r, g, b, 255]) }
        });
        let found = classify_with_clean(&t, &source, &clean);
        assert_eq!(found.cut, cut, "delta {delta}");
    }
}

#[test]
fn cut_by_an_edge_is_judged_on_the_mark_not_the_window() {
    let t = template();
    // The core spans template rows 3..7 and columns 3..9; the window is 12 × 10.
    // Window margin past the right edge: the area ends 2 columns into the window's margin
    // (columns 10 and 11 are transparent), so the mark is whole: not cut.
    let narrow = [WINDOW[0] + 10, AREA[1]];
    let source = blended_area(&t, narrow, WINDOW, |_, _| [100, 100, 100]);
    let margin_cut = RemovalArea { page: &source, window: WINDOW };
    assert!(!classify_own(&t, &margin_cut).expect("valid area").cut);
    // One mark column past the right edge (template column 8 off the area): cut.
    let narrower = [WINDOW[0] + 8, AREA[1]];
    let source = blended_area(&t, narrower, WINDOW, |_, _| [100, 100, 100]);
    let mark_cut = RemovalArea { page: &source, window: WINDOW };
    assert!(classify_own(&t, &mark_cut).expect("valid area").cut);
    // The same past the bottom (last page of the chapter): window rows 8, 9 off -> whole; row 6 off -> cut.
    for (rows, cut) in [(8u32, false), (6, true)] {
        let size = [AREA[0], WINDOW[1] + rows];
        let source = blended_area(&t, size, WINDOW, |_, _| [100, 100, 100]);
        let bottom = RemovalArea { page: &source, window: WINDOW };
        assert_eq!(classify_own(&t, &bottom).expect("valid area").cut, cut, "rows {rows}");
    }
}

#[test]
fn cut_at_a_seam_needs_the_mark_on_the_next_pages_rows() {
    let t = template();
    let source = blended_area(&t, AREA, WINDOW, |_, _| [100, 100, 100]);
    // Own page ends below the core (window rows 7.. on the next page): only the margin crosses.
    assert!(!classify(&t, &area(&source), None, WINDOW[1] + 7).expect("valid area").cut);
    // Own page ends inside the core (window row 6 on the next page): the mark crosses the seam.
    assert!(classify(&t, &area(&source), None, WINDOW[1] + 6).expect("valid area").cut);
    // A value past the area height means no next page.
    assert!(!classify(&t, &area(&source), None, AREA[1] + 50).expect("valid area").cut);
}

#[test]
fn invalid_inputs_are_typed_errors() {
    let t = template();
    let source = blended_area(&t, AREA, WINDOW, |_, _| [100, 100, 100]);
    for params in [
        inversion(0.79),
        inversion(1.31),
        inversion(f32::NAN),
        RemovalParams { dx: 4, ..inversion(1.0) },
        RemovalParams { dy: -4, ..inversion(1.0) },
        RemovalParams { dx: i8::MIN, ..inversion(1.0) },
        fill_params(FILL_DILATE_MAX + 1),
    ] {
        // `matches!`, not `==`: a NaN strength never compares equal to itself.
        let err = remove_copy(&t, &area(&source), params).err();
        assert!(matches!(err, Some(RemovalError::BadParams { params: got }) if got.dx == params.dx && got.dy == params.dy && got.fill_dilate == params.fill_dilate && got.strength.to_bits() == params.strength.to_bits()), "{params:?} -> {err:?}");
    }
    assert!(inversion(0.80).validate().is_ok() && inversion(1.30).validate().is_ok());

    let small = RgbImage::new(AREA[0], AREA[1] - 1);
    let expected = RemovalError::OriginalSizeMismatch { area: AREA, original: [AREA[0], AREA[1] - 1] };
    assert_eq!(classify(&t, &area(&source), Some(&small), AREA[1]).err(), Some(expected));

    let outside = RemovalArea { window: [AREA[0], 0], ..area(&source) };
    assert_eq!(classify_own(&t, &outside).err(), Some(RemovalError::WindowOutsideArea { window: [AREA[0], 0], area: AREA }));

    // A template with no outside pixel has no fill colour, and classifies as textured.
    let full = Template::from_parts(FRAME, vec![60.0; FRAME.value_count().expect("small frame")], vec![0.3; FRAME.value_count().expect("small frame")]).expect("valid template");
    assert_eq!(remove_copy(&full, &area(&source), fill_params(1)).err(), Some(RemovalError::NoBackground));
    let found = classify_own(&full, &area(&source)).expect("valid area");
    assert_eq!(found.class, CopyClass::Textured);
    assert!(found.flat_std.is_nan());
}

#[test]
fn opaque_template_alpha_one_is_capped_not_divided_by_zero() {
    let t = template_with_alpha(1.0);
    let source = blended_area(&t, AREA, WINDOW, |_, _| [50, 50, 50]);
    let patch = remove_copy(&t, &area(&source), inversion(1.0)).expect("valid removal");
    assert!(patch.written.iter().any(|&w| w));
}
