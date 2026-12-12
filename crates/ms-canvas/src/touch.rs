/*
File: crates/ms-canvas/src/touch.rs

Purpose:
The canvas side of finger gestures. `ms_input::touch` (driven by the shell's raw-input
hook) decides which touches belong to this canvas and turns them into typed output; this file
publishes the canvas surface to it and applies what comes back: pan / pinch through the same
view anchor the wheel zoom uses, and the long-press point that opens the page context menu.

Main responsibilities:
- `CanvasView::touch_owner_id`: the content-named owner id of this canvas;
- publish the `TouchSurface` (scroll viewport minus the holes where egui keeps the touch:
  on-top bubbles, aside cards, scrollbars, the bottom hint) once per frame;
- take the frame's `TouchOutput` and apply its navigation (zoom about the previous centroid,
  then move it onto the new one; pan only while a claim locks the view);
- declare the long-press selection on the surface while the input router would claim a finger's
  long-press drag for a declared touch binding (`InputFrame::touch_selection_available`); the
  drag itself reaches the tab as the router's claim (`InputFrame::claimed`), not through here;
- deselect the selected bubble on a finger tap on bare page, through the same rule as the mouse
  page click (`touch_tap_deselects_bubble` -> `scene.rs::deselect_bubble_at_page_point`), and
  hand the tap point to the tab (`touch_tap`) for its dismiss/commit decisions and layer
  selection; the armed long-press point
  (`touch_long_press_armed_at`) and lift (`touch_long_press_at`), so a tab can find what a
  long-press is on and open that object's menu instead of the page menu;
- publish the tab's drag regions (`add_touch_drag_region`: objects a finger drags without a
  long-press) and hand their drag back (`touch_region_drag`);
- draw the armed long-press feedback marker.

Key functions:
- `CanvasView::touch_owner_id`
- `CanvasView::take_touch_output_for_frame` / `apply_touch_navigation`
- `CanvasView::publish_touch_surface` / `draw_touch_long_press_feedback`
- `CanvasView::touch_tap_deselects_bubble` / `note_bubble_page_widget_rect`
- `CanvasView::touch_tap` / `touch_long_press_armed_at` / `touch_long_press_at` /
  `add_touch_drag_region` / `touch_region_drag`
- `context_menu_open_pos`: the one rule for "where does the page menu open this frame".

Notes:
The page context menu itself stays in `scene.rs::handle_canvas_page_interactions`; a long-press
reaches it through `context_menu_open_pos` and the same target code as a secondary click.
The canvas itself has no selection target: every selection drag lives in a tab crate (Translation
OCR / crop rectangles, Typing create rectangle, Cleaning strokes and region tools) as a declared
`Touch(LongPressDrag)` binding the router claims; without one a drag after an armed long-press
pans.

Contracts:
- The canvas never reads `Event::Touch` or `multi_touch()` itself. Owner id =
  `Id::new(("ms_canvas.touch_surface", scroll_area_id_salt))`, content-named and distinct per tab
  canvas; tabs pass it to `ms_input::touch::publish_capture_layer` for their capture overlays.
- Surface (published last in `draw`): `scroll_inner_rect`; holes = on-top hit rects, aside card hit
  rects (`scene.aside_card_hit_rects`), the scrollbar rects, the bottom-hint rect and the small
  bubble handles (`scene.handle_hit_rects`: rect / image-area resize handles and movable anchors,
  each grown by egui's `interact_radius`, collected through `note_touch_handle_hole`). Windows and
  dock panels need no hole (non-background layers are never claimed). The large image-bubble rects
  and text areas are NOT holes: a finger there pans.
- Navigation (`apply_input_frame`, after the zoom paths): `take_touch_output_for_frame` runs every
  frame (it also schedules the long-press repaint). `apply_touch_navigation` captures
  `capture_pending_view_anchor(prev_centroid, centroid)` at the OLD zoom, then multiplies the zoom
  (clamped to `CANVAS_ZOOM_MIN..=CANVAS_ZOOM_MAX`); under a claim lock only the pan applies. A zoom
  anchor already recorded this frame wins and that frame's finger delta is dropped (pinned by
  `zoom_anchor_capture_matches_frozen_characterization`). The router's axis lock and the fling after
  a locked lift arrive as ordinary navigation frames (a fling frame has `touches == 0` and asks for
  the next frame), so the canvas keeps no kinetic state.
- Tap: `touch_tap()` is valid from `draw`'s input step on. Keyboard focus is surrendered by the
  router itself (as egui does for the click it strips), so a focused bubble field commits and
  unfocuses. The canvas' ONE tap action is the bare-page deselect: a tap that the stripped primary
  click would have delivered to a page row clears the bubble selection through the mouse page
  click's own rule (`deselect_bubble_at_page_point`; gates in `touch_tap_deselects_bubble`: row
  rect, no zoom drag / claim / armed tool mode, no foreign layer on top, not
  on a bubble or a click-sensing bubble widget on the page, no pending placement). A tap on a
  bubble card or field is a hole and never reaches this code, so the bubble stays selected.
  `CanvasHooks::on_page_click` is not asked for a tap. A tab may use the tap only where a mouse
  click OUTSIDE something dismisses / commits it (Typing create editor) and to select its own
  layers (Typing); both apply independently of the canvas deselect. Bubble placement, aside
  selection, Translation line presses and Cleaning / PS tools stay mouse-only.
- Long-press menu: `scene.touch_long_press_at` reaches `handle_canvas_page_interactions`; the menu
  is drawn with `ms_input::touch::context_menu_popup(response, long_press)`, never
  `response.context_menu` (it anchors at a hover position a finger does not have), behind the same
  gates as a secondary click (`zoom_drag_active`, `suppress_canvas_page_context_menu`). The armed
  long-press draws a ring while held.
- Tab object menus: a tab opening its own object's menu answers `suppress_canvas_page_context_menu`
  for that press (the page menu runs BEFORE the top-left hook, so it decides from the armed point
  of earlier frames; Typing: `tab/touch_layers.rs`) and opens it with
  `context_menu_popup(response, Some(point))`.
- Drag regions (`add_touch_drag_region`, one frame, drained into `TouchSurface::drag_regions`) and
  their drag (`touch_region_drag`) are a channel of their own, never a long-press claim; the canvas
  does nothing with either.
*/

