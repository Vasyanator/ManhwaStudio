/*
File: crates/ms-widgets/src/warning_mark.rs

Purpose:
A small painted warning triangle with a hover text, for a row or a line that must say "careful"
without a word of its own.

Key items:
- `warning_mark()`: allocates the mark and attaches the tooltip.

Notes:
Painted, not a glyph: `fonts/ui` is not guaranteed to hold U+26A0, and a tofu box warns nobody. The
colour is `ms_theme::status::WARNING`; the shape alone carries the meaning, the text is on hover.
*/

use eframe::egui;
use egui::{Pos2, Response, Sense, Shape, Stroke, Ui, Vec2, pos2, vec2};

/// Side of the mark's square, in points.
const MARK_SIZE: f32 = 14.0;
/// Width of the exclamation stroke, in points.
const BANG_WIDTH: f32 = 1.6;

/// The three corners of the triangle inscribed in the square of `side` around `center`, apex up.
fn triangle(center: Pos2, side: f32) -> Vec<Pos2> {
    let half = side / 2.0;
    vec![pos2(center.x, center.y - half), pos2(center.x + half, center.y + half), pos2(center.x - half, center.y + half)]
}

/// Draws the warning mark at the current position and shows `hover_text` on hover. The returned
/// response is hover-only: the mark takes no click, so it never steals one from a row.
pub fn warning_mark(ui: &mut Ui, hover_text: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(MARK_SIZE), Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let center = rect.center();
        painter.add(Shape::convex_polygon(triangle(center, MARK_SIZE), ms_theme::status::WARNING, Stroke::NONE));
        // Dark on the amber triangle, whatever the panel behind it.
        let bang = Stroke::new(BANG_WIDTH, egui::Color32::BLACK);
        painter.line_segment([center + vec2(0.0, -2.5), center + vec2(0.0, 2.0)], bang);
        painter.circle_filled(center + vec2(0.0, 4.5), BANG_WIDTH / 2.0, egui::Color32::BLACK);
    }
    response.on_hover_text(hover_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_triangle_stays_inside_its_square() {
        let center = pos2(10.0, 20.0);
        let rect = egui::Rect::from_center_size(center, Vec2::splat(MARK_SIZE));
        assert!(triangle(center, MARK_SIZE).into_iter().all(|corner| rect.contains(corner)));
    }
}
