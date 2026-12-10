//! Tests of `Library::offer`, `Library::template` and `Library::warnings` on the synthetic
//! fixture (`crate::test_fixture`).

use image::RgbImage;

use super::*;
use crate::constants::{ALPHA_MAX, MIN_BG_SPREAD};
use crate::template::solve;
use crate::test_fixture::{FRAME, fixture_copies, fixture_library, render_window, true_alpha, true_mark};

/// A flat copy at `(x, y)` on `page` of `chapter` with background `bg` (the window content does
/// not matter for the offer order).
fn flat_copy(chapter: &str, page: u32, x: u32, y: u32, bg: f64) -> CopyWindow {
    let window = render_window(FRAME, [128, 128, 128], 1, 0);
    CopyWindow { key: PageKey { chapter: chapter.to_owned(), page }, x, y, kind: RefKind::Pick, window, bg: [bg; 3] }
}

fn empty_library() -> Library {
    Library::new(FRAME, LibraryConstants::default()).expect("fixture frame is valid")
}

#[test]
fn a_copy_within_same_pos_on_the_same_page_is_a_duplicate() {
    let mut library = empty_library();
    assert_eq!(library.offer(flat_copy("c1", 2, 10, 20, 200.0)), Ok(OfferOutcome::NewGroup { group: 0 }));
    assert_eq!(library.offer(flat_copy("c1", 2, 13, 17, 200.0)), Ok(OfferOutcome::Duplicate { of_ref: 0 }));
    // 4 px away is another copy; another page or chapter at the same place too.
    assert_eq!(library.offer(flat_copy("c1", 2, 14, 20, 200.0)), Ok(OfferOutcome::Merged { group: 0 }));
    assert_eq!(library.offer(flat_copy("c1", 3, 10, 20, 200.0)), Ok(OfferOutcome::Merged { group: 0 }));
    assert_eq!(library.offer(flat_copy("c2", 2, 10, 20, 200.0)), Ok(OfferOutcome::Merged { group: 0 }));
    assert_eq!(library.refs().len(), 4);
    assert_eq!(library.groups()[0].n(), 4);
}

#[test]
fn grouping_takes_the_first_match_not_the_nearest() {
    let mut library = empty_library();
    assert_eq!(library.offer(flat_copy("c1", 0, 0, 0, 100.0)), Ok(OfferOutcome::NewGroup { group: 0 }));
    assert_eq!(library.offer(flat_copy("c1", 1, 0, 0, 109.0)), Ok(OfferOutcome::NewGroup { group: 1 }));
    // 105 is 5 from group 0 and 4 from group 1: the first group in creation order wins.
    assert_eq!(library.offer(flat_copy("c1", 2, 0, 0, 105.0)), Ok(OfferOutcome::Merged { group: 0 }));
    assert_eq!(library.refs()[2].group, 0);
}

#[test]
fn a_group_is_full_at_n_cap_and_a_refusal_changes_nothing() {
    let mut library = empty_library();
    for page in 0..8 {
        library.offer(flat_copy("c1", page, 0, 0, 250.0)).expect("valid copy");
    }
    let before = library.groups()[0].sy().to_vec();
    assert_eq!(library.offer(flat_copy("c1", 8, 0, 0, 251.0)), Ok(OfferOutcome::Full { group: 0 }));
    assert_eq!(library.groups()[0].n(), 8);
    assert_eq!(library.refs().len(), 8);
    assert_eq!(library.groups()[0].sy(), before.as_slice());
}

#[test]
fn the_group_background_is_the_running_mean() {
    let mut library = empty_library();
    for (page, bg) in (0..).zip([100.0, 102.0, 104.0]) {
        library.offer(flat_copy("c1", page, 0, 0, bg)).expect("valid copy");
    }
    let group = &library.groups()[0];
    assert!(group.bg().iter().all(|&v| (v - 102.0).abs() < 1e-12), "{:?}", group.bg());
    assert_eq!(group.sx(), [306.0; 3]);
    assert_eq!(group.sxx(), [100.0f64.powi(2) + 102.0f64.powi(2) + 104.0f64.powi(2); 3]);
    // Offered backgrounds are kept per ref.
    assert_eq!(library.refs()[1].bg, [102.0; 3]);
    assert!(library.refs()[1].window().is_some());
    assert_eq!(library.refs()[1].file, None);
}