use super::types::CanvasScenePageFrame;
use super::{CANVAS_ZOOM_MAX, CANVAS_ZOOM_MIN, CanvasView};
use eframe::egui;
use egui::{Id, LayerId, Pos2, Rect, Stroke};
use ms_input::touch::{self, TouchNavigation, TouchSelection, TouchSurface};

/// Radius (screen points) of the armed long-press feedback ring: about a fingertip, so the
/// marker stays visible around the finger that covers its center.
const LONG_PRESS_FEEDBACK_RADIUS_PT: f32 = 28.0;

/// Builds the touch owner id of a canvas whose scroll area uses `scroll_area_id_salt`.
///
/// Content-named (never an instance counter): every `StudioApp` rebuild in the same
/// `egui::Context` gets the same id for the same tab canvas, and canvases of different tabs
/// differ because their scroll salts differ.
#[must_use]
fn touch_owner_id_for_salt(scroll_area_id_salt: &'static str) -> Id {
    Id::new(("ms_canvas.touch_surface", scroll_area_id_salt))
}

/// Where the page context menu of one page row opens this frame, or `None`.
///
/// `secondary_click_pos` is the interact position of a secondary click on the row (mouse or
/// pen barrel, or egui's own long-touch on an unclaimed touch); `long_press_at` is the router's
/// finger long-press point. The long-press counts only inside `row_rect`, the row's response
/// rect — the same area a secondary click must land in to reach the row. Both are resolved
/// into a target by the same code afterwards.
#[must_use]
pub(super) fn context_menu_open_pos(
    secondary_click_pos: Option<Pos2>,
    long_press_at: Option<Pos2>,
    row_rect: Rect,
) -> Option<Pos2> {
    secondary_click_pos.or_else(|| long_press_at.filter(|pos| row_rect.contains(*pos)))
}

impl CanvasView {
    /// Adds, for THIS frame, a drag region of the touch surface (`TouchSurface::drag_regions`):
    /// a closed outline (screen points, even-odd rule) of an object a lone finger drags right
    /// away, without a long-press. Its drag arrives as [`Self::touch_region_drag`] — never as a
    /// pan or a long-press selection — and a touch there still taps and long-presses.
    ///
    /// One-frame: the publication at the end of `draw` drains the list. Call it before `draw` or from a hook inside `draw` with `&mut
    /// CanvasView`; the router tests a finger against the regions of the frame before its claim.
    pub fn add_touch_drag_region(&mut self, outline: Vec<Pos2>) {
        self.scene.touch_drag_regions.push(outline);
    }

