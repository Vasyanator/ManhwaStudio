//! Tests of `grow` on the synthetic pages of `crate::test_page`: duplicates, flattest-first
//! order, the group cap, the recovered template and an extension from another chapter.

use std::sync::atomic::AtomicBool;

use super::*;
use crate::geometry::PageKey;
use crate::library::LibraryConstants;
use crate::search::{SearchTemplate, scan_page};
use crate::test_page::{C, W2, at, page_alpha, standard_build};

/// Builds from the standard picks with `constants`, scans the standard page as `chapter`, and
/// grows the library.
fn grown(constants: LibraryConstants, chapter: &str) -> (Library, GrowthReport) {
    let (page, build) = standard_build(constants);
    let mut library = build.library;
    let t = SearchTemplate::new(&library.template().expect("template")).expect("outside frame");
    let scan = scan_page(&t, &PageKey { chapter: chapter.to_owned(), page: 0 }, &page, &AtomicBool::new(false)).expect("scan runs");
    let report = grow(&mut library, scan.found).expect("growth succeeds");
    (library, report)
}

fn outcome_at(report: &GrowthReport, origin: [i64; 2]) -> Option<OfferOutcome> {
    let [x, y] = at(origin);
    report.offers.iter().find(|(c, _)| c.x == x && c.y == y).map(|(_, o)| *o)
}

#[test]
fn picks_found_again_are_duplicates_and_new_copies_join() {
    let (library, report) = grown(LibraryConstants::default(), "c1");
    let duplicates = report.offers.iter().filter(|(_, o)| matches!(o, OfferOutcome::Duplicate { .. })).count();
    assert_eq!(duplicates, 3);
    assert_eq!(outcome_at(&report, W2), Some(OfferOutcome::Merged { group: 0 }));
    assert_eq!(outcome_at(&report, C), Some(OfferOutcome::NewGroup { group: 2 }));
    assert_eq!(library.refs().len(), 5);
    assert!(report.offers.iter().all(|(c, _)| c.window.is_none()));
}

#[test]
fn copies_are_offered_flattest_first() {
    let (_, report) = grown(LibraryConstants::default(), "c1");
    assert!(report.offers.windows(2).all(|pair| pair[0].0.flat_std <= pair[1].0.flat_std));
}

#[test]
fn a_full_group_refuses_further_copies() {
    let constants = LibraryConstants { n_cap: 2, ..LibraryConstants::default() };
    let (library, report) = grown(constants, "c1");
    assert_eq!(outcome_at(&report, W2), Some(OfferOutcome::Full { group: 0 }));
    assert_eq!(library.groups()[0].n(), 2);
}

#[test]
fn the_grown_template_recovers_the_opacity() {
    let (library, _) = grown(LibraryConstants::default(), "c1");
    let template = library.template().expect("template");
    let mut worst = 0.0f64;
    for (index, &a) in template.a().iter().enumerate() {
        let (pixel, channel) = (index / 3, index % 3);
        let (x, y) = (u32::try_from(pixel % 60).unwrap_or(0), u32::try_from(pixel / 60).unwrap_or(0));
        worst = worst.max((f64::from(a) - page_alpha(x, y, channel)).abs());
    }
    assert!(worst < 0.01, "max |Δa| = {worst}");
}

#[test]
fn another_chapter_extends_the_library_and_keeps_the_frame() {
    let (mut library, _) = grown(LibraryConstants::default(), "c1");
    let before = library.refs().len();
    let frame = library.frame();
    let t = SearchTemplate::new(&library.template().expect("template")).expect("outside frame");
    let (page, _) = standard_build(LibraryConstants::default());
    let scan = scan_page(&t, &PageKey { chapter: "c2".to_owned(), page: 0 }, &page, &AtomicBool::new(false)).expect("scan runs");
    let report = grow(&mut library, scan.found).expect("growth succeeds");
    assert!(report.offers.iter().all(|(_, o)| !matches!(o, OfferOutcome::Duplicate { .. })));
    assert!(library.refs().len() > before);
    assert_eq!(library.frame(), frame);
}

#[test]
fn a_pool_copy_without_its_window_changes_nothing() {
    let (page, build) = standard_build(LibraryConstants::default());
    let mut library = build.library;
    let t = SearchTemplate::new(&library.template().expect("template")).expect("outside frame");
    let mut found = scan_page(&t, &PageKey { chapter: "c2".to_owned(), page: 0 }, &page, &AtomicBool::new(false)).expect("scan runs").found;
    let last = found.iter().rposition(|c| c.verdict == FoundVerdict::Pool).expect("a pool copy");
    found[last].window = None;
    let refs = library.refs().len();
    assert_eq!(grow(&mut library, found).err(), Some(LibraryError::FrameMismatch { expected: library.frame(), got: crate::geometry::Frame { w: 0, h: 0 } }));
    assert_eq!(library.refs().len(), refs);
}