#[test]
fn the_template_equals_the_direct_least_squares_over_every_copy() {
    let copies = fixture_copies(FRAME, 8);
    let library = fixture_library();
    assert_eq!(library.groups().len(), 4);
    let solution = solve(library.frame(), library.groups(), MIN_BG_SPREAD).expect("fixture has contrast");
    let values = FRAME.value_count().expect("small frame");
    let n = f64::from(u32::try_from(copies.len()).expect("few copies"));
    let mut max_diff = 0.0f64;
    for index in 0..values {
        let channel = index % 3;
        let xs: Vec<f64> = copies.iter().map(|copy| copy.bg[channel]).collect();
        let ys: Vec<f64> = copies.iter().map(|copy| f64::from(copy.window.as_raw()[index]) - copy.bg[channel]).collect();
        let x_mean = xs.iter().sum::<f64>() / n;
        let y_mean = ys.iter().sum::<f64>() / n;
        let sxy: f64 = xs.iter().zip(&ys).map(|(x, y)| (x - x_mean) * (y - y_mean)).sum();
        let sxx: f64 = xs.iter().map(|x| (x - x_mean).powi(2)).sum();
        let alpha = (-(sxy / sxx)).clamp(0.0, ALPHA_MAX);
        let mark = (y_mean + alpha * x_mean).clamp(0.0, 255.0 * alpha);
        max_diff = max_diff.max((alpha - solution.a[index]).abs()).max((mark - solution.m[index]).abs());
    }
    assert!(max_diff < 1e-9, "max |direct − grouped| = {max_diff}");
    // The f32 template is the rounded f64 solution.
    let template = library.template().expect("fixture has contrast");
    assert!(template.a().iter().zip(&solution.a).all(|(&a32, &a64)| (f64::from(a32) - a64).abs() < 1e-6));
}

#[test]
fn the_fixture_mark_is_recovered() {
    let template = fixture_library().template().expect("fixture has contrast");
    let mut max_alpha_error = 0.0f64;
    let mut max_mark_error = 0.0f64;
    for y in 0..FRAME.h {
        for x in 0..FRAME.w {
            for channel in 0..3 {
                let index = usize::try_from((y * FRAME.w + x) * 3).expect("small frame") + channel;
                max_alpha_error = max_alpha_error.max((f64::from(template.a()[index]) - true_alpha(FRAME, x, y, channel)).abs());
                max_mark_error = max_mark_error.max((f64::from(template.m()[index]) - true_mark(FRAME, x, y, channel)).abs());
            }
        }
    }
    assert!(max_alpha_error < 0.01, "max |Δa| = {max_alpha_error}");
    assert!(max_mark_error < 2.5, "max |Δm| = {max_mark_error}");
    // Masks: the margin is outside, the stripes are mark.
    let outside = template.outside_mask();
    let mark = template.mark_mask();
    assert!(outside[0] && !mark[0]);
    let centre = usize::try_from(20 * FRAME.w + 30).expect("small frame");
    assert!(!outside[centre] && mark[centre]);
    let alpha_max = template.alpha_max();
    assert!((f64::from(alpha_max[0]) - 0.35).abs() < 0.01, "{alpha_max:?}");
}

#[test]
fn white_only_copies_are_refused_for_lack_of_contrast() {
    let mut library = empty_library();
    for page in 0..3 {
        library.offer(CopyWindow { bg: [255.0; 3], ..flat_copy("c1", page, 0, 0, 255.0) }).expect("valid copy");
    }
    match library.template() {
        Err(TemplateError::InsufficientBackgroundContrast { std_min, required }) => {
            assert!(std_min.abs() < 1e-9);
            assert!((required - MIN_BG_SPREAD).abs() < f64::EPSILON);
        }
        other => panic!("expected InsufficientBackgroundContrast, got {other:?}"),
    }
}

#[test]
fn an_empty_library_has_no_template() {
    assert_eq!(empty_library().template().map(|_| ()), Err(TemplateError::Empty));
}