    /// This frame's drag of a finger that started in one of this canvas' drag regions
    /// ([`Self::add_touch_drag_region`]), if one is running. Valid from `draw`'s input step on;
    /// reported every frame while it lasts, `began` on its first frame and `end` on its last.
    #[must_use]
    pub fn touch_region_drag(&self) -> Option<TouchSelection> {
        self.scene.touch_region_drag
    }

    /// This frame's finger tap on this canvas (the press point, screen points), if any.
    ///
    /// A tap is a lone finger lifted within the click distance before its long-press armed
    /// (`TouchOutput::tap_at`). Valid from `draw`'s input step on, and reported on the lift frame
    /// only. The router already surrendered keyboard focus for it, and the canvas' page pass
    /// already applied its only tap action, the bare-page bubble deselect
    /// (`touch_tap_deselects_bubble`). A tab may use it only for
    /// what a mouse click OUTSIDE something does (dismiss / commit, e.g. the typing create editor)
    /// and for selecting / deselecting its own layers (the typing text layers); never to place or
    /// paint — every other bare-canvas click action stays mouse-only.
    #[must_use]
    pub fn touch_tap(&self) -> Option<Pos2> {
        self.scene.touch_tap_at
    }

    /// This frame's armed finger long-press on this canvas (the press point, screen points): the
    /// finger is still down and has not moved beyond the click distance (`TouchOutput::
    /// long_press_armed_at`). Reported on every frame while armed, from `draw`'s input step on.
    ///
    #[must_use]
    pub fn touch_long_press_armed_at(&self) -> Option<Pos2> {
        self.scene.touch_long_press_armed_at
    }

    /// This frame's finger long-press lifted without moving on this canvas (the press point,
    /// screen points; `TouchOutput::long_press_at`), lift frame only, valid from `draw`'s input
    /// step on. The canvas opens its page menu there unless the tab suppresses it
    /// (`CanvasHooks::suppress_canvas_page_context_menu`); a tab whose own object sits under the
    /// press opens that object's menu instead (Typing text layers).
    #[must_use]
    pub fn touch_long_press_at(&self) -> Option<Pos2> {
        self.scene.touch_long_press_at
    }

    /// Stable id under which this canvas publishes its touch surface and takes its touch
    /// output (`ms_input::touch`). Tabs pass it to `touch::publish_capture_layer` for
    /// their capture overlays, so a finger pans under them too.
    #[must_use]
    pub fn touch_owner_id(&self) -> Id {
        touch_owner_id_for_salt(self.scroll_area_id_salt)
    }

    /// Takes this frame's touch output (once per frame; it also schedules the router's
    /// long-press repaint), applies its navigation and keeps the long-press points for the
    /// scene pass. Called from `apply_input_frame` after the zoom paths.
    pub(super) fn take_touch_output_for_frame(&mut self, ctx: &egui::Context, canvas_rect: Rect) {
        let output = touch::take_touch_output(ctx, self.touch_owner_id());
        self.scene.touch_long_press_at = output.long_press_at;
        self.scene.touch_long_press_armed_at = output.long_press_armed_at;
        self.scene.touch_region_drag = output.region_drag;
        self.scene.touch_tap_at = output.tap_at;
        if let Some(navigation) = output.navigation
            && self.apply_touch_navigation(navigation, canvas_rect)
        {
            ctx.request_repaint();
        }
    }

    /// Applies one frame of finger navigation; returns whether the view will move.
    ///
    /// Zoom is multiplied by `zoom_factor` (clamped to the canvas zoom range) unless a claim locks
    /// the view (`view_locked_by_claim`), in which case only the pan applies. The anchor is captured at the OLD
    /// zoom, then the zoom changes, so the scene pass places the world point that was under
    /// `prev_centroid` under `centroid`. A zoom or view request already recorded this frame (a
    /// Ctrl+wheel or keyboard zoom, a public zoom setter) wins: its anchor was captured against
    /// the same scroll offset and must not be overwritten with a mismatched one, so this frame's
    /// finger movement is dropped.
    pub(super) fn apply_touch_navigation(
        &mut self,
        navigation: TouchNavigation,
        fallback_rect: Rect,
    ) -> bool {
        if self.scene.pending_zoom_anchor.is_some() {
            return false;
        }
        let old_zoom = self.state.zoom;
        let new_zoom = if self.scene.view_locked_by_claim {
            old_zoom
        } else {
            (old_zoom * navigation.zoom_factor).clamp(CANVAS_ZOOM_MIN, CANVAS_ZOOM_MAX)
        };
        let zoom_changes = (new_zoom - old_zoom).abs() > f32::EPSILON;
        if !zoom_changes && navigation.pan_delta().length_sq() <= f32::EPSILON {
            return false;
        }
        self.capture_pending_view_anchor(
            navigation.prev_centroid,
            navigation.centroid,
            fallback_rect,
        );
        if zoom_changes {
            self.state.zoom = new_zoom;
        }
        self.scene.pending_zoom_anchor.is_some()
    }

