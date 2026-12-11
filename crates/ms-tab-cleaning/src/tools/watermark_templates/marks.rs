/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/marks.rs

Purpose:
The canvas marks of the «Водяные знаки» tool: the boxes it paints over a page through
`CleaningTool::draw_page_marks` — the user's picks and, in a build or extension result, every
copy the search found, coloured by what the library did with it; and the copies a «Найти в
главе» detection found (`detection.rs` builds those marks from the tab's records).

Key structures:
- `MarkKind`: pick / accepted / refused (duplicate or full group) / not flat / found by a
  detection.
- `PageMark`: one box in DECODED page pixels plus the decoded size of its page.
- `ConfidenceLabel`: the ready text shown under one found copy (its confidence).

Key functions:
- `mark_screen_rect()`: decoded px -> screen rect inside the page's on-screen image rect (pure).
- `paint_page_marks()`: strokes the marks of one page.
- `label_shown()`, `label_origin()`: whether a found copy's label is shown at the current zoom
  and where its plate goes (pure).
- `paint_confidence_labels()`: the labels of one page, text on a dark plate.
- `bracket_segments()`, `paint_corner_brackets()`: the black-and-white corner brackets around a
  removed copy (removal layers, `removal/`).

Notes:
Paint only (the hook runs inside `CanvasView::draw`). Decoded px map onto the screen by the
ratio of the page's decoded size to its on-screen rect, through the tools' one
`overlay_rect_to_scene_rect`; the layout size of the canvas is never re-derived here. Colours
are the semantic canvas tokens of `ms_theme::canvas`. Labels are screen-constant (font size in
points, not page px) so they stay readable at any zoom, and are dropped when the mark is too
small on screen to carry one.
*/

use eframe::egui;
use ms_watermark::PxRect;

use super::super::base::overlay_rect_to_scene_rect;
use ms_canvas::OverlayRectPx;

/// Stroke width of a mark, in points.
const MARK_STROKE_WIDTH: f32 = 2.0;

/// Font size of a confidence label, in points (screen-constant: it does not follow the zoom).
const LABEL_FONT_SIZE: f32 = 11.0;
/// Horizontal / vertical padding of a label's plate around its text, in points.
const LABEL_PAD_X: f32 = 3.0;
const LABEL_PAD_Y: f32 = 1.0;
/// Gap between a mark's edge and its label's plate, in points.
const LABEL_GAP: f32 = 2.0;
/// Corner radius of a label's plate, in points.
const LABEL_CORNER_RADIUS: f32 = 2.0;
/// Smallest on-screen size (points) of a found copy's box that still gets a label. A label is
/// about 80 × 15 pt; under a box narrower than 40 pt (the chapter zoomed out) every copy's
/// label would be wider than the copy itself and the page would turn into a wall of text.
const LABEL_MIN_MARK_WIDTH: f32 = 40.0;
const LABEL_MIN_MARK_HEIGHT: f32 = 8.0;
/// How far above or below its box a label's plate can reach, with room to spare (a plate is
/// about 15 pt high plus `LABEL_GAP`), in points: the off-screen cull margin.
const LABEL_CULL_MARGIN: f32 = 40.0;

/// What a mark stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MarkKind {
    /// A window the user picked (or the window a build derived from a pick).
    Pick,
    /// A found copy the library accepted (new group or merged).
    Accepted,
    /// A found copy the library refused: already accepted (duplicate) or its group is full.
    Refused,
    /// A found copy whose surroundings are not flat enough to be offered.
    NotFlat,
    /// A copy a «Найти в главе» detection found.
    Found,
}

impl MarkKind {
    /// The semantic canvas colour of the kind.
    pub(super) fn colour(self) -> egui::Color32 {
        match self {
            Self::Pick => ms_theme::canvas::SELECTION,
            Self::Accepted => ms_theme::canvas::OCCUPIED,
            Self::Refused => ms_theme::canvas::NEUTRAL_BORDER,
            Self::NotFlat => ms_theme::canvas::REFUSED,
            Self::Found => ms_theme::canvas::FOUND,
        }
    }
}

