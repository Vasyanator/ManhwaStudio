/*
File: crates/ms-tab-cleaning/src/tools/watermark_templates/marks.rs

Purpose:
The canvas marks of the «Водяные знаки» tool: the boxes it paints over a page through
`CleaningTool::draw_page_marks` — the user's picks and, in a build or extension result, every
copy the search found, coloured by what the library did with it.

Key structures:
- `MarkKind`: pick / accepted / refused (duplicate or full group) / not flat.
- `PageMark`: one box in DECODED page pixels plus the decoded size of its page.

Key functions:
- `mark_screen_rect()`: decoded px -> screen rect inside the page's on-screen image rect (pure).
- `paint_page_marks()`: strokes the marks of one page.

Notes:
Paint only (the hook runs inside `CanvasView::draw`). Decoded px map onto the screen by the
ratio of the page's decoded size to its on-screen rect, through the tools' one
`overlay_rect_to_scene_rect`; the layout size of the canvas is never re-derived here. Colours
are the semantic canvas tokens of `ms_theme::canvas`.
*/

use eframe::egui;
use ms_watermark::PxRect;

use super::super::base::overlay_rect_to_scene_rect;
use ms_canvas::OverlayRectPx;

/// Stroke width of a mark, in points.
const MARK_STROKE_WIDTH: f32 = 2.0;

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
}

impl MarkKind {
    /// The semantic canvas colour of the kind.
    pub(super) fn colour(self) -> egui::Color32 {
        match self {
            Self::Pick => ms_theme::canvas::SELECTION,
            Self::Accepted => ms_theme::canvas::OCCUPIED,
            Self::Refused => ms_theme::canvas::NEUTRAL_BORDER,
            Self::NotFlat => ms_theme::canvas::REFUSED,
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

/// The screen rect of `rect` (decoded px of a `page_size` page) inside the page's on-screen
/// image rect `image_rect`. `None` for an empty page or box (nothing to paint).
pub(super) fn mark_screen_rect(image_rect: egui::Rect, page_size: [u32; 2], rect: PxRect) -> Option<egui::Rect> {
    let widen = |v: u32| usize::try_from(v).ok();
    let overlay = OverlayRectPx { x: widen(rect.x)?, y: widen(rect.y)?, w: widen(rect.w)?, h: widen(rect.h)? };
    overlay_rect_to_scene_rect(image_rect, widen(page_size[0])?, widen(page_size[1])?, overlay)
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
    fn each_kind_has_its_canvas_colour() {
        assert_eq!(MarkKind::Pick.colour(), ms_theme::canvas::SELECTION);
        assert_eq!(MarkKind::Accepted.colour(), ms_theme::canvas::OCCUPIED);
        assert_eq!(MarkKind::Refused.colour(), ms_theme::canvas::NEUTRAL_BORDER);
        assert_eq!(MarkKind::NotFlat.colour(), ms_theme::canvas::REFUSED);
    }
}