    /// Publishes this canvas' touch surface for the router's next frame.
    ///
    /// Called at the end of `draw`, after every per-frame rect it uses is final: the scroll
    /// viewport (`scroll_inner_rect`), the on-top bubble and aside card hit rects, the
    /// scrollbars and the bottom hint. Floating windows and dock panels are not holes: they sit
    /// on non-background layers, which the router never claims on.
    pub(super) fn publish_touch_surface(&mut self, ctx: &egui::Context) {
        if let Some(surface) = self.take_touch_surface() {
            touch::publish_surface(ctx, surface);
        }
    }

    /// Builds this frame's touch surface (`None` before the first scene pass) and consumes the
    /// one-frame drag regions whether or not a surface results. A long-press drag selects while
    /// the input router would claim it for a declared touch binding
    /// (`InputFrame::touch_selection_available`, P8).
    fn take_touch_surface(&mut self) -> Option<TouchSurface> {
        let long_press_selection = self.input_frame.as_ref().is_some_and(|frame| frame.touch_selection_available(self.view_id()));
        let drag_regions = std::mem::take(&mut self.scene.touch_drag_regions);
        let rect = self.scene.scroll_inner_rect?;
        Some(TouchSurface {
            owner: self.touch_owner_id(),
            rect,
            holes: self.touch_surface_holes(),
            long_press_selection,
            drag_regions,
        })
    }

    /// Records the hit rect of one small bubble handle drawn this frame as a touch hole,
    /// grown by egui's interact radius — the slack egui's own hit test gives a pointer around
    /// the widget (read from the global style, as that hit test does,
    /// `egui-0.36.2/src/context.rs:486`) — so every touch that would hit the handle stays
    /// with egui.
    pub(super) fn note_touch_handle_hole(&mut self, ui: &egui::Ui, hit_rect: Rect) {
        let radius = ui.ctx().global_style().interaction.interact_radius;
        self.scene.handle_hit_rects.push(hit_rect.expand(radius));
    }

    /// Records `rect` (screen points), a click-sensing bubble widget drawn on the page this frame,
    /// for the tap deselect (`scene.bubble_page_widget_rects`). Skipped while the bubble widgets
    /// sense hover only (`bubble_widgets_locked`): a mouse click then falls through to the page
    /// row and deselects, so a tap there must too.
    pub(super) fn note_bubble_page_widget_rect(&mut self, rect: Rect) {
        if !self.bubble_widgets_locked() {
            self.scene.bubble_page_widget_rects.push(rect);
        }
    }

    /// Applies this frame's finger tap to the bubble selection of one page row: the tap clears the
    /// selection exactly where a primary mouse click would have reached the row and deselected
    /// (`deselect_bubble_at_page_point`). Returns whether a selection was cleared.
    ///
    /// `row_rect` / `row_layer` are the page row response's rect and layer. The tap counts only
    /// when every gate the mouse click passes holds for it too:
    /// - it lies inside `row_rect` (the area a click must land in to reach the row);
    /// - no zoom drag runs (`zoom_drag_active`), the input frame exists and is not suppressed;
    /// - no canvas-wide gesture owns the canvas: none is claimed or armed on this view (while a
    ///   tool mode owns the canvas, the mouse press goes to the capture area, not the row). A
    ///   long-press-drag binding being available (`touch_selection_available`) does NOT block a
    ///   tap: it only arms on a long press, and the Translation tab keeps one available at all
    ///   times, so gating on it would make the tap never deselect there;
    /// - the topmost interactable layer at the tap is none or the row's own (a tab's capture
    ///   overlay, such as the region-edit frame or the raised canvas capture area, takes the click);
    /// - it is not inside a click-sensing bubble widget drawn on the page this frame
    ///   (`bubble_page_widget_rects`) or on an on-top bubble / aside card (the shared rule);
    /// - no one-shot bubble placement is pending (`move_active_bid`: the click would place, and a
    ///   tap never places).
    ///
    /// Precedence: `CanvasHooks::on_page_click` is NOT asked (it is the mouse click's hook and may
    /// act); a tab's own tap use (`touch_tap`: Typing's create-editor commit and layer selection)
    /// runs independently, in the tab's hooks, and both apply.
    pub(super) fn touch_tap_deselects_bubble(
        &mut self,
        ctx: &egui::Context,
        page_frame: CanvasScenePageFrame,
        row_rect: Rect,
        row_layer: LayerId,
        zoom_drag_active: bool,
    ) -> bool {
        let Some(tap) = self.scene.touch_tap_at else {
            return false;
        };
        if zoom_drag_active || !row_rect.contains(tap) || self.bubble_runtime.move_active_bid.is_some() {
            return false;
        }
        let view = self.view_id();
        let canvas_free = self.input_frame.as_ref().is_some_and(|frame| {
            !frame.suppressed()
                && frame.claimed(view).is_none()
                && !frame.canvas_wide_armed(view)
        });
        if !canvas_free {
            return false;
        }
        if ctx.layer_id_at(tap).is_some_and(|layer| layer != row_layer) {
            return false;
        }
        if self.scene.bubble_page_widget_rects.iter().any(|rect| rect.contains(tap)) {
            return false;
        }
        let cleared = self.deselect_bubble_at_page_point(page_frame, tap);
        if cleared {
            ms_log::trace_log!(ms_log::trace::cat::INPUT, "canvas tap deselected the bubble page={} at={tap:?}", page_frame.page_idx);
        }
        cleared
    }