/// One box on one page, in decoded page pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PageMark {
    /// Canvas page index (`Page::idx`).
    pub(super) page_idx: usize,
    /// The box, decoded page px.
    pub(super) rect: PxRect,
    /// `[width, height]` of the decoded page the box is expressed against.
    pub(super) page_size: [u32; 2],
    pub(super) kind: MarkKind,
}

/// The confidence label of one found copy, ready to paint (formatted when the snapshot was
/// built, never per frame).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ConfidenceLabel {
    /// The copy's box clipped to its page, decoded page px (the same box its mark strokes).
    pub(super) rect: PxRect,
    /// `[width, height]` of the decoded page the box is expressed against.
    pub(super) page_size: [u32; 2],
    /// The confidence in whole percent (`CopyPlacement::confidence_percent`).
    pub(super) percent: u8,
    /// The localized text (`detect_confidence_label`).
    pub(super) text: String,
}

/// Whether a found copy whose box is `screen` on screen gets its label: at least
/// `LABEL_MIN_MARK_WIDTH` × `LABEL_MIN_MARK_HEIGHT` points.
pub(super) fn label_shown(screen: egui::Rect) -> bool {
    screen.width() >= LABEL_MIN_MARK_WIDTH && screen.height() >= LABEL_MIN_MARK_HEIGHT
}

/// Top-left corner of a `size` label plate for the box `mark` (screen, already clipped to its
/// page) on a page shown in `image_rect`. The plate goes `LABEL_GAP` under the box when it fits
/// above the page's bottom edge; otherwise `LABEL_GAP` over the box's top when that fits under
/// the page's top edge; otherwise inside the box at its bottom. It must stay on the page because
/// the canvas paints page by page: anything past the bottom edge is covered by the next page's
/// image. Horizontally it starts at the box's left edge, moved left only as far as needed to
/// end at the page's right edge (never past the page's left edge).
pub(super) fn label_origin(image_rect: egui::Rect, mark: egui::Rect, size: egui::Vec2) -> egui::Pos2 {
    let below = mark.bottom() + LABEL_GAP;
    let above = mark.top() - LABEL_GAP - size.y;
    let y = if below + size.y <= image_rect.bottom() {
        below
    } else if above >= image_rect.top() {
        above
    } else {
        (mark.bottom() - size.y).max(mark.top())
    };
    let x = mark.left().min(image_rect.right() - size.x).max(image_rect.left());
    egui::pos2(x, y)
}

/// Paints the confidence labels of one page (`labels` = that page's) shown in `image_rect`:
/// the text in the found-mark colour on an `OUTLINE_BACKING` plate, so it reads on white paper
/// and black ink alike. A label whose box is too small on screen (`label_shown`) is skipped.
pub(super) fn paint_confidence_labels(painter: &egui::Painter, labels: &[ConfidenceLabel], image_rect: egui::Rect) {
    let colour = MarkKind::Found.colour();
    for label in labels {
        let Some(screen) = mark_screen_rect(image_rect, label.page_size, label.rect) else {
            continue;
        };
        // Vertical cull only: the plate stays within `LABEL_CULL_MARGIN` above or below its box,
        // while horizontally it may be pushed left of the box (`label_origin`).
        let clip = painter.clip_rect();
        if !label_shown(screen) || screen.top() - LABEL_CULL_MARGIN > clip.bottom() || screen.bottom() + LABEL_CULL_MARGIN < clip.top() {
            continue;
        }
        let galley = painter.layout_no_wrap(label.text.clone(), egui::FontId::proportional(LABEL_FONT_SIZE), colour);
        let size = galley.size() + egui::vec2(LABEL_PAD_X, LABEL_PAD_Y) * 2.0;
        let origin = label_origin(image_rect, screen, size);
        painter.rect_filled(egui::Rect::from_min_size(origin, size), LABEL_CORNER_RADIUS, ms_theme::canvas::OUTLINE_BACKING);
        painter.galley(origin + egui::vec2(LABEL_PAD_X, LABEL_PAD_Y), galley, colour);
    }
}

/// The screen rect of `rect` (decoded px of a `page_size` page) inside the page's on-screen
/// image rect `image_rect`. `None` for an empty page or box (nothing to paint).
pub(super) fn mark_screen_rect(image_rect: egui::Rect, page_size: [u32; 2], rect: PxRect) -> Option<egui::Rect> {
    let widen = |v: u32| usize::try_from(v).ok();
    let overlay = OverlayRectPx { x: widen(rect.x)?, y: widen(rect.y)?, w: widen(rect.w)?, h: widen(rect.h)? };
    overlay_rect_to_scene_rect(image_rect, widen(page_size[0])?, widen(page_size[1])?, overlay)
}

