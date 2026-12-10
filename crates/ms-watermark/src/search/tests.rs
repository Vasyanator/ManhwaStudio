//! Tests of the uniform-background search on the synthetic pages of `crate::test_page`.

use std::collections::BTreeSet;

use super::*;
use crate::geometry::Frame;
use crate::library::LibraryConstants;
use crate::test_page::{B, BLACK, C, T, W0, W1, W2, fill, flat_page, paste, standard_build, standard_page};

fn search_template() -> SearchTemplate {
    let (_, build) = standard_build(LibraryConstants::default());
    SearchTemplate::new(&build.library.template().expect("the standard picks yield a template")).expect("the template has an outside frame")
}

/// Scan knobs with the production budget and `limit`.
fn params(limit: usize) -> ScanParams<'static> {
    ScanParams { limit, band_bytes: INTEGRAL_BAND_BYTES, row_hook: None }
}

fn key() -> PageKey {
    PageKey { chapter: "c1".to_owned(), page: 0 }
}

fn positions(found: &[FoundCopy], verdict: FoundVerdict) -> BTreeSet<[i64; 2]> {
    found.iter().filter(|c| c.verdict == verdict).map(|c| [i64::from(c.x), i64::from(c.y)]).collect()
}

#[test]
fn the_pool_is_exactly_the_copies_on_flat_backgrounds() {
    let t = search_template();
    let scan = scan_page(&t, &key(), &standard_page(), &AtomicBool::new(false)).expect("scan runs");
    assert_eq!(positions(&scan.found, FoundVerdict::Pool), BTreeSet::from([W0, W1, W2, B, C]));
    assert!(!positions(&scan.found, FoundVerdict::NotFlat).contains(&T));
    assert!(scan.survivors >= 5);
    let black = scan.found.iter().find(|c| [i64::from(c.x), i64::from(c.y)] == B).expect("B is found");
    assert_eq!(black.bg, [6.0; 3]);
    assert!(black.window.is_some());
}

#[test]
fn a_page_smaller_than_the_frame_has_no_position() {
    let t = search_template();
    let scan = scan_page(&t, &key(), &flat_page(50, 800, [250; 3]), &AtomicBool::new(false)).expect("scan runs");
    assert!(scan.found.is_empty());
    assert_eq!(scan.survivors, 0);
}

#[test]
fn a_template_without_outside_pixels_cannot_be_searched() {
    let values = Frame { w: 60, h: 40 }.value_count().expect("small frame");
    let template = Template::from_arrays(Frame { w: 60, h: 40 }, vec![10.0; values], vec![0.5; values]);
    assert_eq!(SearchTemplate::new(&template).err(), Some(SearchSetupError::NoOutsideFrame));
}

#[test]
fn a_set_cancel_flag_stops_the_scan() {
    let t = search_template();
    assert_eq!(scan_page(&t, &key(), &standard_page(), &AtomicBool::new(true)).err(), Some(ScanError::Cancelled));
}

#[test]
fn too_many_survivors_give_up_on_the_page() {
    let t = search_template();
    let result = scan_page_limited(&t, &key(), &standard_page(), &AtomicBool::new(false), &params(2));
    // Collection stops at `limit + 1` stored positions.
    assert!(matches!(result, Err(ScanError::PrefilterIneffective { survivors: 3, limit: 2 })), "{:?}", result.map(|(scan, _)| scan.survivors));
}