    /// Rects inside the surface where a finger stays with egui (bubble widgets, scrollbars,
    /// the bottom hint), in screen points of this frame.
    fn touch_surface_holes(&self) -> Vec<Rect> {
        self.scene
            .on_top_hit_rects
            .values()
            .copied()
            .chain(self.scene.aside_card_hit_rects.iter().copied())
            .chain(self.scene.handle_hit_rects.iter().copied())
            .chain(self.scene.scroll_vertical_bar_rect)
            .chain(self.scene.scroll_horizontal_bar_rect)
            .chain(self.scene.canvas_bottom_hint_rect)
            .collect()
    }

    /// Draws the armed long-press marker (a ring around the press point) while the finger is
    /// still held, so the user sees that lifting now opens the menu.
    pub(super) fn draw_touch_long_press_feedback(&self, ui: &egui::Ui) {
        let Some(point) = self.scene.touch_long_press_armed_at else {
            return;
        };
        let clip = self.scene.scroll_inner_rect.unwrap_or_else(|| ui.max_rect());
        let painter = ui.painter_at(clip);
        painter.circle_filled(
            point,
            LONG_PRESS_FEEDBACK_RADIUS_PT,
            ms_theme::canvas::SELECTION.gamma_multiply(0.25),
        );
        painter.circle_stroke(
            point,
            LONG_PRESS_FEEDBACK_RADIUS_PT,
            Stroke::new(2.0, ms_theme::canvas::SELECTION),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Vec2, pos2, vec2};

    /// A canvas with the scene state the pure navigation helpers read (no live `Ui`): one page
    /// row filling the content width, last frame's viewport and scroll offset.
    fn view_with(zoom: f32, offset: Vec2, viewport: Rect) -> CanvasView {
        let mut view = CanvasView::default();
        view.state.zoom = zoom;
        view.scene.content_world_width = 4000.0;
        view.scene.max_page_world_width = 4000.0;
        view.scene.scroll_inner_rect = Some(viewport);
        view.scene.scroll_offset = offset;
        view
    }

    fn viewport() -> Rect {
        Rect::from_min_size(pos2(37.0, 64.0), vec2(900.0, 700.0))
    }

    /// The scroll offset the next scene pass requests for the recorded anchor.
    fn requested_offset(view: &CanvasView) -> Vec2 {
        let anchor = view.scene.pending_zoom_anchor.expect("navigation must record an anchor");
        view.scroll_offset_for_zoom_anchor(anchor)
    }

    /// World point under `screen` for the view's zoom and `offset` (the capture formula with
    /// that offset), used to check fixed points.
    fn world_under(view: &CanvasView, offset: Vec2, screen: Pos2) -> Vec2 {
        let mut probe = view_with(view.state.zoom, offset, viewport());
        probe.capture_pending_view_anchor(screen, screen, viewport());
        probe.scene.pending_zoom_anchor.expect("positive viewport").world_focus
    }

    fn navigation(prev: Pos2, now: Pos2, zoom_factor: f32) -> TouchNavigation {
        TouchNavigation { prev_centroid: prev, centroid: now, zoom_factor, touches: 1 }
    }

    #[test]
    fn view_anchor_with_equal_points_equals_the_zoom_anchor() {
        for anchor in [pos2(400.0, 300.0), pos2(-50.0, 2000.0), pos2(900.0, 70.0)] {
            let mut zoom_view = view_with(2.5, vec2(12000.0, 1200.0), viewport());
            zoom_view.capture_pending_zoom_anchor(Some(anchor), viewport());
            let mut pan_view = view_with(2.5, vec2(12000.0, 1200.0), viewport());
            pan_view.capture_pending_view_anchor(anchor, anchor, viewport());
            let zoom_anchor = zoom_view.scene.pending_zoom_anchor.expect("zoom anchor");
            let pan_anchor = pan_view.scene.pending_zoom_anchor.expect("view anchor");
            assert_eq!(zoom_anchor.viewport_local, pan_anchor.viewport_local);
            assert_eq!(zoom_anchor.world_focus, pan_anchor.world_focus);
        }
    }

    #[test]
    fn a_pan_of_d_moves_the_scroll_offset_by_minus_d() {
        let start = vec2(12000.0, 1200.0);
        let mut view = view_with(2.5, start, viewport());
        let d = vec2(35.0, -20.0);
        let prev = pos2(400.0, 300.0);
        assert!(view.apply_touch_navigation(navigation(prev, prev + d, 1.0), viewport()));
        assert!((view.state.zoom - 2.5).abs() <= f32::EPSILON, "a pan never zooms");
        let offset = requested_offset(&view);
        assert!((offset.x - (start.x - d.x)).abs() <= 1e-2, "x {offset:?}");
        assert!((offset.y - (start.y - d.y)).abs() <= 1e-2, "y {offset:?}");
    }

    #[test]
    fn a_pan_that_leaves_the_viewport_keeps_its_full_delta() {
        let start = vec2(12000.0, 1200.0);
        let mut view = view_with(2.5, start, viewport());
        // The finger ends above the viewport: the clamp applies to the press side only.
        let prev = pos2(400.0, 80.0);
        let now = pos2(400.0, 20.0);
        assert!(view.apply_touch_navigation(navigation(prev, now, 1.0), viewport()));
        let offset = requested_offset(&view);
        assert!((offset.y - (start.y + 60.0)).abs() <= 1e-2, "y {offset:?}");
    }

    #[test]
    fn a_pinch_keeps_the_world_point_under_the_moving_centroid() {
        let start = vec2(12000.0, 1200.0);
        let mut view = view_with(2.0, start, viewport());
        let prev = pos2(500.0, 400.0);
        let now = pos2(520.0, 380.0);
        let world_before = world_under(&view, start, prev);
        assert!(view.apply_touch_navigation(navigation(prev, now, 1.25), viewport()));
        assert!((view.state.zoom - 2.5).abs() <= 1e-5, "zoom {}", view.state.zoom);
        let offset = requested_offset(&view);
        let world_after = world_under(&view, offset, now);
        assert!((world_after - world_before).length() <= 1e-2, "{world_before:?} -> {world_after:?}");
    }

    #[test]
    fn a_pinch_is_clamped_to_the_canvas_zoom_range() {
        let mut view = view_with(4.8, vec2(30000.0, 1200.0), viewport());
        let prev = pos2(500.0, 400.0);
        assert!(view.apply_touch_navigation(navigation(prev, prev, 2.0), viewport()));
        assert!((view.state.zoom - CANVAS_ZOOM_MAX).abs() <= f32::EPSILON);
    }

    #[test]
    fn a_claim_locked_view_turns_a_pinch_into_a_pan() {
        let start = vec2(12000.0, 1200.0);
        let mut view = view_with(2.5, start, viewport());
        view.scene.view_locked_by_claim = true;
        let prev = pos2(500.0, 400.0);
        let d = vec2(-10.0, 25.0);
        assert!(view.apply_touch_navigation(navigation(prev, prev + d, 1.5), viewport()));
        assert!((view.state.zoom - 2.5).abs() <= f32::EPSILON, "zoom must stay blocked");
        let offset = requested_offset(&view);
        assert!((offset - (start - d)).length() <= 1e-2, "{offset:?}");
    }

    #[test]
    fn a_still_frame_records_nothing() {
        let mut view = view_with(2.5, vec2(12000.0, 1200.0), viewport());
        let prev = pos2(500.0, 400.0);
        assert!(!view.apply_touch_navigation(navigation(prev, prev, 1.0), viewport()));
        assert!(view.scene.pending_zoom_anchor.is_none());
    }

    #[test]
    fn a_zoom_request_of_this_frame_wins_over_finger_navigation() {
        let mut view = view_with(2.5, vec2(12000.0, 1200.0), viewport());
        view.capture_pending_zoom_anchor(Some(pos2(100.0, 100.0)), viewport());
        let recorded = view.scene.pending_zoom_anchor.expect("zoom anchor");
        let prev = pos2(500.0, 400.0);
        assert!(!view.apply_touch_navigation(navigation(prev, prev + vec2(40.0, 0.0), 1.2), viewport()));
        let kept = view.scene.pending_zoom_anchor.expect("zoom anchor kept");
        assert_eq!(kept.viewport_local, recorded.viewport_local);
        assert!((view.state.zoom - 2.5).abs() <= f32::EPSILON);
    }

    #[test]
    fn the_long_press_opens_where_a_secondary_click_at_the_same_point_would() {
        let row = Rect::from_min_size(pos2(0.0, 100.0), vec2(1000.0, 1500.0));
        let image = Rect::from_min_size(pos2(200.0, 100.0), vec2(600.0, 1500.0));
        let frame = crate::types::CanvasScenePageFrame {
            page_idx: 3,
            row_rect: row,
            image_rect: image,
            page_in_view: true,
        };
        let view = CanvasView::default();
        for point in [pos2(450.0, 700.0), pos2(201.0, 101.0), pos2(100.0, 700.0)] {
            let by_click = context_menu_open_pos(Some(point), None, row)
                .and_then(|pos| view.canvas_context_menu_target_at(frame, pos));
            let by_long_press = context_menu_open_pos(None, Some(point), row)
                .and_then(|pos| view.canvas_context_menu_target_at(frame, pos));
            assert_eq!(by_click, by_long_press, "point {point:?}");
        }
        let target = context_menu_open_pos(None, Some(pos2(450.0, 700.0)), row)
            .and_then(|pos| view.canvas_context_menu_target_at(frame, pos))
            .expect("bare page point resolves to a target");
        assert_eq!(target.page_idx, 3);
        assert!((target.page_uv.x - 250.0 / 600.0).abs() <= 1e-6, "{target:?}");
        assert!((target.page_uv.y - 600.0 / 1500.0).abs() <= 1e-6, "{target:?}");
    }

    #[test]
    fn a_long_press_outside_the_row_does_not_open_its_menu() {
        let row = Rect::from_min_size(pos2(0.0, 100.0), vec2(1000.0, 1500.0));
        assert_eq!(context_menu_open_pos(None, Some(pos2(500.0, 50.0)), row), None);
        // A secondary click wins over a long-press of the same frame.
        let click = pos2(10.0, 200.0);
        assert_eq!(context_menu_open_pos(Some(click), Some(pos2(500.0, 500.0)), row), Some(click));
    }

    #[test]
    fn owner_ids_are_content_named_per_scroll_salt() {
        let mut a = CanvasView::default();
        let b = CanvasView::default();
        assert_eq!(a.touch_owner_id(), b.touch_owner_id());
        a.set_scroll_area_id_salt("typing_canvas_scroll");
        assert_ne!(a.touch_owner_id(), b.touch_owner_id());
    }

    #[test]
    fn drag_regions_are_one_frame() {
        let outline = vec![pos2(10.0, 10.0), pos2(40.0, 10.0), pos2(40.0, 40.0)];
        let mut view = view_with(1.0, Vec2::ZERO, viewport());
        view.add_touch_drag_region(outline.clone());
        assert_eq!(view.take_touch_surface().map(|surface| surface.drag_regions), Some(vec![outline.clone()]));
        assert_eq!(view.take_touch_surface().map(|surface| surface.drag_regions), Some(Vec::new()), "a frame without regions publishes none");
        let mut unlaid = CanvasView::default();
        unlaid.add_touch_drag_region(outline);
        assert_eq!(unlaid.take_touch_surface(), None);
        assert!(unlaid.scene.touch_drag_regions.is_empty(), "consumed even without a surface");
    }

    /// A canvas mid-draw for the tap deselect: an input frame with nothing armed or claimed
    /// (as `draw` holds it), bubble 7 selected and a tap at `tap`.
    fn tapped_view(tap: Pos2) -> CanvasView {
        let registry = match ms_input::InputRegistry::new(ms_input::Declarations::default()) {
            Ok(registry) => registry,
            Err(err) => panic!("an empty declaration set must be valid: {err}"),
        };
        let mut view = view_with(1.0, Vec2::ZERO, viewport());
        view.input_frame = Some(ms_input::InputRouter::new(registry).frame().clone());
        view.bubble_runtime.selected_bubble = Some(7);
        view.scene.touch_tap_at = Some(tap);
        view
    }

    fn tap_page_frame() -> crate::types::CanvasScenePageFrame {
        crate::types::CanvasScenePageFrame {
            page_idx: 0,
            row_rect: Rect::from_min_size(pos2(37.0, 64.0), vec2(900.0, 1500.0)),
            image_rect: Rect::from_min_size(pos2(187.0, 64.0), vec2(600.0, 1500.0)),
            page_in_view: true,
        }
    }

    /// Runs the tap deselect of the page row of `tap_page_frame` (row layer: the background).
    fn tap_deselects(view: &mut CanvasView, zoom_drag_active: bool) -> bool {
        let ctx = egui::Context::default();
        let frame = tap_page_frame();
        view.touch_tap_deselects_bubble(&ctx, frame, frame.row_rect, LayerId::background(), zoom_drag_active)
    }

    #[test]
    fn a_tap_on_bare_page_deselects_the_bubble() {
        let mut view = tapped_view(pos2(400.0, 500.0));
        assert!(tap_deselects(&mut view, false));
        assert_eq!(view.bubble_runtime.selected_bubble, None);
    }

    #[test]
    fn a_tap_on_bare_page_takes_the_mouse_clicks_rule() {
        // The same point through the mouse page click's rule gives the same answer.
        let mut by_tap = tapped_view(pos2(400.0, 500.0));
        let mut by_click = tapped_view(pos2(400.0, 500.0));
        assert_eq!(tap_deselects(&mut by_tap, false), by_click.deselect_bubble_at_page_point(tap_page_frame(), pos2(400.0, 500.0)));
        assert_eq!(by_tap.bubble_runtime.selected_bubble, by_click.bubble_runtime.selected_bubble);
    }

    #[test]
    fn a_tap_keeps_the_selection_where_the_mouse_click_would_not_deselect() {
        // Outside the page row.
        let mut view = tapped_view(pos2(400.0, 20.0));
        assert!(!tap_deselects(&mut view, false));
        assert_eq!(view.bubble_runtime.selected_bubble, Some(7));
        // During a zoom drag.
        let mut view = tapped_view(pos2(400.0, 500.0));
        assert!(!tap_deselects(&mut view, true));
        assert_eq!(view.bubble_runtime.selected_bubble, Some(7));
        // While a bubble waits for its one-shot placement (the click would place it; a tap never does).
        let mut view = tapped_view(pos2(400.0, 500.0));
        view.bubble_runtime.move_active_bid = Some(7);
        assert!(!tap_deselects(&mut view, false));
        assert_eq!(view.bubble_runtime.selected_bubble, Some(7));
        assert_eq!(view.bubble_runtime.move_active_bid, Some(7), "a tap never ends the placement");
        // Inside a click-sensing bubble widget on the page (the selected bubble's region rect).
        let mut view = tapped_view(pos2(400.0, 500.0));
        view.note_bubble_page_widget_rect(Rect::from_min_size(pos2(350.0, 450.0), vec2(100.0, 100.0)));
        assert!(!tap_deselects(&mut view, false));
        assert_eq!(view.bubble_runtime.selected_bubble, Some(7));
        // Outside a draw (no input frame): the mouse click resolves no gesture either.
        let mut view = tapped_view(pos2(400.0, 500.0));
        view.input_frame = None;
        assert!(!tap_deselects(&mut view, false));
        assert_eq!(view.bubble_runtime.selected_bubble, Some(7));
    }

    #[test]
    fn no_tap_changes_nothing() {
        let mut view = tapped_view(pos2(400.0, 500.0));
        view.scene.touch_tap_at = None;
        assert!(!tap_deselects(&mut view, false));
        assert_eq!(view.bubble_runtime.selected_bubble, Some(7));
    }

    #[test]
    fn handle_holes_join_the_published_surface() {
        let ctx = egui::Context::default();
        let mut view = view_with(1.0, Vec2::ZERO, viewport());
        let handle = Rect::from_center_size(pos2(200.0, 200.0), vec2(10.0, 10.0));
        let radius = ctx.global_style().interaction.interact_radius;
        ctx.run_ui(egui::RawInput::default(), |ui| view.note_touch_handle_hole(ui, handle))
            .drop_without_applying_deltas();
        assert!(view.touch_surface_holes().contains(&handle.expand(radius)));
    }
}