/// Longest leg of a corner bracket, in points (a short side gets a quarter of its length).
const BRACKET_MAX_LEG: f32 = 12.0;
/// Width of a bracket's dark stroke, in points.
const BRACKET_OUTER_WIDTH: f32 = 3.0;
/// Width of a bracket's light stroke drawn over the dark one, in points.
const BRACKET_INNER_WIDTH: f32 = 1.0;

/// The leg segments of the corner brackets of `rect` (screen): two legs per corner, each
/// `min(BRACKET_MAX_LEG, side / 4)` long, only the top corners when `top`, the bottom ones when
/// `bottom` (a copy crossing a page seam shows each half's own corners).
pub(super) fn bracket_segments(rect: egui::Rect, top: bool, bottom: bool) -> Vec<[egui::Pos2; 2]> {
    let leg_x = BRACKET_MAX_LEG.min(rect.width() / 4.0);
    let leg_y = BRACKET_MAX_LEG.min(rect.height() / 4.0);
    let mut segments = Vec::with_capacity(8);
    let mut corner = |at: egui::Pos2, dx: f32, dy: f32| {
        segments.push([at, at + egui::vec2(dx * leg_x, 0.0)]);
        segments.push([at, at + egui::vec2(0.0, dy * leg_y)]);
    };
    if top {
        corner(rect.left_top(), 1.0, 1.0);
        corner(rect.right_top(), -1.0, 1.0);
    }
    if bottom {
        corner(rect.left_bottom(), 1.0, -1.0);
        corner(rect.right_bottom(), -1.0, -1.0);
    }
    segments
}

/// Paints the corner brackets of `rect` (screen): a wide `CORNER_BRACKET_OUTER` stroke under a thin
/// `CORNER_BRACKET_INNER` one, so they read on any page. No full frame (user decision).
pub(super) fn paint_corner_brackets(painter: &egui::Painter, rect: egui::Rect, top: bool, bottom: bool) {
    let segments = bracket_segments(rect, top, bottom);
    for (width, colour) in [(BRACKET_OUTER_WIDTH, ms_theme::canvas::CORNER_BRACKET_OUTER), (BRACKET_INNER_WIDTH, ms_theme::canvas::CORNER_BRACKET_INNER)] {
        for segment in &segments {
            painter.line_segment(*segment, egui::Stroke::new(width, colour));
        }
    }
}