#[test]
fn a_window_of_another_size_is_a_frame_mismatch() {
    let mut library = empty_library();
    let copy = CopyWindow { window: RgbImage::new(61, 40), ..flat_copy("c1", 0, 0, 0, 10.0) };
    assert_eq!(library.offer(copy), Err(LibraryError::FrameMismatch { expected: FRAME, got: Frame { w: 61, h: 40 } }));
    assert!(library.refs().is_empty() && library.groups().is_empty());
}

#[test]
fn frames_outside_the_side_range_are_refused() {
    for frame in [Frame { w: 0, h: 40 }, Frame { w: 60, h: 0 }, Frame { w: 1101, h: 40 }, Frame { w: 60, h: 1101 }] {
        assert_eq!(Library::new(frame, LibraryConstants::default()).map(|_| ()), Err(LibraryError::FrameTooLarge { frame }));
    }
    assert!(Library::new(Frame { w: 1100, h: 1100 }, LibraryConstants::default()).is_ok());
}

#[test]
fn a_copy_beyond_the_group_limit_is_refused_and_changes_nothing() {
    let mut library = empty_library();
    // Greys 8.1 apart never share a group (tolerance 8): 32 of them span 0..=251.1.
    for (page, step) in (0u32..).zip(0..crate::constants::MAX_GROUPS) {
        let bg = 8.1 * f64::from(u32::try_from(step).expect("small"));
        assert!(matches!(library.offer(flat_copy("c1", page, 0, 0, bg)), Ok(OfferOutcome::NewGroup { .. })), "group {step} at bg {bg}");
    }
    let refs = library.refs().len();
    // A red background matches no grey group.
    let red = CopyWindow { bg: [255.0, 0.0, 0.0], ..flat_copy("c1", 99, 0, 0, 0.0) };
    assert_eq!(library.offer(red), Ok(OfferOutcome::GroupLimit));
    assert_eq!(library.groups().len(), crate::constants::MAX_GROUPS);
    assert_eq!(library.refs().len(), refs);
    // A copy matching an existing group still merges.
    assert_eq!(library.offer(flat_copy("c1", 100, 0, 0, 3.0)), Ok(OfferOutcome::Merged { group: 0 }));
}

#[test]
fn out_of_range_constants_are_refused() {
    let base = LibraryConstants::default();
    for constants in [LibraryConstants { n_cap: 0, ..base }, LibraryConstants { bg_tol: 0.0, ..base }, LibraryConstants { min_bg_spread: -1.0, ..base }, LibraryConstants { same_pos: 1101, ..base }] {
        assert_eq!(Library::new(FRAME, constants).map(|_| ()), Err(LibraryError::BadConstants { constants }));
    }
    let nan = LibraryConstants { min_bg_spread: f64::NAN, ..base };
    assert!(matches!(Library::new(FRAME, nan), Err(LibraryError::BadConstants { .. })));
}

#[test]
fn backgrounds_outside_the_colour_range_are_refused() {
    let mut library = empty_library();
    for bg in [[f64::NAN, 0.0, 0.0], [256.0, 0.0, 0.0], [-0.5, 0.0, 0.0], [f64::INFINITY; 3]] {
        let copy = CopyWindow { bg, ..flat_copy("c1", 0, 0, 0, 0.0) };
        assert!(matches!(library.offer(copy), Err(LibraryError::BadBackground { .. })));
    }
    assert!(library.refs().is_empty());
}

#[test]
fn a_side_resting_on_one_copy_is_warned_about() {
    let mut library = empty_library();
    for page in 0..3 {
        library.offer(flat_copy("c1", page, 0, 0, 250.0)).expect("valid copy");
    }
    library.offer(flat_copy("c1", 9, 0, 0, 5.0)).expect("valid copy");
    assert_eq!(library.warnings(), vec![LibraryWarning::SingleCopyBackgroundSide { side: PickBackground::Dark }]);
    library.offer(flat_copy("c1", 10, 0, 0, 6.0)).expect("valid copy");
    assert_eq!(library.warnings(), Vec::new());
    assert_eq!(fixture_library().warnings(), Vec::new());
}