#[test]
fn every_brute_force_pool_copy_survives_the_prefilter() {
    let t = search_template();
    let mut page = flat_page(260, 150, [250; 3]);
    fill(&mut page, crate::geometry::PxRect { x: 100, y: 60, w: 160, h: 90 }, BLACK);
    paste(&mut page, [20, 20], true);
    paste(&mut page, [180, 80], true);
    // A copy straddling the patch border: fits nowhere flat.
    paste(&mut page, [70, 95], true);

    let raw = page.as_raw();
    let (page_w, page_h) = (widen(page.width()), widen(page.height()));
    let mut candidates = Vec::new();
    for y in 0..=page_h - t.h {
        for x in 0..=page_w - t.w {
            let fit = fit_at(&t, raw, page_w, x, y);
            if is_candidate(fit) {
                candidates.push((Candidate { x, y, rms: fit.rms }, fit));
            }
        }
    }
    let brute = judge(&t, &key(), &page, &candidates);
    let brute_pool = positions(&brute, FoundVerdict::Pool);
    assert_eq!(brute_pool, BTreeSet::from([[20, 20], [180, 80]]));

    let (scan, survivors) = scan_page_limited(&t, &key(), &page, &AtomicBool::new(false), &params(MAX_SURVIVORS_PER_PAGE)).expect("scan runs");
    let survivors: BTreeSet<[i64; 2]> = survivors.iter().map(|&[x, y]| [i64::try_from(x).unwrap_or(-1), i64::try_from(y).unwrap_or(-1)]).collect();
    assert!(brute_pool.is_subset(&survivors));
    assert_eq!(positions(&scan.found, FoundVerdict::Pool), brute_pool);
}

#[test]
fn narrow_bands_find_exactly_what_one_band_finds() {
    let t = search_template();
    let page = standard_page();
    let cancel = AtomicBool::new(false);
    let (whole, whole_survivors) = scan_page_limited(&t, &key(), &page, &cancel, &params(MAX_SURVIVORS_PER_PAGE)).expect("scan runs");
    // A budget of 2·h rows: 15+ bands with h − 1 rows of overlap.
    let row_bytes = (widen(page.width()) + 1) * INTEGRAL_BYTES_PER_PIXEL;
    let narrow = ScanParams { limit: MAX_SURVIVORS_PER_PAGE, band_bytes: (2 * t.h + 1) * row_bytes, row_hook: None };
    let (banded, banded_survivors) = scan_page_limited(&t, &key(), &page, &cancel, &narrow).expect("scan runs");
    assert_eq!(banded_survivors, whole_survivors);
    let summary = |scan: &PageScan| scan.found.iter().map(|c| (c.x, c.y, c.verdict)).collect::<Vec<_>>();
    assert_eq!(summary(&banded), summary(&whole));
}

#[test]
fn a_budget_below_the_smallest_band_refuses_the_page() {
    let t = search_template();
    let page = standard_page();
    let row_bytes = (widen(page.width()) + 1) * INTEGRAL_BYTES_PER_PIXEL;
    let needed = (t.h + 1) * row_bytes;
    let tight = ScanParams { limit: MAX_SURVIVORS_PER_PAGE, band_bytes: needed - 1, row_hook: None };
    assert_eq!(scan_page_limited(&t, &key(), &page, &AtomicBool::new(false), &tight).err(), Some(ScanError::PageTooWideForBudget { width: page.width(), needed_bytes: needed, budget: needed - 1 }));
    // Exactly the smallest band works (one position row per band).
    let exact = ScanParams { band_bytes: needed, ..tight };
    assert!(scan_page_limited(&t, &key(), &page, &AtomicBool::new(false), &exact).is_ok());
}

#[test]
fn a_cancel_set_inside_a_band_is_honoured() {
    let t = search_template();
    let page = standard_page();
    let cancel = AtomicBool::new(false);
    let hook = |row: usize| {
        if row == 50 {
            cancel.store(true, Ordering::Relaxed);
        }
    };
    let mid_band = ScanParams { limit: MAX_SURVIVORS_PER_PAGE, band_bytes: INTEGRAL_BAND_BYTES, row_hook: Some(&hook) };
    // The standard page is a single band, so only a check inside the band can stop it.
    assert_eq!(scan_page_limited(&t, &key(), &page, &cancel, &mid_band).err(), Some(ScanError::Cancelled));
}
