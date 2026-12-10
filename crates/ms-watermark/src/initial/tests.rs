//! Tests of `build_initial` on the synthetic pages of `crate::test_page`: the recovered frame
//! and origins, and one test per typed failure.

use super::*;
use crate::test_page::{B, W0, W1, W2, at, fill, flat_page, inputs, paste, rect_around, standard_build, standard_page, standard_rects};

fn build(page: &RgbImage, rects: &[PxRect]) -> Result<InitialBuild, BuildError> {
    build_initial(&inputs(page, "c1", 0, rects), LibraryConstants::default())
}

#[test]
fn the_frame_is_the_mark_box_plus_the_margin_and_origins_are_recovered() {
    let (_, build) = standard_build(LibraryConstants::default());
    // The mark covers window columns 6..54 and rows 6..34 of the 60 × 40 fixture frame.
    assert_eq!(build.library.frame(), Frame { w: 60, h: 40 });
    assert_eq!(build.pick_origins, vec![at(W0), at(W1), at(B)]);
    // W1's copy sits 4 px further right and 3 px higher in its rectangle; B's 2 left, 2 lower.
    let offsets: Vec<[i32; 2]> = build.pick_alignments.iter().map(|a| a.offset).collect();
    assert_eq!(offsets, vec![[0, 0], [4, -3], [-2, 2]]);
    assert_eq!(build.pick_alignments[0].score, None);
    assert!(build.pick_alignments[1].score.is_some_and(|s| s > 0.99), "{:?}", build.pick_alignments);
    assert!(build.pick_alignments.iter().all(|a| a.realign == [0, 0]));
    assert_eq!(build.pick_offers, vec![Some(OfferOutcome::NewGroup { group: 0 }), Some(OfferOutcome::Merged { group: 0 }), Some(OfferOutcome::NewGroup { group: 1 })]);
    assert_eq!(build.warnings, vec![BuildWarning::Library(LibraryWarning::SingleCopyBackgroundSide { side: PickBackground::Dark })]);
    assert_eq!(build.library.refs()[2].bg, [6.0; 3]);
}

#[test]
fn two_to_four_picks_are_required() {
    let page = standard_page();
    let rects = standard_rects();
    assert_eq!(build(&page, &rects[..1]).err(), Some(BuildError::PickCount { got: 1 }));
    let five = [rects.clone(), vec![rect_around(W2, 10, 10), rect_around(W2, 11, 10)]].concat();
    assert_eq!(build(&page, &five).err(), Some(BuildError::PickCount { got: 5 }));
}

#[test]
fn both_background_sides_are_required() {
    let page = standard_page();
    let light = [rect_around(W0, 10, 10), rect_around(W1, 10, 10), rect_around(W2, 10, 10)];
    assert_eq!(build(&page, &light).err(), Some(BuildError::MissingBackgroundSide { missing: PickBackground::Dark }));
}

#[test]
fn invalid_pick_rectangles_are_refused() {
    let page = standard_page();
    let mut rects = standard_rects();
    rects[1].w = 40;
    assert_eq!(build(&page, &rects).err(), Some(BuildError::Pick { pick: 1, source: PickError::TooSmall { w: 40, h: 60, min: 50 } }));
    let mut rects = standard_rects();
    rects[2].x = 650;
    assert_eq!(build(&page, &rects).err(), Some(BuildError::Pick { pick: 2, source: PickError::OutsidePage }));
    let wide = flat_page(1200, 200, [250; 3]);
    let rects = [PxRect { x: 0, y: 0, w: 1025, h: 60 }, PxRect { x: 0, y: 100, w: 60, h: 60 }];
    assert_eq!(build(&wide, &rects).err(), Some(BuildError::Pick { pick: 0, source: PickError::TooLarge { w: 1025, h: 60, max: 1024 } }));
}

#[test]
fn a_flat_reference_has_no_mark() {
    let page = standard_page();
    let rects = [PxRect { x: 250, y: 150, w: 80, h: 60 }, rect_around(B, 8, 12)];
    assert_eq!(build(&page, &rects).err(), Some(BuildError::NoMarkInReference { reference: 0 }));
}

#[test]
fn a_reference_rectangle_through_the_mark_is_refused() {
    let page = standard_page();
    let rects = [PxRect { x: 120, y: 50, w: 80, h: 60 }, rect_around(B, 8, 12)];
    assert_eq!(build(&page, &rects).err(), Some(BuildError::ReferenceCutsMark { reference: 0 }));
}

#[test]
fn a_different_mark_disagrees() {
    let mut page = standard_page();
    paste(&mut page, [250, 150], false);
    let rects = [rect_around(W0, 10, 10), rect_around([250, 150], 10, 10), rect_around(B, 8, 12)];
    let error = build(&page, &rects).err();
    assert!(matches!(error, Some(BuildError::PicksDisagree { pick: 1, .. })), "{error:?}");
}

#[test]
fn a_page_edge_cutting_into_a_mark_is_refused() {
    let mut page = flat_page(690, 500, [250; 3]);
    paste(&mut page, W0, true);
    fill(&mut page, PxRect { x: 0, y: 300, w: 200, h: 160 }, [6; 3]);
    // The window starts 8 px left of the page: the 6 px margin and 2 mark columns are cut.
    paste(&mut page, [-8, 340], true);
    let rects = [rect_around(W0, 10, 10), PxRect { x: 0, y: 328, w: 80, h: 60 }];
    assert_eq!(build(&page, &rects).err(), Some(BuildError::MarkTrimmedAtEdge { pick: 1 }));
}

#[test]
fn a_context_smaller_than_required_is_a_caller_error() {
    let page = standard_page();
    let rects = standard_rects();
    let mut picks = inputs(&page, "c1", 0, &rects);
    let rect = rects[1];
    picks[1].context = image::imageops::crop_imm(&page, rect.x, rect.y, rect.w, rect.h).to_image();
    picks[1].context_origin = [rect.x, rect.y];
    assert_eq!(build_initial(&picks, LibraryConstants::default()).err(), Some(BuildError::ContextMismatch { pick: 1 }));
}

#[test]
fn backgrounds_too_alike_yield_no_template() {
    let mut page = flat_page(690, 500, [140; 3]);
    fill(&mut page, PxRect { x: 300, y: 250, w: 200, h: 160 }, [118; 3]);
    for origin in [W0, W1, [350, 300]] {
        paste(&mut page, origin, true);
    }
    let rects = [rect_around(W0, 10, 10), rect_around(W1, 10, 10), rect_around([350, 300], 10, 10)];
    let error = build(&page, &rects).err();
    assert!(matches!(error, Some(BuildError::Template(TemplateError::InsufficientBackgroundContrast { .. }))), "{error:?}");
}