/// Strokes every mark of `marks` that lies on `page_idx`, inside the page's on-screen image
/// rect. Pick marks are painted last so a found copy never hides a pick.
pub(super) fn paint_page_marks(painter: &egui::Painter, marks: &[PageMark], page_idx: usize, image_rect: egui::Rect) {
    let on_page = |mark: &&PageMark| mark.page_idx == page_idx;
    let found = marks.iter().filter(on_page).filter(|mark| mark.kind != MarkKind::Pick);
    let picks = marks.iter().filter(on_page).filter(|mark| mark.kind == MarkKind::Pick);
    for mark in found.chain(picks) {
        if let Some(screen) = mark_screen_rect(image_rect, mark.page_size, mark.rect) {
            painter.rect_stroke(screen, 0.0, egui::Stroke::new(MARK_STROKE_WIDTH, mark.kind.colour()), egui::StrokeKind::Inside);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_maps_by_the_decoded_size_ratio() {
        let image_rect = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(500.0, 1000.0));
        // A 1000 × 2000 decoded page shown at half size.
        let screen = mark_screen_rect(image_rect, [1000, 2000], PxRect { x: 200, y: 400, w: 100, h: 60 }).expect("a box on a page maps");
        assert!((screen.min.x - 200.0).abs() < 1e-3 && (screen.min.y - 250.0).abs() < 1e-3, "{screen:?}");
        assert!((screen.width() - 50.0).abs() < 1e-3 && (screen.height() - 30.0).abs() < 1e-3, "{screen:?}");
    }

    #[test]
    fn an_empty_page_or_box_maps_to_nothing() {
        let image_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(10.0, 10.0));
        assert!(mark_screen_rect(image_rect, [0, 10], PxRect { x: 0, y: 0, w: 2, h: 2 }).is_none());
        assert!(mark_screen_rect(image_rect, [10, 10], PxRect { x: 0, y: 0, w: 0, h: 2 }).is_none());
    }

    #[test]
    fn a_label_goes_under_its_box_inside_the_page() {
        let page = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(500.0, 1000.0));
        let size = egui::vec2(80.0, 15.0);
        let mark = egui::Rect::from_min_size(egui::pos2(100.0, 200.0), egui::vec2(120.0, 40.0));
        assert_eq!(label_origin(page, mark, size), egui::pos2(100.0, 240.0 + LABEL_GAP));
        // A box clipped at the page bottom: under it would be the next page, so over its top.
        let bottom = egui::Rect::from_min_max(egui::pos2(100.0, 980.0), egui::pos2(220.0, 1000.0));
        assert_eq!(label_origin(page, bottom, size), egui::pos2(100.0, 980.0 - LABEL_GAP - 15.0));
        // A box filling the page's height: inside it, at its bottom.
        let tall = egui::Rect::from_min_max(egui::pos2(100.0, 0.0), egui::pos2(220.0, 1000.0));
        assert_eq!(label_origin(page, tall, size), egui::pos2(100.0, 985.0));
        // A box at the page's right edge: the plate ends at the edge.
        let right = egui::Rect::from_min_size(egui::pos2(450.0, 200.0), egui::vec2(50.0, 40.0));
        assert_eq!(label_origin(page, right, size).x, 420.0);
    }

    #[test]
    fn the_label_anchor_follows_the_clipped_box() {
        // A 100 × 100 page shown 1:1; a 40 × 20 window at y 90 keeps 10 rows on its page.
        let page = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 100.0));
        let clipped = mark_screen_rect(page, [100, 100], PxRect { x: 10, y: 90, w: 40, h: 10 }).expect("on the page");
        let origin = label_origin(page, clipped, egui::vec2(30.0, 10.0));
        assert!(origin.y + 10.0 <= clipped.top(), "over the clipped box, never past the page: {origin:?}");
    }

    #[test]
    fn a_box_too_small_on_screen_gets_no_label() {
        let at = |w: f32, h: f32| egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h));
        assert!(label_shown(at(LABEL_MIN_MARK_WIDTH, LABEL_MIN_MARK_HEIGHT)));
        assert!(!label_shown(at(LABEL_MIN_MARK_WIDTH - 1.0, 50.0)));
        assert!(!label_shown(at(200.0, LABEL_MIN_MARK_HEIGHT - 1.0)));
    }

    #[test]
    fn brackets_take_a_quarter_of_a_short_side_and_only_the_corners_asked() {
        let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(100.0, 20.0));
        let all = bracket_segments(rect, true, true);
        assert_eq!(all.len(), 8);
        assert_eq!(all[0], [egui::pos2(10.0, 20.0), egui::pos2(22.0, 20.0)], "a long side: the 12 pt leg");
        assert_eq!(all[1], [egui::pos2(10.0, 20.0), egui::pos2(10.0, 25.0)], "a 20 pt side: a quarter");
        assert_eq!(all[7], [egui::pos2(110.0, 40.0), egui::pos2(110.0, 35.0)]);
        let top_only = bracket_segments(rect, true, false);
        assert_eq!(top_only.len(), 4);
        assert!(top_only.iter().all(|segment| (segment[0].y - 20.0).abs() < f32::EPSILON));
        assert!(bracket_segments(rect, false, false).is_empty());
    }

    #[test]
    fn each_kind_has_its_canvas_colour() {
        assert_eq!(MarkKind::Pick.colour(), ms_theme::canvas::SELECTION);
        assert_eq!(MarkKind::Accepted.colour(), ms_theme::canvas::OCCUPIED);
        assert_eq!(MarkKind::Refused.colour(), ms_theme::canvas::NEUTRAL_BORDER);
        assert_eq!(MarkKind::NotFlat.colour(), ms_theme::canvas::REFUSED);
        assert_eq!(MarkKind::Found.colour(), ms_theme::canvas::FOUND);
    }
}
