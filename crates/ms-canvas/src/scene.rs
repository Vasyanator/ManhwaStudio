/*
File: crates/ms-canvas/src/scene.rs

Purpose:
Scene and viewport pipeline for `CanvasView`: page strip reservation/draw,
per-page interactions, and the canvas' own viewport-space UI.

Main responsibilities:
- keep page-strip rendering orchestration outside the main canvas facade;
- reserve page frames, draw ordered scene layers, and route page interactions;
- lay out pages from source-page metadata so hit testing survives source GPU eviction;
- render viewport-space UI (the «Лента» dock tab's body and the bottom hint)
  without mixing it back into runtime modules;
- preserve `CanvasHooks` compatibility while isolating scene-specific code.

Key structures:
- CanvasSceneState
- StripLayoutStamp (previous pass' strip geometry for the strip-width compensation)
- PageStripViewport (loop-invariant strip geometry handed to every page reservation)

Key functions:
- CanvasView::begin_canvas_frame()
- CanvasView::draw_canvas_scene()
- CanvasView::reserve_canvas_page_frame()
- CanvasView::draw_canvas_page_base_layers()
- CanvasView::draw_canvas_page_aside_layer()
- CanvasView::draw_canvas_page_on_top_layer()
- CanvasView::capture_pending_view_anchor() (wheel/keyboard zoom anchor = its `prev == new` case)
- CanvasView::handle_canvas_page_interactions() / canvas_context_menu_target_at() (page menu:
  the `canvas.page.menu` gesture and a finger long-press share the target code and
  `context_menu_popup`; `canvas.page.click` goes to `CanvasHooks::on_page_click` first)
- CanvasView::deselect_bubble_at_page_point() (the one bare-page deselect rule of a mouse page
  click and a finger tap, `touch.rs::touch_tap_deselects_bubble`)
- CanvasView::bubble_widgets_locked() (zoom drag or `view.pan`: bubble widgets sense hover only)
- forward_wheel_hidden_by_capture_layer() (wheel scroll egui drops while the capture `Area`
  covers the scene `ScrollArea`; replays egui's wheel branch on its stored state)
- CanvasView::draw_canvas_viewport_ui()
- CanvasView::draw_ribbon_tab_body()
- CanvasView::draw_canvas_bottom_hint()
- Canvas viewport controls here stay lightweight; advanced ribbon settings live in the
  Settings tab and are synchronized through shared canvas snapshots.

Notes:
- Bubble runtime/persistence remain in `bubble_runtime.rs`.
- Clean-overlay runtime remains in `overlay_runtime.rs`.
- The scrollable strip is `max(viewport, content_row, widest_page * (1 + 2 *
  RIBBON_SIDE_FREE_SPACE_FACTOR))`, so the lateral free space is proportional to the widest PAGE
  while a strip that fits still creates no scroll range at all.
- The current page (`scroll_center_idx`, via `CurrentPageTracker`) is the page under the
  viewport center line; a gap belongs to the page above it; above the first page -> first page.
- Automatic horizontal centering keeps re-centering while page geometry is still provisional and
  latches (`HorizontalCenteringState`) on settled geometry, a user scroll, or an explicit
  navigation intent.
- A pure strip-width change (aside presence or gutter settings, at unchanged zoom and viewport)
  is compensated by keeping the offset relative to the centered offset; the cross-tab viewport
  snapshot uses the same strip-independent horizontal coordinate (`PendingScrollOffset::FromCenter`,
  resolved after the strip widths of the pass are known).

Page strip and coordinate spaces:
- The strip deliberately zeroes the ambient `item_spacing` while allocating page rows, so screen
  tops stay linear in world space and `ViewTransform` (`screen = world*scale + translation`) can
  reproduce them; inter-page gaps come only from `edge_margin` / `page_spacing`. The spacing is
  restored before aside / on-top bubbles are drawn (their widgets inherit the ui style).
- `reserve_canvas_page_frame` derives one per-frame `ViewTransform` from the first laid-out page
  (`scale == state.zoom`); every page's screen `image_rect` and `page_in_view` come from it, and a
  once-guarded check warns when the transform rect drifts > 0.5 px from the allocated rect.
- Strip width (`canvas_row_screen_width_for_content`) is the widest of: the viewport, the content
  row (page + aside gutters, keeps a far aside column reachable) and the widest page grown by
  `RIBBON_SIDE_FREE_SPACE_FACTOR` (0.9) of its own width on each side. A webtoon ribbon and a wide
  manga page thus get the same freedom relative to their width; a scroll range appears as soon as
  `2.8 * widest_page_screen_width > viewport_width`, so the zoom anchor keeps a stable X range.
- CONTENT space (world * zoom) and SCROLL-OFFSET space (measured by the `ScrollArea` from the
  strip's left edge) differ by `viewport_content_inset_x`. Every content abscissa turned into an
  offset passes through that inset and is clamped to `[0, max_scroll_offset_x_for_viewport]`
  (`scroll_offset_for_zoom_anchor`, `try_apply_pending_focus`), which is why focusing the center
  of the widest page lands exactly on the centered offset. Directed zoom is anchored in world space.

Viewport transfer and focus:
- `CanvasViewportSnapshot::scroll_x_from_center` = scroll offset minus the centered offset
  (`max_scroll_offset_x_for_viewport / 2`) of the publishing canvas, in screen points at the snapshot
  zoom; `scroll_y` stays raw. A page sits at `(strip - page) / 2`, so a raw x would differ per tab.
  The receiver's strip is known only after `draw` rebuilt its aside presence, so
  `apply_viewport_snapshot` queues `PendingScrollOffset::FromCenter`, resolved after the pass stored
  its strip widths; other deferred offsets (an applied focus) are `Absolute`.
- `laid_out` mirrors `scene.scroll_inner_rect.is_some()`. A snapshot from a never-drawn canvas (the
  app seeds the shared snapshot from a fresh `CanvasView`; a reload can hand it on before layout)
  transfers the ZOOM ONLY: no offset, no pending anchor / focus change, no centering change.
- `focus_page` applies the zoom at once and records ONE `pending_focus` the draw pass resolves once
  the page's world rect is known, so focusing a never-laid-out canvas (page manager -> unvisited
  tab) still scrolls. A newer `focus_page` / `apply_viewport_snapshot` replaces or drops it.

Horizontal centering (`HorizontalCenteringState`):
- One-shot with a delayed latch: page sizes arrive asynchronously, so it re-centers while geometry
  is PROVISIONAL (some page has neither a size nor `SourcePageLoadState::Failed`) and latches when
  it settles, or at once on a competing intent (an offset read back that the canvas did not
  request = a user scroll, a laid-out snapshot restore, an applied focus).
- The user-scroll verdict is valid only against a frame that requested an offset, so a frame with
  an unusable viewport width (`<= 1.0`) and a provisional frame whose strip fits are skipped and
  forget the pending request (else egui's own clamp reads as a user scroll and pins the ribbon
  left). Viewport width comes from `scene.scroll_inner_rect` (first frame: `canvas_rect`).
- Strip-width compensation: gutters exist only on pages with an aside bubble, so the strip also
  changes with the first / last aside bubble, focus-mode Aside selection, `show_bubbles`,
  `aside_second_column`, bubble width and `aside_scale_pct`. With the previous `StripLayoutStamp`
  (strip width, zoom, viewport width), a change of the strip width ONLY requests
  `compensated_scroll_x` (offset relative to center preserved, clamped to the new range). It is
  the LAST candidate after zoom anchor, pending scroll request and centering win, and runs only
  while centering is `Latched` and no focus is pending. Zoom and viewport changes are not
  compensated here.

Wheel under the capture area (`forward_wheel_hidden_by_capture_layer`, right after the scene
`ScrollArea::show`): egui wheel-scrolls a `ScrollArea` only when the top layer under the pointer is
its own, and the capture `Area` is on top while raised and one frame after it is lowered. When egui
reports the capture layer at the pointer and wheel scrolling is not suppressed
(`CanvasFrameParams::suppress_wheel_scroll`: claim lock, zoom modifier, zoom drag), the canvas
replays egui 0.36.2's wheel branch on the stored `scroll_area::State` (same bounds, per-axis
consumption; pinned by the wheel tests). The delta is post-router (owned axes zeroed) and folded by
egui (Shift -> horizontal; Ctrl wheel leaves none). Known difference: a nested `ScrollArea` under
the pointer is not scrolled first.

Bottom hint (`draw_canvas_bottom_hint`, right after the floating controls): content is opt-in per
tab (`set_bottom_hint(Option<CanvasBottomHint>)` every frame; `None` hides it; only Translation and
Typing set one, from `canvas.bottom_hint.*` keys with binding labels read from the input registry).
A row may carry `CanvasHintHelp` (`CanvasHintRow::with_help`): a "?" whose tooltip shows text and/or
an animation. `draw_hint_rows_grid` switches to three columns (with `min_col_width(0.0)`, the default
minimum inflates the 14 pt icon column) as soon as ANY row has help; the shortcuts chip shares the
grid and its rows must stay help-free (it renders inside a tooltip). The overlay is pinned just above
the horizontal scrollbar (or the inner viewport bottom) and never overlaps it; collapsed = an up
arrow, expanded slides a panel up. `bottom_hint_collapsed` is seeded by the tab
(`set_bottom_hint_collapsed`) and read back for the tab's persistence. `scene.canvas_bottom_hint_rect`
is a hole of the view and touch surfaces.

Ribbon tab body (`draw_ribbon_tab_body`: page counter, zoom row, "show bubbles", bubble opacity):
the zoom row carries the hover-only shortcuts chip (`canvas.shortcuts_hint.*`, right-aligned with
`egui::containers::Sides` in `draw_zoom_and_shortcuts_row`; rows = `view.*` action title + CURRENT
binding label from `input::CanvasLabels`). `Sides` stretches to the full width, which is safe only
because a dock body has a finite width and the dock re-measures a tab's HEIGHT only
(`CollapsiblePanel` reports the width it was GIVEN). A row's height is a size request, its width is
not, so the initial width is derived from the widest row by hand (`CANVAS_RIBBON_TAB_INITIAL_SIZE_PX`).

Pixel grid: `draw_pixel_grid_on_page` applies the canvas threshold
(`device_pixels_per_source = zoom * pixels_per_point` vs `PIXEL_INSPECTION_MIN_DEVICE_PX`) and
delegates to the gate-free `pixel_grid` painter in one late overlay pass. The same notion drives
NEAREST sampling of source tiles, clean overlay and text mask; overlay / text-mask tile draws
viewport-cull against the visible clip rect.
*/

use super::bubble_aside_ui;
use super::bubble_on_top_ui;
use super::helpers::page_info_content_size;
use super::types::{
    CanvasContextMenuTarget, CanvasFrameParams, CanvasScenePageFrame, OverlayUploadBudget,
    PendingPageFocus, PendingScrollOffset, PendingZoomAnchor, SourceTextureUploadBudget,
};
use super::touch::context_menu_open_pos;
use super::view_transform::DVec2;
use super::{
    BubbleCopyPasteTarget, CanvasHintHelp, CanvasHintRow, CanvasHooks, CanvasUiStatus, CanvasView,
    OnTopFocusMode, ViewTransform, input,
};
use ms_models::page_view::{PageImageInfo, PageTexture, SourcePageLoadState};
use ms_project::ProjectData;
use ms_log::runtime_log;
use ms_widgets::panel_dock::PanelDockState;
use ms_input::touch::{TouchSelection, context_menu_popup};
use ms_widgets::{HelpHint, WheelSlider};
use eframe::egui;
use egui::{Color32, Pos2, Rect, Sense, Vec2};
use std::collections::HashMap;

/// Lateral free space kept beyond each edge of the WIDEST page of the ribbon, expressed as a
/// fraction of that page's own screen width. When the pages drive the layout, the scrollable strip
/// is `widest_page * (1 + 2 * RIBBON_SIDE_FREE_SPACE_FACTOR)` wide, so how far the ribbon can slide
/// sideways is proportional to the PAGE rather than to the viewport: a narrow webtoon ribbon and a
/// wide manga page get the same freedom relative to their own width.
const RIBBON_SIDE_FREE_SPACE_FACTOR: f32 = 0.9;

/// Tolerance (screen points) for recognizing the horizontal scroll offset read back after a frame
/// as the one this canvas itself requested. Anything further away is a user scroll.
const HORIZONTAL_CENTER_READBACK_EPS_PX: f32 = 0.5;

/// Tolerances for "unchanged" in the strip-width compensation (`strip_width_compensation_offset`):
/// a zoom difference above `STRIP_COMPENSATION_ZOOM_EPS` or a viewport-width difference above
/// `STRIP_COMPENSATION_VIEWPORT_EPS_PX` screen points disables it for the frame, and a strip-width
/// change at or below the latter is not worth an offset request.
const STRIP_COMPENSATION_ZOOM_EPS: f32 = 1e-6;
const STRIP_COMPENSATION_VIEWPORT_EPS_PX: f32 = 0.01;

/// Screen-point margin by which the viewport is expanded before testing page
/// visibility. Matches the pre-existing `ui.clip_rect().expand(256.0)` used to
/// build `viewport_rect`, so transform-derived visibility stays pixel-equivalent
/// to the old allocation-based test while decoupling it from the allocation.
const PAGE_VISIBILITY_MARGIN_PX: f32 = 256.0;

/// State of the canvas' automatic horizontal centering.
///
/// The canvas must open centered on the ribbon. Page geometry is not known on the first frames
/// (`page_infos` is seeded with zero sizes and filled asynchronously), so both the content width
/// and the widest-page width — and with them the centered offset — keep growing; centering
/// therefore stays live until the geometry settles instead of latching on the smallest strip of
/// the session. It stops permanently the moment the view is driven by anything else: a user
/// horizontal scroll, a laid-out viewport-snapshot restore, or a page focus.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum HorizontalCenteringState {
    /// Centering may still run. `last_requested_x` is the horizontal offset this canvas last
    /// asked the `ScrollArea` for, or `None` before the first request; a read-back that differs
    /// from it means the user moved the view.
    Live { last_requested_x: Option<f32> },
    /// Centering is over and never resumes for this canvas.
    Latched,
}

/// Strip geometry one scene pass laid out with, kept for the next pass.
///
/// When the strip width changes while zoom and viewport width stay the same (the first aside
/// bubble of the chapter appears, the last one disappears, a gutter-size setting or bubble
/// visibility changes), every page moves by half the width change inside the strip while egui
/// keeps the absolute scroll offset; the scene pass compensates that from this stamp.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct StripLayoutStamp {
    /// Screen width of the scrollable strip (`canvas_row_screen_width`).
    strip_screen_width: f32,
    /// Zoom the strip was laid out at.
    zoom: f32,
    /// Viewport width the strip was mapped through (the centering's viewport source).
    viewport_width: f32,
}

/// The two world-space widths the strip layout is built from.
#[derive(Debug, Clone, Copy)]
struct CanvasStripWorldWidths {
    /// Widest content row: page image plus the aside gutters reserved around it. At least `1.0`.
    content: f32,
    /// Widest page IMAGE alone, without any gutters. At least `1.0`.
    max_page: f32,
}

/// Strip-wide geometry shared by every page reserved in one scene pass (loop-invariant).
#[derive(Debug, Clone, Copy)]
pub(super) struct PageStripViewport {
    /// Widest content row of the strip in world units (page plus aside gutters).
    pub(super) content_world_width: f32,
    /// Unexpanded visible screen rect; `CanvasView::page_in_view` adds its own margin.
    pub(super) viewport_rect: Rect,
    /// Screen Y of the viewport center line that selects the current page.
    pub(super) viewport_center_y: f32,
}

/// Allocation-free, single-pass selection of the canvas' current page.
///
/// Contract: the current page is the page whose vertical span the viewport center line is
/// over; when the line falls in a gap between two pages, the page ABOVE the gap wins; when it
/// is above the first page, the first page wins (and below the last page, the last page).
/// Equivalently: the last observed page whose top is `<= center_y`, else the first observed
/// page. Pages must be fed in strip (top-to-bottom) order; only laid-out pages are fed, so
/// "first page" means the first page that took part in the scene pass. All coordinates must
/// be in one space (the scene pass uses screen Y).
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct CurrentPageTracker {
    /// First page observed in this pass (fallback when the center is above every page).
    first: Option<usize>,
    /// Last observed page whose top is at or above the viewport center line.
    last_at_or_above_center: Option<usize>,
}

impl CurrentPageTracker {
    /// Feeds the next laid-out page (strip order) with its top edge `page_top_y` and the
    /// viewport center line `center_y`, both in the same coordinate space.
    pub(super) fn observe(&mut self, page_idx: usize, page_top_y: f32, center_y: f32) {
        self.first.get_or_insert(page_idx);
        // Tops increase monotonically in strip order, so the latest page starting at or above
        // the center line is the one the line is over — or, in a gap, the page above the gap.
        // The bottom edge is deliberately never compared: a gap belongs to the upper page.
        if page_top_y <= center_y {
            self.last_at_or_above_center = Some(page_idx);
        }
    }

    /// The selected page, or `None` when no page was observed.
    #[must_use]
    pub(super) fn current(&self) -> Option<usize> {
        self.last_at_or_above_center.or(self.first)
    }
}

pub(super) struct CanvasSceneState {
    pub(super) page_rects: Vec<Rect>,
    pub(super) page_world_rects: Vec<Rect>,
    pub(super) content_world_width: f32,
    /// Widest page IMAGE width in world pixels across the ribbon, excluding the aside gutters
    /// reserved around it (unlike `content_world_width`, which includes them). Drives the
    /// page-proportional lateral free space of the scrollable strip. Grows while pages decode.
    pub(super) max_page_world_width: f32,
    pub(super) page_aside_presence: HashMap<usize, [bool; 2]>,
    pub(super) page_aside_widths: HashMap<usize, [f32; 2]>,
    /// Current page: the page under the viewport center line (see [`CurrentPageTracker`]),
    /// recomputed on every scene pass. `0` when no page has been laid out.
    pub(super) scroll_center_idx: usize,
    pub(super) scroll_offset: Vec2,
    /// A claim other than the zoom drag runs on this view this frame (`claim_locks_view`): no
    /// zoom (keys, axis, pinch) and no wheel scrolling. Set by `apply_input_frame`.
    pub(super) view_locked_by_claim: bool,
    /// This view's `view.zoom_drag` state (`input::ZoomDrag`), advanced by `apply_input_frame`.
    pub(super) zoom_drag: super::input::ZoomDrag,
    /// `view.pan` is held this frame (set by `begin_canvas_frame`): the ScrollArea drag-scrolls
    /// and the bubble widgets sense hover only (`bubble_widgets_locked`).
    pub(super) pan_mode_active: bool,
    pub(super) visible_scene_rect: Option<Rect>,
    pub(super) scroll_inner_rect: Option<Rect>,
    pub(super) scroll_content_size: Vec2,
    /// Solid (non-floating) scrollbar rects from the last frame, when the
    /// corresponding axis overflows (else `None`). Used by tabs to occlude tool
    /// cursors/input over the bars (mirrors egui's bar placement).
    pub(super) scroll_vertical_bar_rect: Option<Rect>,
    pub(super) scroll_horizontal_bar_rect: Option<Rect>,
    /// Whether the automatic horizontal centering may still run. See
    /// [`HorizontalCenteringState`] for the invariant.
    pub(super) horizontal_centering: HorizontalCenteringState,
    pub(super) pending_zoom_anchor: Option<PendingZoomAnchor>,
    /// Deferred scroll request for the next scene pass (an applied focus or a snapshot restore).
    pub(super) pending_scroll_offset: Option<PendingScrollOffset>,
    /// Strip geometry of the previous scene pass, compared against the current one to keep the
    /// pages in place when only the strip width changes (see [`StripLayoutStamp`]). `None`
    /// before the first scene pass.
    pub(super) last_strip_layout: Option<StripLayoutStamp>,
    /// Deferred `CanvasView::focus_page` request waiting for the target page's world rect (and
    /// its center, when not explicit) to become resolvable. Applied and cleared by
    /// `CanvasView::try_apply_pending_focus` from the draw pass; a newer `focus_page` or
    /// `apply_viewport_snapshot` call replaces/drops it.
    pub(super) pending_focus: Option<PendingPageFocus>,
    pub(super) on_top_hit_rects: HashMap<i64, Rect>,
    /// Screen hit rects of the aside cards drawn this frame (clipped to the scene), collected
    /// next to each card's hit response. Holes of the touch surface: a finger on a card stays
    /// with egui. Cleared at the start of every `draw`.
    pub(super) aside_card_hit_rects: Vec<Rect>,
    /// Screen hit rects of the small bubble handles drawn this frame (rect resize handles,
    /// image-area resize handles and anchor points), each grown by egui's touch interact
    /// radius. Holes of the touch surface, so a finger drags a handle; the large image-bubble
    /// rects and text areas stay pannable. Cleared at the start of every `draw`.
    pub(super) handle_hit_rects: Vec<Rect>,
    /// Screen rects of the click-sensing bubble widgets drawn ON the page this frame (the selected
    /// aside bubble's region rect, an image bubble's red rect and text-area rects), collected while
    /// they sense clicks (`bubble_widgets_locked` off). Not touch holes (a finger there pans), but
    /// a finger tap inside one keeps the bubble selected, as the mouse click it stands for would
    /// land on that widget instead of the page row. Cleared at the start of every `draw`.
    pub(super) bubble_page_widget_rects: Vec<Rect>,
    /// Drag regions of this frame's touch surface (`TouchSurface::drag_regions`), closed
    /// outlines in screen points. One-frame: tabs add them every frame (`CanvasView::add_touch_drag_region`) and `publish_touch_surface` drains them.
    pub(super) touch_drag_regions: Vec<Vec<Pos2>>,
    /// This frame's drag-region drag (`TouchOutput::region_drag`), read by the tab through
    /// `CanvasView::touch_region_drag`. Set by `apply_input_frame`.
    pub(super) touch_region_drag: Option<TouchSelection>,
    /// Finger long-press point of this frame (`TouchOutput::long_press_at`): the page under it
    /// opens its context menu through the secondary-click path. Set by `apply_input_frame`.
    pub(super) touch_long_press_at: Option<Pos2>,
    /// Point of a finger long-press that is armed and still held (`TouchOutput::
    /// long_press_armed_at`), drawn as feedback. Set by `apply_input_frame`.
    pub(super) touch_long_press_armed_at: Option<Pos2>,
    /// Finger tap point of this frame (`TouchOutput::tap_at`), read by tabs through
    /// `CanvasView::touch_tap` for dismiss/commit decisions, and by the page pass for the bare-page
    /// bubble deselect (`CanvasView::touch_tap_deselects_bubble`). Set by `apply_input_frame`.
    pub(super) touch_tap_at: Option<Pos2>,
    /// Screen rect of the collapsible bottom-center keyboard-shortcut hint drawn this frame, or
    /// `None` when the owning tab supplied no hint. A hole of the view surface (no canvas zoom /
    /// drag input under the hint) and of the touch surface. Reset each frame with the other
    /// per-frame scene rects.
    pub(super) canvas_bottom_hint_rect: Option<Rect>,
    /// Screen rect of the floating Hangul keyboard window drawn this frame, or `None` when the
    /// panel is closed. A hole of the view surface like `canvas_bottom_hint_rect`: without it the
    /// mouse wheel over the panel would zoom the page underneath. Reset each frame with the other
    /// per-frame scene rects.
    pub(super) canvas_hangul_keyboard_rect: Option<Rect>,
    /// Fully-expanded size of the bottom-hint body measured on the last frame it was drawn at full
    /// reveal. Drives the height-clip reveal animation so the panel grows/shrinks from the bottom
    /// with the arrow riding upward. `None` until the body has been measured at least once.
    pub(super) bottom_hint_body_size: Option<Vec2>,
    /// World<->screen transform established once per frame from the first laid-out
    /// page's `ScrollArea` geometry and then used to derive every page's authoritative
    /// screen `image_rect`. The `ScrollArea` still allocates/scrolls; this only maps
    /// `world * scale + translation` so a future camera switch keeps the same pixels.
    pub(super) view: ViewTransform,
    /// True once `self.scene.view` has been established for the current frame (so the
    /// per-frame translation is derived from the FIRST page only and reused for the
    /// rest). Reset to `false` at the start of each scene draw.
    pub(super) view_established_this_frame: bool,
    /// Set once after the first transform-vs-layout drift warning so the runtime
    /// drift signal cannot spam the log. Never reset.
    pub(super) view_drift_warned: bool,
}

struct ReservedCanvasPage {
    page_idx: usize,
    page_frame: CanvasScenePageFrame,
    response: egui::Response,
}

pub(super) struct CanvasSceneDrawParams<'a> {
    pub(super) ctx: &'a egui::Context,
    pub(super) ui: &'a mut egui::Ui,
    pub(super) project: &'a ProjectData,
    pub(super) page_infos: &'a HashMap<usize, PageImageInfo>,
    pub(super) texture_cache: &'a mut HashMap<usize, PageTexture>,
    pub(super) hooks: &'a mut dyn CanvasHooks,
    pub(super) frame: CanvasFrameParams,
    pub(super) overlay_budget: &'a mut OverlayUploadBudget,
    pub(super) source_upload_budget: &'a mut SourceTextureUploadBudget,
}

struct CanvasPageBaseLayerParams<'a> {
    ctx: &'a egui::Context,
    ui: &'a mut egui::Ui,
    page_texture: Option<&'a mut PageTexture>,
    page_frame: CanvasScenePageFrame,
    hooks: &'a mut dyn CanvasHooks,
    frame: CanvasFrameParams,
    overlay_budget: &'a mut OverlayUploadBudget,
    source_upload_budget: &'a mut SourceTextureUploadBudget,
}

impl Default for CanvasSceneState {
    fn default() -> Self {
        Self {
            page_rects: Vec::new(),
            page_world_rects: Vec::new(),
            content_world_width: 1.0,
            max_page_world_width: 1.0,
            page_aside_presence: HashMap::new(),
            page_aside_widths: HashMap::new(),
            scroll_center_idx: 0,
            scroll_offset: Vec2::ZERO,
            view_locked_by_claim: false,
            zoom_drag: super::input::ZoomDrag::default(),
            pan_mode_active: false,
            visible_scene_rect: None,
            scroll_inner_rect: None,
            scroll_content_size: Vec2::ZERO,
            scroll_vertical_bar_rect: None,
            scroll_horizontal_bar_rect: None,
            horizontal_centering: HorizontalCenteringState::Live {
                last_requested_x: None,
            },
            pending_zoom_anchor: None,
            pending_scroll_offset: None,
            last_strip_layout: None,
            pending_focus: None,
            on_top_hit_rects: HashMap::new(),
            aside_card_hit_rects: Vec::new(),
            handle_hit_rects: Vec::new(),
            bubble_page_widget_rects: Vec::new(),
            touch_drag_regions: Vec::new(),
            touch_region_drag: None,
            touch_long_press_at: None,
            touch_long_press_armed_at: None,
            touch_tap_at: None,
            canvas_bottom_hint_rect: None,
            canvas_hangul_keyboard_rect: None,
            bottom_hint_body_size: None,
            view: ViewTransform::default(),
            view_established_this_frame: false,
            view_drift_warned: false,
        }
    }
}

impl CanvasView {
    /// Screen width of the row allocated for every page — that is, of the whole scrollable strip.
    ///
    /// The strip is the widest of three demands, all in screen (zoomed) points:
    /// - the viewport, so that a strip which already fits creates NO horizontal scroll range and
    ///   is centered by the row inset alone (this is what keeps zoomed-out content centered);
    /// - the content row (page image plus the aside gutters reserved around it), so the far aside
    ///   column always stays reachable by scrolling;
    /// - the widest page plus `RIBBON_SIDE_FREE_SPACE_FACTOR` of its width of free space on each
    ///   side, which is the lateral slack the user navigates the ribbon with.
    ///
    /// Because the third term reaches viewport width already at
    /// `2.8 * max_page_screen_width > viewport_width`, a horizontal scroll range still appears
    /// before the visible content fills the viewport, which is what the directed-zoom anchor
    /// compensation relies on.
    #[must_use]
    pub(super) fn canvas_row_screen_width_for_content(
        viewport_width: f32,
        content_screen_width: f32,
        max_page_screen_width: f32,
    ) -> f32 {
        let viewport_width = viewport_width.max(1.0);
        let content_screen_width = content_screen_width.max(1.0);
        let page_driven_width =
            max_page_screen_width.max(0.0) * (1.0 + 2.0 * RIBBON_SIDE_FREE_SPACE_FACTOR);
        viewport_width
            .max(content_screen_width)
            .max(page_driven_width)
    }

    /// Row width and the in-row left offset at which a page image of `image_screen_width` is drawn.
    ///
    /// The content row is centered inside the strip and the page image is centered inside the
    /// content row, so a page stays visually centered in the viewport at the centered scroll
    /// offset regardless of how wide the strip is.
    #[must_use]
    fn canvas_page_x_layout(
        viewport_width: f32,
        content_screen_width: f32,
        max_page_screen_width: f32,
        image_screen_width: f32,
    ) -> (f32, f32) {
        let row_screen_width = Self::canvas_row_screen_width_for_content(
            viewport_width,
            content_screen_width,
            max_page_screen_width,
        );
        let centered_strip_inset_x = ((row_screen_width - content_screen_width).max(0.0)) * 0.5;
        let image_offset_x = ((content_screen_width - image_screen_width) * 0.5).max(0.0);
        (row_screen_width, centered_strip_inset_x + image_offset_x)
    }

    /// Derives the single per-frame `ViewTransform` translation from one page's
    /// already-allocated screen `image_rect` and its world rect.
    ///
    /// Solves `image_rect.left_top() = world_min * scale + translation` for
    /// `translation`. Because the horizontal centering offset (`image_offset_x ==
    /// world_min.x * scale`) and the vertical strip origin are page-independent, the
    /// translation derived from any single page (in practice the first laid-out one)
    /// reproduces every other page's old `image_rect`. Returned transform mirrors
    /// `self.state.zoom` as its scale.
    #[must_use]
    fn view_from_layout(scale: f32, world_min: Pos2, image_left_top: Pos2) -> ViewTransform {
        let scale_f64 = f64::from(scale);
        let translation = DVec2::new(
            f64::from(image_left_top.x) - f64::from(world_min.x) * scale_f64,
            f64::from(image_left_top.y) - f64::from(world_min.y) * scale_f64,
        );
        ViewTransform::new(scale, translation)
    }

    /// Pure page-visibility predicate: the page is in view when its transform-derived
    /// screen rect intersects `viewport` expanded by `PAGE_VISIBILITY_MARGIN_PX`.
    ///
    /// Decoupled from the `ScrollArea` allocation: visibility is computed from the
    /// `ViewTransform` instead of the allocated row rect, yet stays pixel-equivalent
    /// because `image_rect` is now itself transform-derived.
    #[must_use]
    fn page_in_view(view: &ViewTransform, world_rect: Rect, viewport: Rect) -> bool {
        view.world_rect_to_screen(world_rect)
            .intersects(viewport.expand(PAGE_VISIBILITY_MARGIN_PX))
    }

    /// Screen width of the scrollable strip for the CURRENT scene geometry and zoom.
    #[must_use]
    fn canvas_row_screen_width(&self, viewport_width: f32) -> f32 {
        let zoom = self.state.zoom;
        Self::canvas_row_screen_width_for_content(
            viewport_width,
            self.scene.content_world_width.max(1.0) * zoom,
            self.scene.max_page_world_width.max(0.0) * zoom,
        )
    }

    /// Distance (screen points) from the strip's left edge to the content row's left edge.
    ///
    /// This is the offset between CONTENT space (where world coordinates scale into) and
    /// SCROLL-OFFSET space (which the `ScrollArea` measures from the strip's left edge). Every
    /// content-space point must pass through it before being used as a scroll offset.
    #[must_use]
    pub(super) fn viewport_content_inset_x(&self, viewport_width: f32) -> f32 {
        let scaled_content_width = self.scene.content_world_width.max(1.0) * self.state.zoom;
        let row_width = self.canvas_row_screen_width(viewport_width);
        ((row_width - scaled_content_width).max(0.0)) * 0.5
    }

    /// Largest valid horizontal scroll offset for `viewport_width`; `0.0` when the strip fits.
    #[must_use]
    pub(super) fn max_scroll_offset_x_for_viewport(&self, viewport_width: f32) -> f32 {
        let row_width = self.canvas_row_screen_width(viewport_width);
        (row_width - viewport_width.max(1.0)).max(0.0)
    }

    /// Absolute horizontal scroll offset for a position given as `scroll_x_from_center`, the
    /// distance (screen points) from the centered offset `max_scroll_x / 2`, clamped to
    /// `[0, max_scroll_x]`.
    ///
    /// This is the strip-independent horizontal coordinate: since a page sits at `(R - w) / 2` in
    /// a strip of width `R`, its screen x is `(V - w) / 2 - scroll_x_from_center` for every strip
    /// width, so equal `scroll_x_from_center` means equal page position on screen (up to the clamp).
    #[must_use]
    pub(super) fn scroll_x_for_offset_from_center(max_scroll_x: f32, scroll_x_from_center: f32) -> f32 {
        let max_scroll_x = max_scroll_x.max(0.0);
        (max_scroll_x * 0.5 + scroll_x_from_center).clamp(0.0, max_scroll_x)
    }

    /// Horizontal scroll offset that keeps every page at the same screen x when the strip width
    /// changes from `old_strip_width` to `new_strip_width` at an unchanged `viewport_width` (and
    /// zoom); `scroll_x` is the offset read back under the old strip.
    ///
    /// Preserves the offset relative to the centered offset (`scroll_x - old_max / 2`), i.e.
    /// shifts by half the change of the scroll range. The result is clamped to the new range, so
    /// a view looking into a gutter that disappeared lands on the nearest edge instead.
    #[must_use]
    pub(super) fn compensated_scroll_x(old_strip_width: f32, new_strip_width: f32, viewport_width: f32, scroll_x: f32) -> f32 {
        // Same viewport floor as `max_scroll_offset_x_for_viewport`.
        let viewport_width = viewport_width.max(1.0);
        let old_max = (old_strip_width - viewport_width).max(0.0);
        let new_max = (new_strip_width - viewport_width).max(0.0);
        let from_center = scroll_x.clamp(0.0, old_max) - old_max * 0.5;
        Self::scroll_x_for_offset_from_center(new_max, from_center)
    }

    /// Distance (screen points) of the current horizontal scroll offset from the centered offset
    /// of this canvas' strip, measured through the last scene pass' viewport width. Strip
    /// independent (see [`Self::scroll_x_for_offset_from_center`]). Meaningless before the first
    /// scene pass; callers gate on `scroll_inner_rect` (the snapshot's `laid_out`).
    #[must_use]
    pub(super) fn scroll_x_from_center(&self) -> f32 {
        let viewport_width = self.scene.scroll_inner_rect.map_or(0.0, |rect| rect.width());
        self.scene.scroll_offset.x - self.max_scroll_offset_x_for_viewport(viewport_width) * 0.5
    }

    /// Resolves a deferred scroll request into an absolute scroll offset against the CURRENT
    /// strip widths and zoom at `viewport_width`. Must run after the scene pass has stored this
    /// frame's widths, or a `FromCenter` request resolves against a stale strip.
    #[must_use]
    pub(super) fn resolve_pending_scroll_offset(&self, request: PendingScrollOffset, viewport_width: f32) -> Vec2 {
        match request {
            PendingScrollOffset::Absolute(offset) => offset,
            PendingScrollOffset::FromCenter {
                scroll_x_from_center,
                scroll_y,
            } => egui::vec2(
                Self::scroll_x_for_offset_from_center(
                    self.max_scroll_offset_x_for_viewport(viewport_width),
                    scroll_x_from_center,
                ),
                scroll_y.max(0.0),
            ),
        }
    }

    pub(super) fn aside_available_widths_for_page_viewport(
        &self,
        image_rect: Rect,
        viewport_rect: Rect,
    ) -> [f32; 2] {
        let side_margin = self.state.side_margin.max(0.0);
        let left_span = (image_rect.left() - viewport_rect.left() - side_margin * 2.0).max(0.0);
        let right_span = (viewport_rect.right() - image_rect.right() - side_margin * 2.0).max(0.0);
        [
            self.calc_bubble_width(left_span),
            self.calc_bubble_width(right_span),
        ]
    }

    /// Ends the automatic horizontal centering for good.
    ///
    /// Called by every navigation intent that installs an explicit horizontal offset of its own
    /// (a laid-out viewport-snapshot restore, an applied page focus), so the centering can never
    /// pull the view back afterwards.
    pub(super) fn latch_horizontal_centering(&mut self) {
        self.scene.horizontal_centering = HorizontalCenteringState::Latched;
    }

    /// Horizontal-centering offset to request from the `ScrollArea` this frame, or `None` when the
    /// canvas must not drive the offset.
    ///
    /// `geometry_settled` states whether the strip geometry can still grow (see
    /// [`Self::canvas_page_geometry_settled`]). While it is provisional the canvas keeps
    /// RE-centering every frame, because an offset centered on a partially decoded ribbon is not
    /// centered on the final one; once it settles, the request is the last one. A read-back offset
    /// that is not the one this canvas last requested is a user scroll and latches the centering
    /// permanently — the user owns the view from then on.
    ///
    /// Two frames are skipped without any state change other than forgetting the pending request:
    /// an unusable `viewport_width` (`<= 1.0`) and a provisional geometry with no scroll range.
    /// Both mean "this canvas requested nothing this frame", so the next read-back must not be
    /// compared against an older request.
    pub(super) fn initial_horizontal_center_scroll_offset(
        &mut self,
        viewport_width: f32,
        geometry_settled: bool,
    ) -> Option<Vec2> {
        let last_requested_x = match self.scene.horizontal_centering {
            HorizontalCenteringState::Latched => return None,
            HorizontalCenteringState::Live { last_requested_x } => last_requested_x,
        };
        // A frame drawn at a degenerate width (a collapsing or animating dock layout, a canvas
        // rect that has not been sized yet) carries no usable geometry: the `max(1.0)` guards
        // inside the width helpers would turn nearly the whole strip into scroll range and center
        // the view on garbage — which, on settled geometry, would then be LATCHED. Skip such a
        // frame entirely: no latch, and no recorded request, because the offset the `ScrollArea`
        // reports for it says nothing about what the user did.
        if viewport_width <= 1.0 {
            self.scene.horizontal_centering = HorizontalCenteringState::Live {
                last_requested_x: None,
            };
            return None;
        }
        if let Some(requested_x) = last_requested_x
            && (self.scene.scroll_offset.x - requested_x).abs() > HORIZONTAL_CENTER_READBACK_EPS_PX
        {
            self.latch_horizontal_centering();
            return None;
        }
        let max_scroll_x = self.max_scroll_offset_x_for_viewport(viewport_width);
        if max_scroll_x <= f32::EPSILON {
            // The strip fits the viewport: the row inset alone centers the content and there is
            // nothing to scroll.
            if geometry_settled {
                // Settled geometry means it stays that way, so stop watching.
                self.latch_horizontal_centering();
            } else {
                // Provisional geometry can regain a scroll range later (a page still decoding, a
                // viewport widened by the startup maximize, an aside side disappearing). Drop the
                // stale request: we did NOT request an offset this frame, so the next read-back is
                // not ours to compare against — egui clamps the offset to 0 here, and matching that
                // 0 against an older request would be misread as a user scroll and would latch the
                // ribbon against the left edge for good.
                self.scene.horizontal_centering = HorizontalCenteringState::Live {
                    last_requested_x: None,
                };
            }
            return None;
        }
        let centered_x = max_scroll_x * 0.5;
        self.scene.horizontal_centering = if geometry_settled {
            HorizontalCenteringState::Latched
        } else {
            HorizontalCenteringState::Live {
                last_requested_x: Some(centered_x),
            }
        };
        Some(egui::vec2(centered_x, self.scene.scroll_offset.y.max(0.0)))
    }

    /// Scroll offset that keeps the pages in place after a pure strip-width change, or `None` when
    /// no compensation is due this frame.
    ///
    /// Called last in the scene pass' request chain, so a zoom anchor, a pending scroll request
    /// or a centering request of this frame always wins. Compensates only when:
    /// - the centering is `Latched` — while `Live` it owns the offset, and a compensation request
    ///   recorded nowhere would make the next read-back look like a user scroll;
    /// - no page focus is still pending (it installs its own offset once resolvable);
    /// - zoom and viewport width equal the previous pass' (a zoom carries its own anchor, and a
    ///   viewport resize keeps egui's absolute offset by design);
    /// - the strip width actually changed — re-requesting an unchanged offset every frame would
    ///   fight the user's own scrolling.
    #[must_use]
    fn strip_width_compensation_offset(
        &self,
        previous: Option<StripLayoutStamp>,
        current: StripLayoutStamp,
    ) -> Option<Vec2> {
        let previous = previous?;
        if self.scene.horizontal_centering != HorizontalCenteringState::Latched
            || self.scene.pending_focus.is_some()
            || current.viewport_width <= 1.0
            || (previous.zoom - current.zoom).abs() > STRIP_COMPENSATION_ZOOM_EPS
            || (previous.viewport_width - current.viewport_width).abs()
                > STRIP_COMPENSATION_VIEWPORT_EPS_PX
            || (previous.strip_screen_width - current.strip_screen_width).abs()
                <= STRIP_COMPENSATION_VIEWPORT_EPS_PX
        {
            return None;
        }
        let compensated_x = Self::compensated_scroll_x(
            previous.strip_screen_width,
            current.strip_screen_width,
            current.viewport_width,
            self.scene.scroll_offset.x,
        );
        Some(egui::vec2(compensated_x, self.scene.scroll_offset.y.max(0.0)))
    }

    fn canvas_row_width_for_page(&self, page_idx: usize, image_width: f32) -> f32 {
        if image_width <= 0.0 {
            return 1.0;
        }
        let side_margin = self.state.side_margin.max(0.0);
        let aside_scale = self.aside_scale_factor();
        let base_bubble_width = if self.state.scale_bubbles {
            self.state.bubble_max_width.max(self.state.bubble_min_width)
        } else {
            self.state.bubble_min_width
        }
        .max(1.0);
        let expanded_aside_width = base_bubble_width * aside_scale;
        // Reserve room for one aside column, or two when the second-column mode is enabled so the
        // far column stays reachable via horizontal scroll (ribbon->near, near->far, far->edge gaps
        // plus two equal columns). The actual per-side split still depends on live viewport span.
        let columns = if self.state.aside_second_column {
            2.0
        } else {
            1.0
        };
        let side_space = side_margin * (columns + 1.0) + expanded_aside_width * columns;

        let [has_left_aside, has_right_aside] = self
            .scene
            .page_aside_presence
            .get(&page_idx)
            .copied()
            .unwrap_or([false, false]);
        let left_extra = if self.state.show_bubbles && has_left_aside {
            side_space
        } else {
            0.0
        };
        let right_extra = if self.state.show_bubbles && has_right_aside {
            side_space
        } else {
            0.0
        };
        let symmetric_side_extra = left_extra.max(right_extra);

        (image_width + symmetric_side_extra * 2.0).max(1.0)
    }

    /// World-space widths of the page strip, both measured in one pass over the project pages.
    ///
    /// Pages whose size is not resolvable yet are skipped, so both widths GROW while the source
    /// loader decodes the ribbon.
    #[must_use]
    fn canvas_strip_world_widths(
        &self,
        project: &ProjectData,
        page_infos: &HashMap<usize, PageImageInfo>,
    ) -> CanvasStripWorldWidths {
        let mut widths = CanvasStripWorldWidths {
            content: 1.0,
            max_page: 1.0,
        };
        for page in &project.pages {
            let Some(page_info) = page_infos.get(&page.idx) else {
                continue;
            };
            let Some(page_size_px) = page_info_content_size(page_info) else {
                continue;
            };
            if page_size_px.x <= 0.0 || page_size_px.y <= 0.0 {
                continue;
            }
            widths.content = widths
                .content
                .max(self.canvas_row_width_for_page(page.idx, page_size_px.x));
            widths.max_page = widths.max_page.max(page_size_px.x);
        }
        widths
    }

    /// True when no page can still change the strip geometry: every project page either has a
    /// resolvable content size or has permanently failed to load.
    ///
    /// `page_infos` is seeded with zero sizes and filled asynchronously, so the strip widths grow
    /// over the first frames of a session. A FAILED page counts as settled: it will never gain a
    /// size, and waiting for it would keep the canvas re-centering forever.
    #[must_use]
    fn canvas_page_geometry_settled(
        project: &ProjectData,
        page_infos: &HashMap<usize, PageImageInfo>,
    ) -> bool {
        project.pages.iter().all(|page| {
            page_infos.get(&page.idx).is_some_and(|info| {
                if page_info_content_size(info).is_some() {
                    return true;
                }
                match info.load_state {
                    SourcePageLoadState::Loading | SourcePageLoadState::Available => false,
                    SourcePageLoadState::Failed => true,
                }
            })
        })
    }

    /// Records a zoom anchor: the world point under `anchor_pos` (the viewport center when
    /// `None`) stays under it after a zoom change applied AFTER this call.
    ///
    /// The `prev == new` case of [`Self::capture_pending_view_anchor`].
    pub(super) fn capture_pending_zoom_anchor(
        &mut self,
        anchor_pos: Option<Pos2>,
        fallback_rect: Rect,
    ) {
        let viewport_rect = self.scene.scroll_inner_rect.unwrap_or(fallback_rect);
        let anchor_screen = anchor_pos.unwrap_or_else(|| viewport_rect.center());
        self.capture_pending_view_anchor(anchor_screen, anchor_screen, fallback_rect);
    }

    /// Records a view anchor for the next scene pass: the world point under `prev_screen` (at
    /// the CURRENT zoom and scroll offset) is placed under `new_screen` at whatever zoom is set
    /// before that pass. Call it BEFORE changing `state.zoom`.
    ///
    /// The viewport is last frame's scroll inner rect, or `fallback_rect` before the first scene
    /// pass; a non-positive viewport records no anchor. `prev_screen` is clamped into the
    /// viewport (as a zoom anchor always was) and `new_screen` keeps its full displacement from
    /// `prev_screen`, so a pan of `d` moves the scroll offset by exactly `-d` within the
    /// scrollable range. The scene pass clamps the resulting offset (`scroll_offset_for_zoom_anchor`).
    pub(super) fn capture_pending_view_anchor(
        &mut self,
        prev_screen: Pos2,
        new_screen: Pos2,
        fallback_rect: Rect,
    ) {
        let viewport_rect = self.scene.scroll_inner_rect.unwrap_or(fallback_rect);
        if !viewport_rect.is_positive() {
            self.scene.pending_zoom_anchor = None;
            return;
        }
        let prev_local = egui::vec2(
            (prev_screen.x - viewport_rect.left()).clamp(0.0, viewport_rect.width()),
            (prev_screen.y - viewport_rect.top()).clamp(0.0, viewport_rect.height()),
        );
        let old_zoom = self.state.zoom.max(f32::EPSILON);
        let inset_x = self.viewport_content_inset_x(viewport_rect.width());
        let clamped_scroll_x = self.scene.scroll_offset.x.clamp(
            0.0,
            self.max_scroll_offset_x_for_viewport(viewport_rect.width()),
        );
        let content_focus = egui::vec2(
            (clamped_scroll_x + prev_local.x - inset_x).max(0.0),
            (self.scene.scroll_offset.y + prev_local.y).max(0.0),
        );
        self.scene.pending_zoom_anchor = Some(PendingZoomAnchor {
            viewport_local: prev_local + (new_screen - prev_screen),
            world_focus: content_focus / old_zoom,
        });
    }

    pub(super) fn scroll_offset_for_zoom_anchor(&self, anchor: PendingZoomAnchor) -> Vec2 {
        let target_content_pos = anchor.world_focus * self.state.zoom;
        let viewport_width = self
            .scene
            .scroll_inner_rect
            .map_or(0.0, |rect| rect.width())
            .max(0.0);
        let inset_x = self.viewport_content_inset_x(viewport_width);
        let max_scroll_x = self.max_scroll_offset_x_for_viewport(viewport_width);
        egui::vec2(
            (target_content_pos.x + inset_x - anchor.viewport_local.x).clamp(0.0, max_scroll_x),
            (target_content_pos.y - anchor.viewport_local.y).max(0.0),
        )
    }

    /// Selects the on-top bubble under a primary press in `OnTopFocusMode::Aside` before the
    /// widgets run (their hit rects belong to the aside cards in that mode). Widget-owned press
    /// feedback like the press-select of the bubble widgets, not a binding; off while the bubble
    /// widgets are locked (zoom drag, `view.pan`).
    fn prime_on_top_aside_focus_selection(
        &mut self,
        ctx: &egui::Context,
        reserved_pages: &[ReservedCanvasPage],
        frame: CanvasFrameParams,
    ) {
        if !self.editable
            || self.state.on_top_focus_mode != OnTopFocusMode::Aside
            || frame.zoom_drag_active
            || frame.space_pan_drag_enabled
        {
            return;
        }

        let pointer_pos = ctx.input(|i| {
            if i.pointer.primary_down() || i.pointer.primary_clicked() {
                i.pointer.interact_pos()
            } else {
                None
            }
        });
        let Some(pointer_pos) = pointer_pos else {
            return;
        };

        for reserved_page in reserved_pages {
            let page_frame = reserved_page.page_frame;
            if !page_frame.page_in_view || !page_frame.image_rect.contains(pointer_pos) {
                continue;
            }

            if let Some(bid) = bubble_on_top_ui::focus_candidate_at_scene_pos(
                self,
                page_frame.page_idx,
                page_frame.image_rect,
                pointer_pos,
            ) {
                self.bubble_runtime.selected_bubble = Some(bid);
                return;
            }
        }
    }

    pub(super) fn begin_canvas_frame(
        &mut self,
        canvas_rect: Rect,
        suppress_wheel_scroll: bool,
        zoom_drag_active: bool,
    ) -> CanvasFrameParams {
        // `view.pan` (Space by default) is a held mode the router reports; it never activates
        // while a text edit has focus, so typing a space in a bubble field does not pan.
        let pan_mode_active = self
            .input_frame
            .as_ref()
            .is_some_and(|input| input.mode_active(ms_input::view::PAN));
        self.scene.pan_mode_active = pan_mode_active;
        CanvasFrameParams {
            canvas_rect,
            suppress_wheel_scroll,
            zoom_drag_active,
            // Render-suppressed pages stay enabled here: `draw_overlay_on_page` still uploads them
            // and skips only their painting.
            overlays_enabled: self.overlay_runtime.overlays_model.is_some()
                && self.overlay_runtime.overlays_visible,
            space_pan_drag_enabled: pan_mode_active,
        }
    }

    /// Whether the bubble widgets sense hover only this frame: a zoom drag runs, or `view.pan` is
    /// held — then a drag that starts on a bubble, card or handle goes to the `ScrollArea`
    /// (pans) instead of moving the bubble.
    #[must_use]
    pub(super) fn bubble_widgets_locked(&self) -> bool {
        self.scene.zoom_drag.active() || self.scene.pan_mode_active
    }

    pub(super) fn draw_canvas_scene(
        &mut self,
        params: CanvasSceneDrawParams<'_>,
    ) -> egui::scroll_area::ScrollAreaOutput<()> {
        let CanvasSceneDrawParams {
            ctx,
            ui,
            project,
            page_infos,
            texture_cache,
            hooks,
            frame,
            overlay_budget,
            source_upload_budget,
        } = params;
        let zoom_anchor_offset = self
            .scene
            .pending_zoom_anchor
            .map(|anchor| self.scroll_offset_for_zoom_anchor(anchor));
        // Taken now (a pending request is consumed by this pass whether or not it wins) but
        // resolved only after the strip widths below are stored: a snapshot's `FromCenter` request
        // is relative to the strip this canvas lays out THIS frame.
        let pending_scroll_offset = self.scene.pending_scroll_offset.take();
        let strip_widths = self.canvas_strip_world_widths(project, page_infos);
        let content_world_width = strip_widths.content;
        self.scene.content_world_width = content_world_width;
        self.scene.max_page_world_width = strip_widths.max_page;
        // The strip widths above still grow while pages decode, so the centering must know
        // whether the geometry it would latch on is the final one.
        let geometry_settled = Self::canvas_page_geometry_settled(project, page_infos);
        // Viewport width for the centering comes from the last scene pass' inner rect, the same
        // source `scroll_offset_for_zoom_anchor` and `try_apply_pending_focus` map through, so all
        // three space mappings can never disagree. `canvas_rect` only backs the very first frame,
        // before any scene pass has produced an inner rect.
        let centering_viewport_width = self
            .scene
            .scroll_inner_rect
            .map_or(frame.canvas_rect.width(), |rect| rect.width());
        let previous_strip_layout = self.scene.last_strip_layout;
        let strip_layout = StripLayoutStamp {
            strip_screen_width: self.canvas_row_screen_width(centering_viewport_width),
            zoom: self.state.zoom,
            viewport_width: centering_viewport_width,
        };
        self.scene.last_strip_layout = Some(strip_layout);
        let requested_offset = zoom_anchor_offset
            .or_else(|| {
                pending_scroll_offset.map(|request| {
                    self.resolve_pending_scroll_offset(request, centering_viewport_width)
                })
            })
            .or_else(|| {
                self.initial_horizontal_center_scroll_offset(
                    centering_viewport_width,
                    geometry_settled,
                )
            })
            .or_else(|| self.strip_width_compensation_offset(previous_strip_layout, strip_layout));
        let mut scroll_area = egui::ScrollArea::both()
            .id_salt(self.scroll_area_id_salt)
            .auto_shrink([false, false])
            .scroll_source(egui::scroll_area::ScrollSource {
                scroll_bar: true,
                drag: if frame.space_pan_drag_enabled
                    && !frame.zoom_drag_active
                {
                    egui::scroll_area::DragScroll::Always
                } else {
                    egui::scroll_area::DragScroll::Never
                },
                mouse_wheel: !frame.suppress_wheel_scroll,
            });
        if let Some(offset) = requested_offset {
            scroll_area = scroll_area.scroll_offset(offset);
        }

        let mut scene_output = scroll_area.show(ui, |ui| {
            self.scene.visible_scene_rect = Some(ui.clip_rect());
            // The page strip is positioned explicitly (edge_margin / page_spacing in world
            // units scaled by zoom); egui's ambient item_spacing must not add incidental
            // gaps between page rows, otherwise screen tops stop being linear in world space
            // and the camera transform (screen = world*scale + translation) can no longer
            // reproduce them. Zero item_spacing only for the strip layout (the add_space +
            // allocate_exact_size cursor below), then restore it before drawing aside/on-top
            // bubbles: those bubbles are positioned by explicit child rects, but their inner
            // widgets inherit this ui's style spacing when no per-bubble scale override
            // applies, so a globally zeroed spacing would collapse intra-bubble layout.
            let saved_item_spacing = ui.spacing().item_spacing;
            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
            let edge_margin_world = self.state.edge_margin.max(0.0);
            let edge_margin = edge_margin_world * self.state.zoom;
            let page_gap_world = if self.state.separate_pages {
                self.state.page_spacing.max(0.0)
            } else {
                0.0
            };
            let page_gap = page_gap_world * self.state.zoom;
            ui.add_space(edge_margin);

            let strip_viewport = PageStripViewport {
                content_world_width,
                // Unexpanded viewport; `Self::page_in_view` expands it by
                // `PAGE_VISIBILITY_MARGIN_PX` internally (equivalent to the old
                // `clip_rect().expand(256.0)` test).
                viewport_rect: ui.clip_rect(),
                viewport_center_y: ui.clip_rect().center().y,
            };
            // The per-frame transform must be re-established from this frame's first
            // laid-out page, so clear the previous frame's "established" marker.
            self.scene.view_established_this_frame = false;
            let mut current_page = CurrentPageTracker::default();
            let mut has_drawn_any_page = false;
            let mut reserved_pages = Vec::new();
            let mut page_world_top = edge_margin_world;

            for page in &project.pages {
                let Some(page_info) = page_infos.get(&page.idx) else {
                    continue;
                };
                let Some(page_size_px) = page_info_content_size(page_info) else {
                    continue;
                };
                if has_drawn_any_page && page_gap > 0.0 {
                    ui.add_space(page_gap);
                    page_world_top += page_gap_world;
                }

                let Some((page_frame, response)) = self.reserve_canvas_page_frame(
                    ui,
                    page.idx,
                    page_size_px,
                    page_world_top,
                    strip_viewport,
                    &mut current_page,
                ) else {
                    continue;
                };

                if page_frame.page_in_view && frame.overlays_enabled {
                    let ov_w = page_size_px.x.round().max(1.0) as usize;
                    let ov_h = page_size_px.y.round().max(1.0) as usize;
                    self.ensure_overlay_for_page_size(page.idx, [ov_w, ov_h]);
                }

                reserved_pages.push(ReservedCanvasPage {
                    page_idx: page.idx,
                    page_frame,
                    response,
                });
                has_drawn_any_page = true;
                page_world_top += page_size_px.y;
            }

            // Strip rows are fully allocated; restore the ambient spacing so aside/on-top
            // bubble child UIs (which inherit this ui's style when unscaled) keep their
            // intended intra-bubble layout.
            ui.spacing_mut().item_spacing = saved_item_spacing;

            for reserved_page in &reserved_pages {
                let page_texture = texture_cache.get_mut(&reserved_page.page_idx);
                self.draw_canvas_page_base_layers(CanvasPageBaseLayerParams {
                    ctx,
                    ui,
                    page_texture,
                    page_frame: reserved_page.page_frame,
                    hooks,
                    frame,
                    overlay_budget,
                    source_upload_budget,
                });
            }

            self.prime_on_top_aside_focus_selection(ctx, &reserved_pages, frame);

            if self.state.show_bubbles {
                for reserved_page in &reserved_pages {
                    self.draw_canvas_page_aside_layer(ui, project, reserved_page.page_frame, hooks);
                }
                for reserved_page in &reserved_pages {
                    self.draw_canvas_page_on_top_layer(
                        ui,
                        project,
                        reserved_page.page_frame,
                        hooks,
                    );
                }
            }

            for reserved_page in &reserved_pages {
                self.handle_canvas_page_interactions(
                    &reserved_page.response,
                    project,
                    reserved_page.page_frame,
                    hooks,
                    frame,
                );
            }

            // Zero laid-out pages keep the historical fallback of page index 0.
            self.scene.scroll_center_idx = current_page.current().unwrap_or(0);

            // The transform was already established during page reservation and now
            // drives every page's `image_rect`. Re-validate it here against the first
            // laid-out page for self-consistency (round-trip, clamp, anchor cross-check);
            // this is diagnostic only and never mutates `self.scene.view`.
            if self.scene.view_established_this_frame
                && let Some(first) = reserved_pages.first()
            {
                let idx = first.page_idx;
                let image_rect = first.page_frame.image_rect;
                if let Some(world_rect) = self.scene.page_world_rects.get(idx).copied() {
                    self.warn_on_view_transform_drift(self.scene.view, world_rect, image_rect);
                }
            }

            // Bottom strip margin: zero item_spacing again so egui does not insert an
            // incidental theme gap before this trailing space, keeping the bottom edge
            // margin exactly `edge_margin` (matching the top edge).
            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
            ui.add_space(edge_margin);
        });
        // Tabs decorate the vertical scrollbar (e.g. translation status marks) after
        // the scene is laid out, so the bar geometry and bubble positions are final.
        self.render_scrollbar_marks(ui, &scene_output, project, hooks);
        // After the marks, so they match the bars egui painted this frame; the forwarded offset
        // shows next frame, as egui's own wheel scroll does.
        forward_wheel_hidden_by_capture_layer(ui, &mut scene_output, input::capture_layer_for(self.scroll_area_id_salt), !frame.suppress_wheel_scroll);
        scene_output
    }

    /// Shadow validation: checks that the freshly computed `view` reproduces the
    /// laid-out page geometry and is self-consistent, logging at most once on drift.
    ///
    /// This is the only consumer of `self.scene.view` and is purely diagnostic: it
    /// never mutates layout, never panics, and never alters rendering. The `with_anchor`
    /// based `view` and the `ScrollArea` layout must agree (`screen = world * scale +
    /// translation`); a drift would mean a future camera switch would visibly jump, so a
    /// one-shot warning is emitted. The `screen_to_world(world_to_screen(p)) == p`
    /// round-trip guards the inverse, and `clamp_translation` over the page's own world
    /// rect and screen image rect must be a no-op (the page is already within bounds).
    fn warn_on_view_transform_drift(
        &mut self,
        view: ViewTransform,
        world_rect: Rect,
        image_rect: Rect,
    ) {
        if self.scene.view_drift_warned {
            return;
        }
        // Tolerance in screen points; generous so sub-pixel rounding never warns.
        const DRIFT_TOLERANCE_PX: f32 = 1.0;
        let mapped = view.world_rect_to_screen(world_rect);
        let forward_drift = (mapped.min.x - image_rect.min.x)
            .abs()
            .max((mapped.min.y - image_rect.min.y).abs())
            .max((mapped.max.x - image_rect.max.x).abs())
            .max((mapped.max.y - image_rect.max.y).abs());
        let round_trip = view.screen_to_world(view.world_to_screen(world_rect.min));
        let round_trip_drift = (round_trip.x - world_rect.min.x)
            .abs()
            .max((round_trip.y - world_rect.min.y).abs());
        // The page is already laid out inside the strip, so clamping its own world rect
        // against its own screen rect must leave the translation unchanged.
        let clamped = view.clamp_translation(world_rect, image_rect);
        let clamp_drift = ((clamped.translation.x - view.translation.x).abs())
            .max((clamped.translation.y - view.translation.y).abs());
        // `with_anchor(scale, world_min -> screen_min)` must reconstruct the same transform
        // as the direct translation formula used to build `view`; this cross-checks the two
        // construction paths the future camera will rely on.
        let anchored =
            ViewTransform::default().with_anchor(view.scale, world_rect.min, image_rect.left_top());
        let anchor_drift = ((anchored.translation.x - view.translation.x).abs())
            .max((anchored.translation.y - view.translation.y).abs());

        if forward_drift > DRIFT_TOLERANCE_PX
            || round_trip_drift > DRIFT_TOLERANCE_PX
            || clamp_drift > f64::from(DRIFT_TOLERANCE_PX)
            || anchor_drift > f64::from(DRIFT_TOLERANCE_PX)
        {
            self.scene.view_drift_warned = true;
            runtime_log::log_warn(format!(
                "[canvas::scene] shadow ViewTransform drift; forward={forward_drift:.3}px \
                 round_trip={round_trip_drift:.3}px clamp={clamp_drift:.3} \
                 anchor={anchor_drift:.3} scale={:.3}",
                view.scale
            ));
        }
    }

    /// Maximum per-edge drift, in screen points, allowed between the old ad-hoc
    /// `image_rect` and the transform-derived one before the equivalence guard warns.
    const IMAGE_RECT_DRIFT_TOLERANCE_PX: f32 = 0.5;

    /// Returns the largest absolute per-edge difference between two screen rects.
    #[must_use]
    fn max_edge_drift(a: Rect, b: Rect) -> f32 {
        (a.min.x - b.min.x)
            .abs()
            .max((a.min.y - b.min.y).abs())
            .max((a.max.x - b.max.x).abs())
            .max((a.max.y - b.max.y).abs())
    }

    /// Equivalence guard for increment 3: warns at most once if the transform-derived
    /// page `image_rect` drifts from the old ad-hoc rect by more than
    /// `IMAGE_RECT_DRIFT_TOLERANCE_PX` on any edge. Reuses the `view_drift_warned`
    /// once-guard so it can never spam, never panics, and never alters rendering.
    fn warn_on_image_rect_drift(&mut self, old_image_rect: Rect, derived_image_rect: Rect) {
        if self.scene.view_drift_warned {
            return;
        }
        let drift = Self::max_edge_drift(old_image_rect, derived_image_rect);
        if drift > Self::IMAGE_RECT_DRIFT_TOLERANCE_PX {
            self.scene.view_drift_warned = true;
            runtime_log::log_warn(format!(
                "[canvas::scene] ViewTransform image_rect drift {drift:.3}px exceeds \
                 {tol:.3}px; old={old_image_rect:?} derived={derived_image_rect:?}",
                tol = Self::IMAGE_RECT_DRIFT_TOLERANCE_PX
            ));
        }
    }

    /// Allocates page `page_idx`'s row in the strip, records its world and screen rects, feeds
    /// `current_page`, and returns the frame plus the row's click response.
    ///
    /// `page_size_px` is the unscaled page size and `page_world_top` its strip-space top.
    /// Returns `None` (allocating nothing) for an empty page size.
    pub(super) fn reserve_canvas_page_frame(
        &mut self,
        ui: &mut egui::Ui,
        page_idx: usize,
        page_size_px: Vec2,
        page_world_top: f32,
        strip_viewport: PageStripViewport,
        current_page: &mut CurrentPageTracker,
    ) -> Option<(CanvasScenePageFrame, egui::Response)> {
        if page_size_px.x <= 0.0 || page_size_px.y <= 0.0 {
            return None;
        }
        let PageStripViewport {
            content_world_width,
            viewport_rect,
            viewport_center_y,
        } = strip_viewport;
        let image_size = page_size_px * self.state.zoom;
        let viewport_width = ui.clip_rect().width().max(1.0);
        let content_screen_width = content_world_width.max(1.0) * self.state.zoom;
        // The widest page is read from the scene state rather than passed in: `draw_canvas_scene`
        // stores it in the same pass that produces `content_world_width`, so both describe the
        // same frame's geometry.
        let max_page_screen_width = self.scene.max_page_world_width.max(0.0) * self.state.zoom;
        let (row_screen_width, image_left_offset) = Self::canvas_page_x_layout(
            viewport_width,
            content_screen_width,
            max_page_screen_width,
            image_size.x,
        );
        let row_size = egui::vec2(row_screen_width, image_size.y);
        let row_sense = Sense::click();
        // The `ScrollArea` stays authoritative for content size, scrollbars, and scroll
        // offset read-back, so the row is allocated exactly as before.
        let (row_rect, response) = ui.allocate_exact_size(row_size, row_sense);
        // Old ad-hoc screen rect: kept to bootstrap the per-frame transform and as the
        // equivalence-guard reference. The transform-derived rect below is authoritative.
        let old_image_rect = Rect::from_min_size(
            egui::pos2(row_rect.left() + image_left_offset, row_rect.top()),
            image_size,
        );

        if page_idx >= self.scene.page_world_rects.len() {
            self.scene
                .page_world_rects
                .resize(page_idx + 1, Rect::from_min_size(Pos2::ZERO, Vec2::ZERO));
        }
        // World rect is computed exactly as before (content-centered, unscaled strip).
        let world_rect = Rect::from_min_size(
            egui::pos2(
                ((content_world_width - page_size_px.x) * 0.5).max(0.0),
                page_world_top,
            ),
            page_size_px,
        );
        self.scene.page_world_rects[page_idx] = world_rect;

        // Establish the single per-frame transform from the FIRST laid-out page's old
        // geometry, then map every page (including this first one) through it. Because
        // the horizontal centering offset equals `world_min.x * scale` and the vertical
        // strip origin is page-independent, this one translation reproduces every page's
        // old `image_rect`.
        if !self.scene.view_established_this_frame {
            self.scene.view =
                Self::view_from_layout(self.state.zoom, world_rect.min, old_image_rect.left_top());
            self.scene.view_established_this_frame = true;
        }
        let image_rect = self.scene.view.world_rect_to_screen(world_rect);
        // Equivalence guard: warn at most once if the transform-derived rect drifts from
        // the old ad-hoc rect by more than half a pixel on any edge. Diagnostic only; the
        // transform-derived rect is the one actually used.
        self.warn_on_image_rect_drift(old_image_rect, image_rect);

        if page_idx >= self.scene.page_rects.len() {
            self.scene
                .page_rects
                .resize(page_idx + 1, Rect::from_min_size(Pos2::ZERO, Vec2::ZERO));
        }
        self.scene.page_rects[page_idx] = image_rect;
        self.scene.page_aside_widths.insert(
            page_idx,
            self.aside_available_widths_for_page_viewport(image_rect, ui.clip_rect()),
        );

        current_page.observe(page_idx, image_rect.top(), viewport_center_y);

        Some((
            CanvasScenePageFrame {
                page_idx,
                row_rect,
                image_rect,
                page_in_view: Self::page_in_view(&self.scene.view, world_rect, viewport_rect),
            },
            response,
        ))
    }

    fn draw_canvas_page_base_layers(&mut self, params: CanvasPageBaseLayerParams<'_>) {
        let CanvasPageBaseLayerParams {
            ctx,
            ui,
            page_texture,
            page_frame,
            hooks,
            frame,
            overlay_budget,
            source_upload_budget,
        } = params;
        if !page_frame.page_in_view {
            return;
        }

        let viewport_rect = self.scene.visible_scene_rect.unwrap_or(page_frame.row_rect);

        if let Some(page_texture) = page_texture {
            let mut linear_used_this_frame = false;
            let mut nearest_used_this_frame = false;
            let mut source_upload_work_remaining = false;
            let current_frame = ui.ctx().cumulative_frame_nr();
            // `scale` is points-per-source-pixel; it mirrors `self.state.zoom` but is read
            // from the authoritative transform so tile placement matches `image_rect`.
            let scale = self.scene.view.scale;
            for (tile_idx, tile) in page_texture.tiles.iter_mut().enumerate() {
                let tile_rect = Rect::from_min_size(
                    egui::pos2(
                        page_frame.image_rect.left() + tile.origin_px.x * scale,
                        page_frame.image_rect.top() + tile.origin_px.y * scale,
                    ),
                    tile.size_px * scale,
                );
                if !tile_rect.intersects(viewport_rect) {
                    continue;
                }
                if tile.linear_texture.is_none() {
                    if source_upload_budget.try_consume(tile.rgba.len()) {
                        let color_image = egui::ColorImage::from_rgba_unmultiplied(
                            [tile.size_px.x as usize, tile.size_px.y as usize],
                            &tile.rgba,
                        );
                        tile.linear_texture = Some(ui.ctx().load_texture(
                            format!("page-{}-tile-{}-linear", page_frame.page_idx, tile_idx),
                            color_image,
                            egui::TextureOptions::LINEAR,
                        ));
                    } else {
                        source_upload_work_remaining = true;
                    }
                }
                if self.pixel_sampling_nearest && tile.nearest_texture.is_none() {
                    if source_upload_budget.try_consume(tile.rgba.len()) {
                        let color_image = egui::ColorImage::from_rgba_unmultiplied(
                            [tile.size_px.x as usize, tile.size_px.y as usize],
                            &tile.rgba,
                        );
                        tile.nearest_texture = Some(ui.ctx().load_texture(
                            format!("page-{}-tile-{}-nearest", page_frame.page_idx, tile_idx),
                            color_image,
                            egui::TextureOptions::NEAREST,
                        ));
                    } else {
                        source_upload_work_remaining = true;
                    }
                }
                let (texture_id, used_nearest) = if self.pixel_sampling_nearest {
                    if let Some(texture) = tile.nearest_texture.as_ref() {
                        (Some(texture.id()), true)
                    } else {
                        (
                            tile.linear_texture.as_ref().map(egui::TextureHandle::id),
                            false,
                        )
                    }
                } else {
                    (
                        tile.linear_texture.as_ref().map(egui::TextureHandle::id),
                        false,
                    )
                };
                if let Some(texture_id) = texture_id {
                    if used_nearest {
                        nearest_used_this_frame = true;
                    } else {
                        linear_used_this_frame = true;
                    }
                    ui.painter().image(
                        texture_id,
                        tile_rect,
                        Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }
            }
            if linear_used_this_frame {
                page_texture.linear_last_used_frame = current_frame;
            }
            if nearest_used_this_frame {
                page_texture.nearest_last_used_frame = current_frame;
            }
            if source_upload_work_remaining {
                ui.ctx().request_repaint();
            }
        }

        if frame.overlays_enabled {
            self.draw_overlay_on_page(
                ui,
                page_frame.page_idx,
                page_frame.image_rect,
                &mut overlay_budget.tile_budget,
                &mut overlay_budget.bytes_budget,
            );
        }

        hooks.draw_canvas_mask_overlay_on_page(
            ui,
            ctx,
            page_frame.page_idx,
            page_frame.image_rect,
            self.state.zoom,
        );
        hooks.draw_canvas_overlay_on_page(
            ui,
            ctx,
            page_frame.page_idx,
            page_frame.image_rect,
            self.state.zoom,
        );

        // The pixel grid is drawn in a single late overlay pass
        // (`draw_visible_pixel_grid_overlay`) so it sits above source, overlay,
        // and mask layers; it is intentionally not drawn here.
    }

    /// Draws the per-pixel inspection grid over `image_rect`.
    ///
    /// This is the canvas' POLICY layer over the shared painter
    /// (`canvas::pixel_grid::draw_pixel_grid`): the canvas gates the grid on the same DPI-correct
    /// magnification notion (`zoom * pixels_per_point`) and threshold as NEAREST sampling, so both
    /// switch on together. The painter itself is gate-free, because the PS editor drives it from a
    /// manual checkbox instead.
    fn draw_pixel_grid_on_page(&self, ui: &mut egui::Ui, image_rect: Rect) {
        // Points-per-source-pixel from the authoritative transform (numerically equal to
        // `self.state.zoom`); keeps grid alignment consistent with the painted tiles.
        let zoom = self.scene.view.scale;
        // Gate on the UNCLAMPED ppp so the grid switches on together with NEAREST sampling
        // (which also uses the raw `ctx.pixels_per_point()`); the painter clamps only its own
        // alignment math, where a sub-1 ppp would distort the pixel-snapping arithmetic.
        let real_pixels_per_point = ui.ctx().pixels_per_point();
        if !super::pixel_inspection_recommended_for(zoom, real_pixels_per_point) {
            return;
        }
        super::pixel_grid::draw_pixel_grid(
            ui.painter(),
            image_rect,
            zoom,
            ui.clip_rect(),
            real_pixels_per_point,
        );
    }

    pub(super) fn draw_visible_pixel_grid_overlay(&self, ui: &mut egui::Ui) {
        if !self.pixel_grid_visible {
            return;
        }
        for page_rect in &self.scene.page_rects {
            if page_rect.intersects(ui.clip_rect()) {
                self.draw_pixel_grid_on_page(ui, *page_rect);
            }
        }
    }

    pub(super) fn draw_canvas_page_aside_layer(
        &mut self,
        ui: &mut egui::Ui,
        project: &ProjectData,
        page_frame: CanvasScenePageFrame,
        hooks: &mut dyn CanvasHooks,
    ) {
        if !page_frame.page_in_view {
            return;
        }

        // Single-pass bucketing: bucket this page's runtime bubbles once instead of two
        // independent `page_bubbles` scans (aside Left, aside Right). The owned buckets borrow
        // nothing from `self`, so we move their Vecs out before the `&mut self` draw call below.
        let buckets = self.page_bubbles_bucketed(page_frame.page_idx);
        let aside_left_items = buckets.aside_left;
        let aside_right_items = buckets.aside_right;
        bubble_aside_ui::draw_aside_for_page(
            self,
            ui,
            project,
            page_frame,
            aside_left_items,
            aside_right_items,
            hooks,
        );
    }

    pub(super) fn draw_canvas_page_on_top_layer(
        &mut self,
        ui: &mut egui::Ui,
        project: &ProjectData,
        page_frame: CanvasScenePageFrame,
        hooks: &mut dyn CanvasHooks,
    ) {
        if !page_frame.page_in_view {
            return;
        }

        // Single-pass bucketing: bucket this page's runtime bubbles once instead of two
        // independent `page_bubbles` scans (on-top Left, on-top Right). On-top bubbles are always
        // text bubbles, so each item maps to a plain bubble id; preserve Left-then-Right order.
        let buckets = self.page_bubbles_bucketed(page_frame.page_idx);
        let on_top_bubble_ids: Vec<i64> = buckets
            .on_top_left
            .into_iter()
            .chain(buckets.on_top_right)
            .map(|item| item.bid)
            .collect();
        bubble_on_top_ui::draw_on_top_for_page(
            self,
            ui,
            project,
            page_frame.image_rect,
            on_top_bubble_ids,
            hooks,
        );
    }

    /// The page context-menu target for a menu opened at `pos` (screen points) on `page_frame`:
    /// the page and its uv when `pos` is on the page image and not on a bubble, else `None`
    /// (the bubble's own menu handles it, or the point is in the row's side gutter).
    pub(super) fn canvas_context_menu_target_at(
        &self,
        page_frame: CanvasScenePageFrame,
        pos: Pos2,
    ) -> Option<CanvasContextMenuTarget> {
        if !page_frame.image_rect.contains(pos) {
            return None;
        }
        let on_bubble = bubble_on_top_ui::on_top_hit_test(
            self,
            page_frame.page_idx,
            page_frame.image_rect,
            pos,
        ) || bubble_aside_ui::aside_hit_test(self, page_frame.page_idx, pos);
        (!on_bubble).then(|| CanvasContextMenuTarget {
            page_idx: page_frame.page_idx,
            page_uv: Self::uv_from_scene(page_frame.image_rect, pos),
        })
    }

    pub(super) fn handle_canvas_page_interactions(
        &mut self,
        response: &egui::Response,
        project: &ProjectData,
        page_frame: CanvasScenePageFrame,
        hooks: &mut dyn CanvasHooks,
        frame: CanvasFrameParams,
    ) {
        // The `canvas.page.menu` gesture and a finger long-press open the page menu through the
        // SAME target code; only the open position differs (see `touch::context_menu_open_pos`).
        // `None`: egui reports a secondary click the menu binding does not own (another modifier
        // held, the menu rebound): the menu is skipped this frame.
        let page_menu = self.page_menu_clicked(response);
        let menu_click_pos = if page_menu == Some(true) {
            response.interact_pointer_pos()
        } else {
            None
        };
        let open_pos = context_menu_open_pos(
            menu_click_pos,
            self.scene.touch_long_press_at,
            response.rect,
        );
        // The point that opened this page's menu this frame when it was not egui's own secondary
        // click (a finger long-press, or a menu binding on another button), handed to the popup
        // as its anchor: a finger has no hover position for egui's own anchoring, and the popup
        // helper opens by itself only on a secondary click.
        let mut menu_anchor_at = None;
        if self.editable
            && !frame.zoom_drag_active
            && !hooks.suppress_canvas_page_context_menu(page_frame.page_idx)
            && let Some(open_pos) = open_pos
        {
            self.bubble_runtime.canvas_context_menu_target =
                self.canvas_context_menu_target_at(page_frame, open_pos);
            if !response.secondary_clicked()
                && self.bubble_runtime.canvas_context_menu_target.is_some()
            {
                menu_anchor_at = Some(open_pos);
            }
        }
        if self.editable
            && page_menu.is_some()
            && !hooks.suppress_canvas_page_context_menu(page_frame.page_idx)
            && self
                .bubble_runtime
                .canvas_context_menu_target
                .is_some_and(|target| target.page_idx == page_frame.page_idx)
        {
            let create_label = create_bubble_context_menu_label(hooks.page_menu_create_bubble_shortcut());
            context_menu_popup(response, menu_anchor_at).show(|ui| {
                let handled_by_hook = self
                    .bubble_runtime
                    .canvas_context_menu_target
                    .filter(|target| target.page_idx == page_frame.page_idx)
                    .is_some_and(|target| {
                        hooks.draw_canvas_page_context_menu(
                            ui,
                            project,
                            target.page_idx,
                            target.page_uv,
                        )
                    });
                if handled_by_hook {
                    return;
                }
                if ui
                    .add_enabled(
                        self.editable,
                        egui::Button::new(create_label.as_str()),
                    )
                    .clicked()
                {
                    if !self.create_bubble_from_canvas_context_menu(ui.ctx(), project, None) {
                        runtime_log::log_warn(format!(
                            "[canvas::scene] failed to create bubble from context menu; page_idx={}",
                            page_frame.page_idx
                        ));
                    }
                    self.bubble_runtime.canvas_context_menu_target = None;
                    ui.close();
                }
                if ui
                    .add_enabled(self.editable, egui::Button::new(t!("canvas.page_menu.create_image_bubble")))
                    .clicked()
                {
                    if !self.create_image_bubble_from_canvas_context_menu(ui.ctx(), project) {
                        runtime_log::log_warn(format!(
                            "[canvas::scene] failed to create image bubble from context menu; page_idx={}",
                            page_frame.page_idx
                        ));
                    }
                    self.bubble_runtime.canvas_context_menu_target = None;
                    ui.close();
                }
                if ui
                    .add_enabled(
                        self.editable && self.bubble_runtime.copied_bubble_data.is_some(),
                        egui::Button::new(t!("canvas.page_menu.paste_bubble")),
                    )
                    .clicked()
                {
                    if !self.create_bubble_from_canvas_context_menu(
                        ui.ctx(),
                        project,
                        Some(BubbleCopyPasteTarget::WholeBubble),
                    ) {
                        runtime_log::log_warn(format!(
                            "[canvas::scene] failed to paste whole bubble from context menu; page_idx={}",
                            page_frame.page_idx
                        ));
                    }
                    self.bubble_runtime.canvas_context_menu_target = None;
                    ui.close();
                }
                if ui
                    .add_enabled(
                        self.editable,
                        egui::Button::new(t!("canvas.page_menu.paste_new_bubble_original")),
                    )
                    .clicked()
                {
                    if !self.create_bubble_from_canvas_context_menu(
                        ui.ctx(),
                        project,
                        Some(BubbleCopyPasteTarget::Original),
                    ) {
                        runtime_log::log_warn(format!(
                            "[canvas::scene] failed to paste original text into new bubble from context menu; page_idx={}",
                            page_frame.page_idx
                        ));
                    }
                    self.bubble_runtime.canvas_context_menu_target = None;
                    ui.close();
                }
                if ui
                    .add_enabled(
                        self.editable,
                        egui::Button::new(t!("canvas.page_menu.paste_new_bubble_translation")),
                    )
                    .clicked()
                {
                    if !self.create_bubble_from_canvas_context_menu(
                        ui.ctx(),
                        project,
                        Some(BubbleCopyPasteTarget::Translation),
                    ) {
                        runtime_log::log_warn(format!(
                            "[canvas::scene] failed to paste translation text into new bubble from context menu; page_idx={}",
                            page_frame.page_idx
                        ));
                    }
                    self.bubble_runtime.canvas_context_menu_target = None;
                    ui.close();
                }
            });
        }
        if !frame.zoom_drag_active
            && self.gesture_clicked(response, input::TARGET_PAGE, input::PAGE_CLICK)
        {
            self.bubble_runtime.canvas_context_menu_target = None;
            if let Some(mouse_pos) = response.interact_pointer_pos()
                && !hooks.on_page_click(page_frame.page_idx, mouse_pos)
            {
                if let Some(bid) = self.bubble_runtime.move_active_bid {
                    self.place_or_move_bubble(
                        bid,
                        page_frame.page_idx,
                        page_frame.image_rect,
                        mouse_pos,
                    );
                    self.bubble_runtime.move_active_bid = None;
                } else {
                    self.deselect_bubble_at_page_point(page_frame, mouse_pos);
                }
            }
        }
        // A finger tap stands for a primary click the touch router stripped: on bare page it runs
        // the same deselect, never the hook, placement or menu side of the click.
        if self.touch_tap_deselects_bubble(
            &response.ctx,
            page_frame,
            response.rect,
            response.layer_id,
            frame.zoom_drag_active,
        ) {
            response.ctx.request_repaint();
        }
    }

    /// The ONE "a primary press on the page deselects" rule, shared by the mouse page click
    /// (`canvas.page.click`, after `CanvasHooks::on_page_click` declined it and outside move mode)
    /// and the finger tap (`touch_tap_deselects_bubble`): `pos` (screen points) on page
    /// `page_frame` clears the bubble selection unless it lies on an on-top bubble or an aside
    /// card. Returns whether a selection was cleared.
    pub(super) fn deselect_bubble_at_page_point(
        &mut self,
        page_frame: CanvasScenePageFrame,
        pos: Pos2,
    ) -> bool {
        let on_bubble = bubble_on_top_ui::on_top_hit_test(
            self,
            page_frame.page_idx,
            page_frame.image_rect,
            pos,
        ) || bubble_aside_ui::aside_hit_test(self, page_frame.page_idx, pos);
        if on_bubble {
            return false;
        }
        self.bubble_runtime.selected_bubble.take().is_some()
    }

    pub(super) fn draw_canvas_viewport_ui(
        &mut self,
        ctx: &egui::Context,
        project: &ProjectData,
        status: CanvasUiStatus,
        frame: CanvasFrameParams,
        hooks: &mut dyn CanvasHooks,
        panel_dock: &mut PanelDockState,
    ) {
        // The canvas' own controls are a DOCK tab now (`CANVAS_RIBBON_TAB`), declared by the owning
        // program tab inside the hook below; the horizontal scrollbar rect is already cached (see
        // `cache_scrollbar_rects`), so the bottom hint can anchor itself just above the bar.
        self.draw_canvas_bottom_hint(ctx, &frame);
        hooks.draw_canvas_overlay_top_left(
            ctx,
            frame.canvas_rect,
            self,
            project,
            status,
            panel_dock,
        );
    }

    /// Draws the body of the «Лента» dock tab ([`crate::CANVAS_RIBBON_TAB`]): the page
    /// counter, the zoom row with its right-aligned canvas-shortcuts hover chip, the
    /// "show bubbles" checkbox and the bubble-opacity slider.
    ///
    /// `total_pages` is the project's page count; `0` renders as `0 / 1`, matching the pre-dock
    /// panel. Called by all three canvas program tabs from
    /// [`CanvasHooks::draw_canvas_overlay_top_left`], i.e. still inside `CanvasView::draw` and
    /// therefore BEFORE `publish_canvas_settings` — an edit made here reaches the canvas settings
    /// snapshot in the same frame, exactly as it did when the panel was an `Area`.
    ///
    /// Cheap: four rows of widgets, no I/O and no allocation beyond the two formatted labels.
    pub fn draw_ribbon_tab_body(&mut self, ui: &mut egui::Ui, total_pages: usize) {
        let cur_page = if total_pages == 0 {
            0
        } else {
            self.scene.scroll_center_idx.min(total_pages - 1) + 1
        };
        ui.label(format!("{} / {}", cur_page, total_pages.max(1)));
        ui.add_space(2.0);
        Self::draw_zoom_and_shortcuts_row(ui, &format!("{:.1}×", self.state.zoom), self.labels.chip_rows());
        ui.add_space(4.0);
        ui.checkbox(&mut self.state.show_bubbles, t!("canvas.controls.show_bubbles"));
        ui.add(
            WheelSlider::new(&mut self.state.bubble_opacity, 0.0..=1.0)
                .text(t!("canvas.controls.bubble_opacity")),
        );
    }

    /// Draws the zoom label with the canvas-shortcuts hover chip right-aligned on the same row.
    ///
    /// `Sides` stretches the row to the full available width, which is deliberate HERE and was a
    /// defect in the pre-dock panel: an auto-sized `Area` reported "available" as the whole screen,
    /// so the stretched row fed its own width back into the panel and grew it by one item-spacing
    /// per frame — which is why the old code allocated the row at a separately measured
    /// chip-free width. A dock body has a finite width, and the dock re-measures a tab's HEIGHT
    /// only: `CollapsiblePanel` reports back the width it was GIVEN, never the drawn one
    /// (`panel_dock/panel.rs::measured_size`). Stretching therefore cannot become a size request
    /// and the panel stays shrinkable, so the chip can simply right-align against the body.
    ///
    /// `chip_rows` are the canvas' shortcut rows (`input::CanvasLabels`), rendered by the chip.
    fn draw_zoom_and_shortcuts_row(ui: &mut egui::Ui, zoom_text: &str, chip_rows: &[CanvasHintRow]) {
        egui::containers::Sides::new().show(
            ui,
            |ui| {
                ui.label(zoom_text);
            },
            |ui| Self::draw_canvas_shortcuts_chip(ui, chip_rows),
        );
    }

    /// Draws the collapsible bottom-center keyboard-shortcut hint for the current frame.
    ///
    /// Does nothing when the owning tab supplied no hint (`bottom_hint == None`). The hint is
    /// bottom-pinned just above the horizontal scrollbar (or the inner viewport bottom when no bar
    /// is drawn) and never overlaps the bar. Collapsed shows only an up-arrow toggle; expanded
    /// slides a popup panel up from the anchor line with the arrow riding above it. Clicking the
    /// arrow toggles `bottom_hint_collapsed`; the reveal is animated via `animate_bool_responsive`.
    /// Stores the drawn rect in `scene.canvas_bottom_hint_rect` (a view / touch surface hole).
    pub(super) fn draw_canvas_bottom_hint(&mut self, ctx: &egui::Context, frame: &CanvasFrameParams) {
        // Gap in logical points between the hint's bottom edge and the scrollbar / viewport bottom.
        const GAP: f32 = 6.0;

        let Some(hint) = self.bottom_hint.as_ref() else {
            return;
        };
        let rows = hint.rows.clone();

        // Bottom edge sits just above the horizontal scrollbar when present, else just above the
        // inner viewport bottom; both are last-frame geometry cached before this pass runs.
        let bottom_ref = self
            .scene
            .scroll_horizontal_bar_rect
            .map(|r| r.top())
            .or_else(|| self.scene.scroll_inner_rect.map(|r| r.bottom()))
            .unwrap_or(frame.canvas_rect.bottom());
        let anchor_y = bottom_ref - GAP;
        let center_x = frame.canvas_rect.center().x;

        let mut collapsed = self.bottom_hint_collapsed;
        let expanded = !collapsed;
        let reveal =
            ctx.animate_bool_responsive(egui::Id::new("canvas_bottom_hint_reveal"), expanded);
        let cached_size = self.scene.bottom_hint_body_size;
        // Body size measured this frame at (near-)full reveal, written back after the Area closes.
        let mut measured_body_size: Option<Vec2> = None;

        let area = egui::Area::new(egui::Id::new("canvas_bottom_hint"))
            .pivot(egui::Align2::CENTER_BOTTOM)
            .fixed_pos(egui::pos2(center_x, anchor_y))
            .order(egui::Order::Middle)
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    // Arrow toggle sits above the body (top-down layout), so with the CENTER_BOTTOM
                    // pivot the body's bottom stays at `anchor_y` and the arrow rides upward.
                    let (icon, tooltip) = if collapsed {
                        ("\u{25B2}", t!("canvas.bottom_hint.expand_tooltip"))
                    } else {
                        ("\u{25BC}", t!("canvas.bottom_hint.collapse_tooltip"))
                    };
                    if ui.small_button(icon).on_hover_text(tooltip).clicked() {
                        collapsed = !collapsed;
                    }

                    if reveal <= 0.001 {
                        return;
                    }
                    ui.add_space(2.0);
                    // Only clip to a partial bottom slice while mid-animation AND a full size has
                    // already been measured; otherwise draw the body at its natural size and record
                    // the size for the next animation.
                    let partial = if reveal < 0.999 { cached_size } else { None };
                    if let Some(full) = partial {
                        // Reserve a growing bottom slice and draw the full body clipped to it,
                        // bottom-aligned, so the panel slides up from behind the anchor line.
                        let revealed_h = (full.y * reveal).max(0.0);
                        let (slot, _resp) =
                            ui.allocate_exact_size(egui::vec2(full.x, revealed_h), Sense::hover());
                        let body_rect =
                            Rect::from_min_size(egui::pos2(slot.left(), slot.bottom() - full.y), full);
                        let mut body_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(body_rect)
                                .layout(egui::Layout::top_down(egui::Align::Center)),
                        );
                        body_ui.set_clip_rect(slot);
                        Self::draw_bottom_hint_body(&mut body_ui, &rows);
                    } else {
                        let size = Self::draw_bottom_hint_body(ui, &rows).rect.size();
                        measured_body_size = Some(size);
                    }
                });
            });

        if let Some(size) = measured_body_size {
            self.scene.bottom_hint_body_size = Some(size);
        }
        self.bottom_hint_collapsed = collapsed;
        self.scene.canvas_bottom_hint_rect = Some(area.response.rect);
    }

    /// Renders the bottom-hint popup body (title + shortcut rows) into `ui` and returns its frame
    /// response. Each row shows its label left and monospaced `keys` right, with an optional "?"
    /// help icon between them; a row with empty `keys` renders as a full-width informational line.
    /// Unlike the shortcuts chip, this body is a real panel, so its rows may carry `help`.
    /// Stateless: no `self` access.
    fn draw_bottom_hint_body(ui: &mut egui::Ui, rows: &[CanvasHintRow]) -> egui::Response {
        egui::Frame::popup(ui.style())
            .show(ui, |ui| {
                ui.label(egui::RichText::new(t!("canvas.bottom_hint.title")).strong());
                ui.add_space(2.0);
                Self::draw_hint_rows_grid(ui, "canvas_bottom_hint_grid", rows);
            })
            .response
    }

    /// Number of grid columns `rows` needs: 3 when any row carries help (label / "?" / keys),
    /// otherwise 2 (label / keys). Pure; the extra column exists only when something fills it.
    #[must_use]
    fn hint_grid_columns(rows: &[CanvasHintRow]) -> usize {
        if rows.iter().any(|row| row.help.is_some()) {
            3
        } else {
            2
        }
    }

    /// Builds the `HelpHint` widget for one row's typed help payload.
    fn hint_help_widget(help: &CanvasHintHelp) -> HelpHint {
        match help {
            CanvasHintHelp::Text(text) => HelpHint::text(text.clone()),
            CanvasHintHelp::Animation(hint) => HelpHint::animated(*hint),
            CanvasHintHelp::TextAndAnimation { text, animation } => {
                HelpHint::animated(*animation).with_text(text.clone())
            }
        }
    }

    /// Renders shortcut rows as a grid: `label` left, monospaced `keys` right. A row with empty
    /// `keys` renders as a full-width label. `grid_id` must be unique per live call site.
    ///
    /// When at least one row carries `help`, the grid gains a third column between label and keys
    /// holding that row's "?" icon (`Self::hint_grid_columns`); rows without help allocate an empty
    /// cell there so `keys` cannot slide into the help column. `egui::Grid` hard-codes cell
    /// alignment to `Align2::LEFT_CENTER` (`egui-0.35.0/src/grid.rs:189-195`) and `Ui::add_space` is
    /// debug-asserted against inside a grid (`egui-0.35.0/src/placer.rs:150-156`), so the empty cell
    /// is a zero-size `Ui::allocate_space`, which advances the cell cursor like any widget.
    ///
    /// # Warnings
    /// - **`help` does not work inside a tooltip.** The icon reveals its payload through its own
    ///   hover tooltip, and egui cannot open a tooltip inside a tooltip. Call sites that render this
    ///   grid within `on_hover_ui` (the shortcuts chip, `input::CanvasLabels`) must keep every `help` at
    ///   `None`.
    /// - **`min_col_width(0.0)` assumes wide label/keys.** `Grid::min_col_width` is global to all
    ///   columns (`egui-0.35.0/src/grid.rs:372-378`) and defaults to `Spacing::interact_size.x`
    ///   (~40pt), which would inflate the ~14pt icon column. Dropping it to 0 is therefore required
    ///   in three-column mode, and is only visually neutral while the label and keys columns are
    ///   wider than 40pt by content; shorter content would render narrower than in two-column mode.
    fn draw_hint_rows_grid(ui: &mut egui::Ui, grid_id: &str, rows: &[CanvasHintRow]) {
        let columns = Self::hint_grid_columns(rows);
        let has_help = columns > 2;
        let mut grid = egui::Grid::new(grid_id)
            .num_columns(columns)
            .spacing(egui::vec2(16.0, 2.0));
        if has_help {
            grid = grid.min_col_width(0.0);
        }
        grid.show(ui, |ui| {
            for row in rows {
                ui.label(&row.label);
                if has_help {
                    match row.help.as_ref() {
                        Some(help) => {
                            Self::hint_help_widget(help).show(ui);
                        }
                        // Keep the keys in their own column: an empty cell still has to be
                        // allocated for the grid cursor to advance past the help column.
                        None => {
                            ui.allocate_space(Vec2::ZERO);
                        }
                    }
                }
                if !row.keys.is_empty() {
                    ui.monospace(&row.keys);
                }
                ui.end_row();
            }
        });
    }

    /// Renders the canvas-shortcuts hover chip inline into `ui`: a subtle, non-interactive weak
    /// label (`canvas.shortcuts_hint.title`) that reveals the shared viewer actions (zoom, pan,
    /// scroll) with their CURRENT bindings as a tooltip on hover. `rows` come from the input
    /// registry (`input::CanvasLabels`: action title + binding label, alternatives " / "), so a
    /// rebinding shows here at once. Drawn on the zoom row of the controls panel (see
    /// `draw_ribbon_tab_body`); hover-only, so it takes no click and has no persisted state.
    ///
    /// # Warning
    /// These rows must never carry `help`: the chip renders them inside its hover tooltip, and a
    /// "?" icon there could not open its own tooltip.
    fn draw_canvas_shortcuts_chip(ui: &mut egui::Ui, rows: &[CanvasHintRow]) {
        let label = egui::Label::new(egui::RichText::new(t!("canvas.shortcuts_hint.title")).weak())
            // Keep the chip on a single line; the panel is sized by the wider rows below, so it fits.
            .wrap_mode(egui::TextWrapMode::Extend)
            .sense(egui::Sense::hover());
        ui.add(label).on_hover_ui(|ui| {
            Self::draw_hint_rows_grid(ui, "canvas_shortcuts_hint_grid", rows);
        });
    }
}

/// Applies the frame's wheel scroll to the canvas `ScrollArea` when the canvas' own capture layer
/// hid the pointer from it, replicating egui 0.36.2's wheel branch (`Prepared::end`,
/// `containers/scroll_area.rs`) on the stored `scroll_area::State`.
///
/// egui applies the wheel only when the topmost interactable layer under the pointer is the
/// `ScrollArea`'s own, and the capture `Area` (`CanvasView::draw_capture_area`) sits above it for
/// as long as egui counts it visible (raised this frame or the previous one). The trigger is
/// therefore egui's own fact, `layer_id_at(pointer) == capture_layer`, never a copy of the raise
/// rule; when the area is down nothing here runs. Everything else follows egui's branch:
/// `wheel_allowed` stands for the canvas' `ScrollSource::mouse_wheel` (false while a claim locks
/// the view, the zoom modifier is held or a zoom drag runs), the parent `ui` must be enabled, no
/// widget may be dragged, the pointer must be inside the area's inner rect; per axis (both are
/// enabled: the canvas uses `ScrollArea::both()`, multiplier 1) a component scrolls only away
/// from its bound and only a scrolled component of `smooth_scroll_delta` is zeroed. That delta is
/// already post-router (wheel owned by an `ms-input` axis is zeroed in `InputRouter::begin_frame`)
/// and folded by egui (Shift -> horizontal; a zoom-modifier wheel never reaches it). Like egui's
/// branch, the new offset shows from the next frame on; unlike it, a pending scroll-to animation
/// target (private egui state) is not cancelled.
pub(super) fn forward_wheel_hidden_by_capture_layer<R>(
    ui: &egui::Ui,
    scroll_output: &mut egui::scroll_area::ScrollAreaOutput<R>,
    capture_layer: egui::LayerId,
    wheel_allowed: bool,
) {
    if !wheel_allowed || !ui.is_enabled() {
        return;
    }
    let ctx = ui.ctx();
    let Some(pointer) = ctx.pointer_interact_pos() else {
        return;
    };
    if !scroll_output.inner_rect.contains(pointer) || ctx.dragged_id().is_some() || ctx.layer_id_at(pointer) != Some(capture_layer) {
        return;
    }
    let delta = ctx.input(|input| input.smooth_scroll_delta());
    if delta == Vec2::ZERO {
        return;
    }
    // `show` stored the state it returned; reload it so every private field stays egui's own.
    let Some(mut state) = egui::scroll_area::State::load(ctx, scroll_output.id) else {
        return;
    };
    let max_offset = scroll_output.content_size - scroll_output.inner_rect.size();
    let mut scrolled = [false; 2];
    for axis in 0..2 {
        let axis_delta = delta[axis];
        let scrolling_up = state.offset[axis] > 0.0 && axis_delta > 0.0;
        let scrolling_down = state.offset[axis] < max_offset[axis] && axis_delta < 0.0;
        if scrolling_up || scrolling_down {
            state.offset[axis] -= axis_delta;
            scrolled[axis] = true;
        }
    }
    if !scrolled.contains(&true) {
        return;
    }
    // egui clamps after its wheel branch in the same `end`; this runs after `end`, so clamp here.
    state.offset = state.offset.min(max_offset).max(Vec2::ZERO);
    scroll_output.state.offset = state.offset;
    state.store(ctx, scroll_output.id);
    ctx.input_mut(|input| {
        for (axis, _) in scrolled.iter().enumerate().filter(|(_, scrolled)| **scrolled) {
            input.smooth_scroll_delta[axis] = 0.0;
        }
    });
    ctx.request_repaint();
}

/// The page menu's "Create bubble" label, with `shortcut` (the tab's binding text,
/// `CanvasHooks::page_menu_create_bubble_shortcut`) when it has a non-empty one.
fn create_bubble_context_menu_label(shortcut: Option<String>) -> String {
    match shortcut.as_deref() {
        Some(shortcut) if !shortcut.is_empty() => tf!("canvas.page_menu.create_bubble_shortcut", shortcut = shortcut),
        Some(_) | None => t!("canvas.page_menu.create_bubble").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// World-space page tops for `heights` laid out like the scene pass does: first top at
    /// `edge_margin`, then `height + gap` per page.
    fn strip_tops(heights: &[f32], edge_margin: f32, gap: f32) -> Vec<f32> {
        let mut top = edge_margin;
        heights
            .iter()
            .map(|height| {
                let this_top = top;
                top += height + gap;
                this_top
            })
            .collect()
    }

    /// Runs the tracker over `(page_idx, top)` pairs in strip order.
    fn current_page_for(pages: &[(usize, f32)], center_y: f32) -> Option<usize> {
        let mut tracker = CurrentPageTracker::default();
        for &(page_idx, top) in pages {
            tracker.observe(page_idx, top, center_y);
        }
        tracker.current()
    }

    fn indexed(tops: &[f32]) -> Vec<(usize, f32)> {
        tops.iter().copied().enumerate().collect()
    }

    #[test]
    fn current_page_short_then_tall_flips_at_next_page_top() {
        let heights = [1545.0, 15456.0, 15563.0, 14118.0, 16879.0, 15531.0];
        let gap = 200.0;
        let tops = strip_tops(&heights, 200.0, gap);
        let pages = indexed(&tops);
        let page0_bottom = tops[0] + heights[0];
        // Inside page 0 and anywhere in the gap after it: still page 0.
        assert_eq!(current_page_for(&pages, tops[0] + 10.0), Some(0));
        assert_eq!(current_page_for(&pages, page0_bottom + 1.0), Some(0));
        assert_eq!(current_page_for(&pages, tops[1] - 0.5), Some(0));
        // As soon as the center line reaches page 1's top, page 1 is current.
        assert_eq!(current_page_for(&pages, tops[1]), Some(1));
        assert_eq!(current_page_for(&pages, tops[1] + 1.0), Some(1));
        // The old center-to-center rule still reported page 0 here (~22% into page 1).
        assert_eq!(current_page_for(&pages, tops[1] + 3000.0), Some(1));
        for (idx, top) in tops.iter().enumerate() {
            assert_eq!(current_page_for(&pages, top + heights[idx] * 0.5), Some(idx));
        }
    }

    #[test]
    fn current_page_in_gap_is_upper_page() {
        let tops = strip_tops(&[1000.0, 1000.0, 1000.0], 200.0, 200.0);
        let pages = indexed(&tops);
        // Gap between page 1 (bottom 2400) and page 2 (top 2600).
        assert_eq!(current_page_for(&pages, 2500.0), Some(1));
        assert_eq!(current_page_for(&pages, 2599.0), Some(1));
    }

    #[test]
    fn current_page_above_first_is_first_and_below_last_is_last() {
        let tops = strip_tops(&[1000.0, 2000.0, 500.0], 200.0, 200.0);
        let pages = indexed(&tops);
        assert_eq!(current_page_for(&pages, 0.0), Some(0));
        assert_eq!(current_page_for(&pages, -5000.0), Some(0));
        assert_eq!(current_page_for(&pages, 1_000_000.0), Some(2));
    }

    #[test]
    fn current_page_single_page_and_empty_strip() {
        assert_eq!(current_page_for(&[(0, 200.0)], 0.0), Some(0));
        assert_eq!(current_page_for(&[(0, 200.0)], 9000.0), Some(0));
        assert_eq!(current_page_for(&[], 100.0), None);
    }

    #[test]
    fn current_page_skips_unlaid_pages_by_index() {
        // Pages 0 and 2 are not laid out (unloaded / 0x0): the strip holds pages 1, 3, 4.
        let tops = strip_tops(&[800.0, 800.0, 800.0], 200.0, 200.0);
        let pages = vec![(1, tops[0]), (3, tops[1]), (4, tops[2])];
        // Above the strip: the first LAID-OUT page, not page index 0.
        assert_eq!(current_page_for(&pages, 0.0), Some(1));
        assert_eq!(current_page_for(&pages, tops[1] + 10.0), Some(3));
        assert_eq!(current_page_for(&pages, tops[2] - 10.0), Some(3));
        assert_eq!(current_page_for(&pages, tops[2] + 10.0), Some(4));
    }

    #[test]
    fn current_page_equal_heights_switches_at_each_top() {
        let tops = strip_tops(&[1000.0; 4], 200.0, 200.0);
        let pages = indexed(&tops);
        for (idx, top) in tops.iter().enumerate() {
            assert_eq!(current_page_for(&pages, *top), Some(idx));
            assert_eq!(current_page_for(&pages, top + 999.0), Some(idx));
            if idx > 0 {
                assert_eq!(current_page_for(&pages, top - 1.0), Some(idx - 1));
            }
        }
    }

    /// Builds a `CanvasView` with the scene state needed by the pure scroll/zoom
    /// helpers, without touching any live egui `Ui`/`Context`.
    ///
    /// Models a ribbon of one page filling the whole content row (no aside gutters), so the
    /// widest-page width equals the content width.
    fn view_with_layout(zoom: f32, content_world_width: f32, viewport: Rect) -> CanvasView {
        let mut view = CanvasView::default();
        view.state.zoom = zoom;
        view.scene.content_world_width = content_world_width;
        view.scene.max_page_world_width = content_world_width;
        view.scene.scroll_inner_rect = Some(viewport);
        view
    }

    #[test]
    fn zoom_anchor_round_trip_reproduces_offset_across_scales() {
        // Contract: an anchor captured by `capture_pending_zoom_anchor` at the
        // current zoom reproduces the same scroll offset via
        // `scroll_offset_for_zoom_anchor` when zoom is unchanged (the round trip the
        // directed-zoom path relies on). Tested for the clamp endpoints and 1.0.
        let viewport = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 800.0));
        let content_world_width = 1400.0;
        for scale in [0.2_f32, 1.0, 5.0] {
            let mut view = view_with_layout(scale, content_world_width, viewport);
            // A scroll offset inside the valid range for this zoom.
            let max_x = view.max_scroll_offset_x_for_viewport(viewport.width());
            let start_offset = egui::vec2(max_x * 0.5, 120.0);
            view.scene.scroll_offset = start_offset;

            // Capture an anchor at an interior viewport point.
            let anchor_pos = Some(egui::pos2(640.0, 300.0));
            view.capture_pending_zoom_anchor(anchor_pos, viewport);
            let anchor = view
                .scene
                .pending_zoom_anchor
                .expect("anchor must be captured for a positive viewport");

            // With zoom unchanged, the reconstructed offset must match the (clamped)
            // starting offset.
            let reproduced = view.scroll_offset_for_zoom_anchor(anchor);
            let expected_x = start_offset.x.clamp(0.0, max_x);
            assert!(
                (reproduced.x - expected_x).abs() <= 1e-2,
                "scale {scale}: x {reproduced:?} != {expected_x}"
            );
            assert!(
                (reproduced.y - start_offset.y).abs() <= 1e-2,
                "scale {scale}: y {reproduced:?} != {start_offset:?}"
            );
        }
    }


    /// Input grid of the zoom-anchor characterization test: `(zoom, scroll offset, viewport,
    /// anchor)`. Covers the zoom clamp endpoints, an offset past the horizontal range (clamped),
    /// a viewport not at the origin, anchors outside the viewport (clamped), the `None` anchor
    /// (viewport center) and a degenerate viewport (no anchor).
    fn zoom_anchor_characterization_cases() -> Vec<(f32, f32, Vec2, Rect, Option<Pos2>)> {
        let origin = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 800.0));
        let shifted = Rect::from_min_size(egui::pos2(37.0, 64.0), egui::vec2(900.0, 700.0));
        let empty = Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(0.0, 300.0));
        vec![
            (1.0, 1400.0, egui::vec2(120.0, 40.0), origin, Some(egui::pos2(640.0, 300.0))),
            (1.0, 4000.0, egui::vec2(5000.0, 40.0), origin, Some(egui::pos2(640.0, 300.0))),
            (0.2, 4000.0, egui::vec2(0.0, 0.0), origin, Some(egui::pos2(10.0, 790.0))),
            (5.0, 4000.0, egui::vec2(30000.0, 9000.0), origin, Some(egui::pos2(999.0, 1.0))),
            (5.0, 1400.0, egui::vec2(99999.0, 50.0), origin, Some(egui::pos2(500.0, 400.0))),
            (2.5, 4000.0, egui::vec2(12000.0, 1200.0), shifted, Some(egui::pos2(-50.0, 2000.0))),
            (2.5, 4000.0, egui::vec2(12000.0, 1200.0), shifted, Some(egui::pos2(400.0, 300.0))),
            (0.7, 4000.0, egui::vec2(3500.0, 20.0), shifted, None),
            (1.3, 4000.0, egui::vec2(10.0, 20.0), empty, Some(egui::pos2(12.0, 12.0))),
        ]
    }

    /// Characterization of `capture_pending_zoom_anchor`, frozen from its output BEFORE it became
    /// the `prev == new` case of `capture_pending_view_anchor`: `(viewport_local.x,
    /// viewport_local.y, world_focus.x, world_focus.y)` per case of
    /// [`zoom_anchor_characterization_cases`], `None` = no anchor.
    #[test]
    fn zoom_anchor_capture_matches_frozen_characterization() {
        let golden: [Option<(f32, f32, f32, f32)>; 9] = [
            Some((640.0, 300.0, 0.0, 340.0)),
            Some((640.0, 300.0, 2040.0, 340.0)),
            Some((10.0, 790.0, 0.0, 3950.0)),
            Some((999.0, 1.0, 2599.8, 1800.2)),
            Some((500.0, 400.0, 2560.0, 90.0)),
            Some((0.0, 700.0, 1200.0, 760.0)),
            Some((363.0, 236.0, 1345.2, 574.4)),
            Some((450.0, 350.0, 2042.8572, 528.5714)),
            None,
        ];
        let cases = zoom_anchor_characterization_cases();
        assert_eq!(cases.len(), golden.len());
        for (case_idx, ((zoom, content, offset, viewport, anchor), expected)) in
            cases.into_iter().zip(golden).enumerate()
        {
            let mut view = view_with_layout(zoom, content, viewport);
            view.scene.scroll_offset = offset;
            view.capture_pending_zoom_anchor(anchor, viewport);
            let got = view.scene.pending_zoom_anchor.map(|anchor| {
                (anchor.viewport_local.x, anchor.viewport_local.y, anchor.world_focus.x, anchor.world_focus.y)
            });
            match (got, expected) {
                (None, None) => {}
                (Some(got), Some(expected)) => {
                    let close = |a: f32, b: f32| (a - b).abs() <= 1e-3 * b.abs().max(1.0);
                    assert!(
                        close(got.0, expected.0) && close(got.1, expected.1) && close(got.2, expected.2) && close(got.3, expected.3),
                        "case {case_idx}: {got:?} != {expected:?}"
                    );
                }
                (got, expected) => panic!("case {case_idx}: {got:?} != {expected:?}"),
            }
        }
    }

    #[test]
    fn max_scroll_offset_x_is_monotonic_non_decreasing_in_zoom() {
        // Contract: for a fixed viewport and content, the horizontal scroll range
        // never shrinks as zoom increases.
        let viewport = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 800.0));
        let content_world_width = 1400.0;
        let mut prev = f32::NEG_INFINITY;
        for step in 0..=48 {
            let zoom = 0.2 + (step as f32) * (5.0 - 0.2) / 48.0;
            let view = view_with_layout(zoom, content_world_width, viewport);
            let max_x = view.max_scroll_offset_x_for_viewport(viewport.width());
            assert!(
                max_x + 1e-3 >= prev,
                "max scroll x decreased at zoom {zoom}: {max_x} < {prev}"
            );
            prev = max_x;
        }
    }

    /// Inserts one aside runtime bubble of `class` on page 0 (left side) into `view`.
    fn insert_left_aside_bubble(
        view: &mut CanvasView,
        id: i64,
        class: super::super::BubbleClass,
        hint_show_outside: bool,
    ) {
        view.bubble_runtime.runtime_bubbles.insert(
            id,
            super::super::types::RuntimeBubble {
                id,
                img_idx: 0,
                img_u: 0.2,
                img_v: 0.2,
                side: ms_project::Side::Left,
                bubble_class: class,
                bubble_type: super::super::BubbleType::Aside,
                text: String::new(),
                original_text: String::new(),
                rect_coords: super::super::types::RectCoords {
                    p1: egui::pos2(0.15, 0.15),
                    p2: egui::pos2(0.25, 0.25),
                },
                anchor_y: 0.0,
                max_width_px: 200.0,
                height_px: 80.0,
                line_x: 0.0,
                mounted: true,
                text_areas: Vec::new(),
                image_block_rects: Vec::new(),
                hint_show_outside,
            },
        );
    }

    #[test]
    fn hidden_hint_reserves_no_aside_gutter_outside_the_translation_tab() {
        // Regression: a hint hidden by its per-bubble flag must not be visible in the page LAYOUT
        // either. `canvas_row_width_for_page` widens the page row by one aside gutter per side
        // marked in `page_aside_presence`, so if the presence scan skipped the visibility gate a
        // page whose only aside bubble is a hidden hint would grow an empty gutter and differ from
        // the very same page in a project without hints.
        const IMAGE_WIDTH: f32 = 900.0;

        // Baseline: no bubbles at all -> the row is exactly the page width.
        let mut view = CanvasView::default();
        view.editable = false;
        view.refresh_page_aside_presence();
        let bare_width = view.canvas_row_width_for_page(0, IMAGE_WIDTH);
        assert!(
            (bare_width - IMAGE_WIDTH).abs() <= f32::EPSILON,
            "an empty page must reserve no gutter: {bare_width}"
        );

        // Read-only tab (cleaning/typing) + hidden hint: still no gutter, and no presence entry.
        insert_left_aside_bubble(&mut view, 1, super::super::BubbleClass::Hint, false);
        view.refresh_page_aside_presence();
        assert!(
            view.scene.page_aside_presence.is_empty(),
            "a hidden hint must not mark its page side"
        );
        let hidden_width = view.canvas_row_width_for_page(0, IMAGE_WIDTH);
        assert!(
            (hidden_width - IMAGE_WIDTH).abs() <= f32::EPSILON,
            "a hidden hint must reserve no gutter: {hidden_width}"
        );

        // Translation tab (editable): the same hint is drawn, so its side is reserved.
        view.editable = true;
        view.refresh_page_aside_presence();
        assert_eq!(view.scene.page_aside_presence.get(&0), Some(&[true, false]));
        let editable_width = view.canvas_row_width_for_page(0, IMAGE_WIDTH);
        assert!(
            editable_width > IMAGE_WIDTH,
            "a visible hint must reserve its side: {editable_width}"
        );

        // Read-only tab with the per-bubble flag ON: shown, so the side is reserved again.
        view.editable = false;
        insert_left_aside_bubble(&mut view, 1, super::super::BubbleClass::Hint, true);
        view.refresh_page_aside_presence();
        assert_eq!(view.scene.page_aside_presence.get(&0), Some(&[true, false]));
        let opted_in_width = view.canvas_row_width_for_page(0, IMAGE_WIDTH);
        assert!(
            (opted_in_width - editable_width).abs() <= f32::EPSILON,
            "an opted-in hint must reserve the same gutter as in the translation tab: \
             {opted_in_width} != {editable_width}"
        );

        // Control: an ordinary text bubble is never gated by the hint flag.
        insert_left_aside_bubble(&mut view, 1, super::super::BubbleClass::Text, false);
        view.refresh_page_aside_presence();
        assert_eq!(view.scene.page_aside_presence.get(&0), Some(&[true, false]));
    }

    #[test]
    fn page_world_rect_is_horizontally_centered_in_content_width() {
        // Contract: `reserve_canvas_page_frame` writes a `page_world_rect` whose
        // left/right margins inside `content_world_width` are equal (content-centered
        // world strip). This complements `centered_scroll_keeps_pages_centered`, which
        // pins the screen-space centering.
        let content_world_width = 1400.0_f32;
        for page_width in [1400.0_f32, 900.0, 320.0] {
            let left = ((content_world_width - page_width) * 0.5).max(0.0);
            let world_rect =
                Rect::from_min_size(egui::pos2(left, 50.0), egui::vec2(page_width, 1000.0));
            let right_margin = content_world_width - world_rect.max.x;
            assert!(
                (world_rect.min.x - right_margin).abs() <= f32::EPSILON,
                "page width {page_width} not centered in content width"
            );
        }
    }

    #[test]
    fn view_from_layout_reproduces_every_page_old_image_rect() {
        // Contract for increment 3: the single per-frame transform, derived from the
        // FIRST page's old ad-hoc geometry, reproduces every other page's old
        // `image_rect` within the 0.5px equivalence tolerance. This mirrors
        // `reserve_canvas_page_frame`'s layout math for a multi-page strip.
        //
        // This test pins the "linear strip, no item_spacing" contract: `row_top` is modeled
        // as a purely linear function of `page_world_top` (strip_top + (world_top -
        // first_world_top) * zoom), with NO incidental inter-row gap. That matches the
        // strip layout only because `draw_canvas_scene` zeroes the ambient
        // `item_spacing` before allocating page rows. If a non-zero inter-row gap were
        // reintroduced, the real `row_top` would drift from this linear model by
        // accumulated spacing per page and the transform could no longer reproduce it,
        // so this assertion would fail.
        let viewport_width = 1000.0_f32;
        let content_world_width = 1400.0_f32;
        // Widest page IMAGE of the strip below (the 1400px-wide first page); it drives the
        // page-proportional strip width the same way the runtime scene state does.
        let max_page_world_width = 1400.0_f32;
        for zoom in [0.2_f32, 1.0, 2.5, 5.0] {
            let content_screen_width = content_world_width * zoom;
            let max_page_screen_width = max_page_world_width * zoom;
            // Page sizes in source pixels and their world top offsets down the strip.
            let pages: [(Vec2, f32); 3] = [
                (egui::vec2(1400.0, 1000.0), 17.0),
                (egui::vec2(900.0, 1300.0), 1017.0),
                (egui::vec2(320.0, 480.0), 2317.0),
            ];
            // A fixed scroll-content left/top origin (where `row_rect` is allocated).
            let strip_left = 8.0_f32;
            let strip_top = 17.0_f32 * zoom; // matches edge_margin_world * zoom

            let mut view: Option<ViewTransform> = None;
            for (page_size_px, page_world_top) in pages {
                let image_size = page_size_px * zoom;
                let (_row_w, image_left_offset) = CanvasView::canvas_page_x_layout(
                    viewport_width,
                    content_screen_width,
                    max_page_screen_width,
                    image_size.x,
                );
                // The row top advances with the world top (same accumulation as layout),
                // so `row_rect.top == strip_top - edge_margin_top + page_world_top*zoom`.
                // Using a constant strip origin: row_top = strip_top + (page_world_top -
                // first_world_top) * zoom. Express it directly relative to world.
                let row_top = strip_top + (page_world_top - pages[0].1) * zoom;
                let old_image_rect = Rect::from_min_size(
                    egui::pos2(strip_left + image_left_offset, row_top),
                    image_size,
                );
                let world_rect = Rect::from_min_size(
                    egui::pos2(
                        ((content_world_width - page_size_px.x) * 0.5).max(0.0),
                        page_world_top,
                    ),
                    page_size_px,
                );
                let v = *view.get_or_insert_with(|| {
                    CanvasView::view_from_layout(zoom, world_rect.min, old_image_rect.left_top())
                });
                let derived = v.world_rect_to_screen(world_rect);
                let drift = CanvasView::max_edge_drift(old_image_rect, derived);
                assert!(
                    drift <= CanvasView::IMAGE_RECT_DRIFT_TOLERANCE_PX,
                    "zoom {zoom}: page (size {page_size_px:?}) drift {drift} exceeds tolerance; \
                     old={old_image_rect:?} derived={derived:?}"
                );
            }
        }
    }

    #[test]
    fn reintroduced_inter_row_spacing_breaks_linear_strip_contract() {
        // Negative control for the "linear strip, no item_spacing" contract pinned by
        // `view_from_layout_reproduces_every_page_old_image_rect`. If `draw_canvas_scene`
        // stopped zeroing the ambient `item_spacing`, every page after the first would have
        // its `row_top` shifted down by `item_spacing.y * page_index`, so the single
        // per-frame `ViewTransform` (anchored on the first page) could no longer reproduce
        // the shifted rects. This test simulates that drift and asserts it is detected,
        // proving the contract test is sensitive to a reintroduced inter-row gap rather than
        // passing vacuously.
        let viewport_width = 1000.0_f32;
        let content_world_width = 1400.0_f32;
        // A representative ambient theme spacing (the app theme uses 12.0); any non-zero
        // value reproduces the regression this guards against.
        const SIMULATED_ITEM_SPACING_Y: f32 = 12.0;
        let zoom = 1.0_f32;
        let content_screen_width = content_world_width * zoom;
        // Widest page IMAGE of the strip below.
        let max_page_screen_width = 1400.0_f32 * zoom;
        let pages: [(Vec2, f32); 3] = [
            (egui::vec2(1400.0, 1000.0), 17.0),
            (egui::vec2(900.0, 1300.0), 1017.0),
            (egui::vec2(320.0, 480.0), 2317.0),
        ];
        let strip_left = 8.0_f32;
        let strip_top = 17.0_f32 * zoom;

        let mut view: Option<ViewTransform> = None;
        let mut max_drift = 0.0_f32;
        for (page_index, (page_size_px, page_world_top)) in pages.into_iter().enumerate() {
            let image_size = page_size_px * zoom;
            let (_row_w, image_left_offset) = CanvasView::canvas_page_x_layout(
                viewport_width,
                content_screen_width,
                max_page_screen_width,
                image_size.x,
            );
            // Inject the incidental spacing egui would insert between consecutive rows: it
            // accumulates linearly with the page index (none before the first row).
            let injected_gap = SIMULATED_ITEM_SPACING_Y * page_index as f32;
            let row_top = strip_top + (page_world_top - pages[0].1) * zoom + injected_gap;
            let old_image_rect = Rect::from_min_size(
                egui::pos2(strip_left + image_left_offset, row_top),
                image_size,
            );
            let world_rect = Rect::from_min_size(
                egui::pos2(
                    ((content_world_width - page_size_px.x) * 0.5).max(0.0),
                    page_world_top,
                ),
                page_size_px,
            );
            // Anchor the transform on the first page (gap == 0), exactly as the runtime does.
            let v = *view.get_or_insert_with(|| {
                CanvasView::view_from_layout(zoom, world_rect.min, old_image_rect.left_top())
            });
            let derived = v.world_rect_to_screen(world_rect);
            max_drift = max_drift.max(CanvasView::max_edge_drift(old_image_rect, derived));
        }
        assert!(
            max_drift > CanvasView::IMAGE_RECT_DRIFT_TOLERANCE_PX,
            "a reintroduced {SIMULATED_ITEM_SPACING_Y}px inter-row gap must break the linear \
             strip contract, but max drift was only {max_drift}px"
        );
    }

    #[test]
    fn page_in_view_matches_old_intersection_test() {
        // Contract for increment 4: the transform-based predicate equals the old
        // `image_rect.intersects(clip.expand(256))` test, because `image_rect` is now
        // transform-derived. Exercise pages fully inside, just outside the margin, and
        // far away.
        let view = ViewTransform::new(1.5, DVec2::new(20.0, -10.0));
        let viewport = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 800.0));
        let cases = [
            Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(300.0, 400.0)), // inside
            Rect::from_min_size(egui::pos2(-50.0, -50.0), egui::vec2(80.0, 80.0)),   // near edge
            Rect::from_min_size(egui::pos2(5000.0, 5000.0), egui::vec2(200.0, 200.0)), // far
        ];
        for world_rect in cases {
            let image_rect = view.world_rect_to_screen(world_rect);
            let expected = image_rect.intersects(viewport.expand(PAGE_VISIBILITY_MARGIN_PX));
            let got = CanvasView::page_in_view(&view, world_rect, viewport);
            assert_eq!(
                got, expected,
                "visibility mismatch for {world_rect:?}: got {got}, expected {expected}"
            );
        }
    }

    #[test]
    fn centered_scroll_keeps_pages_centered_across_widths() {
        let viewport_width = 1000.0;
        let content_screen_width = 1400.0;
        // The widest page of the strip; the centering identity below must hold for whatever
        // lateral free space it adds to the row.
        let max_page_screen_width = 1400.0;

        for image_screen_width in [1400.0, 1000.0, 640.0] {
            let (row_width, image_left_offset) = CanvasView::canvas_page_x_layout(
                viewport_width,
                content_screen_width,
                max_page_screen_width,
                image_screen_width,
            );
            let centered_scroll_offset = (row_width - viewport_width).max(0.0) * 0.5;
            let visible_image_left = image_left_offset - centered_scroll_offset;
            let expected_image_left = (viewport_width - image_screen_width) * 0.5;

            assert!(
                (visible_image_left - expected_image_left).abs() <= f32::EPSILON,
                "image width {image_screen_width} should stay centered in the viewport"
            );
        }
    }

    #[test]
    fn bottom_hint_state_defaults_and_seeding_contract() {
        // Contract: the bottom hint starts absent and expanded; `set_bottom_hint` toggles content
        // presence without touching collapsed state, and `set_bottom_hint_collapsed` seeds the
        // persisted collapsed value read back by `bottom_hint_collapsed`.
        use super::super::CanvasBottomHint;
        let viewport = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let mut view = view_with_layout(1.0, 1000.0, viewport);

        assert!(view.bottom_hint.is_none(), "hint content defaults to None");
        assert!(!view.bottom_hint_collapsed(), "default state is expanded");

        view.set_bottom_hint(Some(CanvasBottomHint {
            rows: vec![CanvasHintRow::new("Save", "Ctrl+S")],
        }));
        assert!(view.bottom_hint.is_some(), "content is stored");
        assert!(
            !view.bottom_hint_collapsed(),
            "set_bottom_hint must not change collapsed state"
        );

        view.set_bottom_hint_collapsed(true);
        assert!(view.bottom_hint_collapsed(), "collapsed state is seeded");

        view.set_bottom_hint(None);
        assert!(view.bottom_hint.is_none(), "None hides the hint content");
        assert!(
            view.bottom_hint_collapsed(),
            "hiding content leaves collapsed state untouched"
        );
    }

    #[test]
    fn bottom_hint_row_builder_controls_help_presence() {
        // Contract: `CanvasHintRow::new` never attaches help, and `with_help` is the only way to
        // attach it. Labels and keys pass through unchanged.
        let plain = CanvasHintRow::new("Rotate", "Ctrl+Wheel");
        assert_eq!(plain.label, "Rotate");
        assert_eq!(plain.keys, "Ctrl+Wheel");
        assert!(plain.help.is_none(), "a fresh row carries no help");

        let helped = CanvasHintRow::new("Rotate", "Ctrl+Wheel")
            .with_help(CanvasHintHelp::Text("Rotates the selection".to_string()));
        assert_eq!(helped.label, "Rotate", "with_help must not touch the label");
        assert_eq!(helped.keys, "Ctrl+Wheel", "with_help must not touch the keys");
        assert!(
            matches!(helped.help, Some(CanvasHintHelp::Text(ref text)) if text == "Rotates the selection"),
            "with_help stores the payload verbatim"
        );
    }

    #[test]
    fn bottom_hint_grid_columns_follow_help_presence() {
        // Contract: the help column exists only when a row can fill it, so the help-free grid
        // (which the shortcuts chip also renders) keeps its exact two-column layout.
        assert_eq!(
            CanvasView::hint_grid_columns(&[]),
            2,
            "an empty row set needs no help column"
        );
        assert_eq!(
            CanvasView::hint_grid_columns(&[
                CanvasHintRow::new("Zoom", "Ctrl+Wheel"),
                CanvasHintRow::new("Pan", "Space+Drag"),
            ]),
            2,
            "rows without help stay two-column"
        );
        assert_eq!(
            CanvasView::hint_grid_columns(&[
                CanvasHintRow::new("Zoom", "Ctrl+Wheel"),
                CanvasHintRow::new("Pan", "Space+Drag")
                    .with_help(CanvasHintHelp::Text("Hold space".to_string())),
            ]),
            3,
            "a single helped row switches the whole grid to three columns"
        );
    }

    #[test]
    fn compensated_scroll_x_keeps_offset_from_center() {
        let viewport = 1000.0;
        // Unchanged strip width: the offset is unchanged.
        assert!((CanvasView::compensated_scroll_x(1800.0, 1800.0, viewport, 250.0) - 250.0).abs() <= 1e-4);
        // Growing strip (max 800 -> 1400): shift by half the range change, 300.
        assert!((CanvasView::compensated_scroll_x(1800.0, 2400.0, viewport, 250.0) - 550.0).abs() <= 1e-4);
        // Shrinking strip (max 1400 -> 800) keeps the offset from center when it stays in range...
        assert!((CanvasView::compensated_scroll_x(2400.0, 1800.0, viewport, 700.0) - 400.0).abs() <= 1e-4);
        // ...and clamps at both ends when the view looked into the vanished part of the range.
        assert!((CanvasView::compensated_scroll_x(2400.0, 1800.0, viewport, 1400.0)
            - 800.0).abs() <= 1e-4);
        assert!(CanvasView::compensated_scroll_x(2400.0, 1800.0, viewport, 0.0).abs() <= 1e-4);
        // A strip that fits the viewport (max 0) has exactly one valid offset.
        assert!(CanvasView::compensated_scroll_x(1800.0, 900.0, viewport, 400.0).abs() <= 1e-4);
        // From a fitting strip at offset 0 (centered by inset) to a scrollable one: centered.
        assert!((CanvasView::compensated_scroll_x(1000.0, 1600.0, viewport, 0.0) - 300.0).abs() <= 1e-4);
    }

    #[test]
    fn first_aside_bubble_keeps_page_screen_x_after_compensation() {
        // Worked example: page 800 world px, zoom 1, viewport 1600, default gutters
        // (side_space 1160 per side with two aside columns). Without any aside bubble the strip
        // is max(1600, 800, 2.8 * 800) = 2240 and the centered page sits at screen x 400. The
        // chapter's first aside bubble widens the content row to 3120; the compensated offset
        // must keep the page at screen x 400.
        let viewport = 1600.0;
        let page_width = 800.0;
        let mut view = CanvasView::default();
        view.state.zoom = 1.0;
        view.state.show_bubbles = true;
        view.state.side_margin = 20.0;
        view.state.bubble_min_width = 500.0;
        view.state.bubble_max_width = 550.0;
        view.state.scale_bubbles = true;
        view.state.aside_second_column = true;
        view.state.aside_scale_pct = 100;
        let page_screen_x = |view: &CanvasView, scroll_x: f32| {
            let content = view.canvas_row_width_for_page(0, page_width);
            let (_, image_offset_x) =
                CanvasView::canvas_page_x_layout(viewport, content, page_width, page_width);
            image_offset_x - scroll_x
        };
        let strip = |view: &CanvasView| {
            CanvasView::canvas_row_screen_width_for_content(
                viewport,
                view.canvas_row_width_for_page(0, page_width),
                page_width,
            )
        };

        let old_strip = strip(&view);
        assert!((old_strip - 2240.0).abs() <= 1e-3, "old strip {old_strip}");
        let centered_x = (old_strip - viewport) * 0.5;
        assert!((page_screen_x(&view, centered_x) - 400.0).abs() <= 1e-3);

        view.scene.page_aside_presence.insert(0, [false, true]);
        let new_strip = strip(&view);
        assert!((new_strip - 3120.0).abs() <= 1e-3, "new strip {new_strip}");
        // Uncompensated, egui keeps the absolute offset and the page jumps by half the change.
        assert!((page_screen_x(&view, centered_x) - 840.0).abs() <= 1e-3);
        let compensated_x =
            CanvasView::compensated_scroll_x(old_strip, new_strip, viewport, centered_x);
        assert!((page_screen_x(&view, compensated_x) - 400.0).abs() <= 1e-3);

        // Deleting the last aside bubble again restores the original offset exactly.
        view.scene.page_aside_presence.clear();
        let back_x = CanvasView::compensated_scroll_x(new_strip, old_strip, viewport, compensated_x);
        assert!((back_x - centered_x).abs() <= 1e-3);
        assert!((page_screen_x(&view, back_x) - 400.0).abs() <= 1e-3);
    }

    #[test]
    fn strip_width_compensation_only_fires_on_a_pure_latched_strip_change() {
        let viewport = Rect::from_min_size(Pos2::ZERO, egui::vec2(1600.0, 900.0));
        let mut view = view_with_layout(1.0, 800.0, viewport);
        view.scene.scroll_offset = egui::vec2(320.0, 77.0);
        let previous = StripLayoutStamp {
            strip_screen_width: 2240.0,
            zoom: 1.0,
            viewport_width: 1600.0,
        };
        let current = StripLayoutStamp {
            strip_screen_width: 3120.0,
            ..previous
        };

        // Live centering owns the offset.
        view.scene.horizontal_centering = HorizontalCenteringState::Live {
            last_requested_x: Some(320.0),
        };
        assert_eq!(view.strip_width_compensation_offset(Some(previous), current), None);

        view.latch_horizontal_centering();
        assert_eq!(
            view.strip_width_compensation_offset(Some(previous), current),
            Some(egui::vec2(760.0, 77.0))
        );
        // No previous pass, unchanged strip, changed zoom or viewport: nothing to compensate.
        assert_eq!(view.strip_width_compensation_offset(None, current), None);
        assert_eq!(view.strip_width_compensation_offset(Some(current), current), None);
        let zoomed = StripLayoutStamp { zoom: 1.5, ..current };
        assert_eq!(view.strip_width_compensation_offset(Some(previous), zoomed), None);
        let resized = StripLayoutStamp {
            viewport_width: 1400.0,
            ..current
        };
        assert_eq!(view.strip_width_compensation_offset(Some(previous), resized), None);
        // A pending page focus installs its own offset.
        view.scene.pending_focus = Some(PendingPageFocus {
            page_idx: 0,
            center_px: None,
        });
        assert_eq!(view.strip_width_compensation_offset(Some(previous), current), None);
    }

    /// How a wheel test frame treats the canvas-like `ScrollArea`.
    #[derive(Debug, Clone, Copy)]
    struct WheelCase {
        /// Raise an interactable full-screen area on the canvas capture layer, as
        /// `CanvasView::draw_capture_area` does while a canvas-wide gesture is armed.
        raise_capture: bool,
        /// `Some(wheel_allowed)`: call `forward_wheel_hidden_by_capture_layer` after `show`.
        forward: Option<bool>,
        modifiers: egui::Modifiers,
    }

    /// Runs headless egui frames with the pointer over a large `ScrollArea::both()` and one wheel
    /// notch (`notch` lines) on frame 2, then returns the final scroll offset. egui smooths a line
    /// wheel over several frames, so the run lasts until the smoothing has drained.
    fn wheel_scroll_offset(case: WheelCase, notch: Vec2) -> Vec2 {
        let ctx = egui::Context::default();
        let capture_layer = input::capture_layer_for("scene_wheel_test");
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 600.0));
        let pointer = egui::pos2(400.0, 300.0);
        let mut offset = Vec2::ZERO;
        for frame in 0..60_u32 {
            let mut events = vec![egui::Event::PointerMoved(pointer)];
            if frame == 2 {
                events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: notch,
                    phase: egui::TouchPhase::Move,
                    modifiers: case.modifiers,
                });
            }
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(f64::from(frame) / 60.0),
                events,
                ..Default::default()
            };
            ctx.run_ui(raw, |ui| {
                if case.raise_capture {
                    egui::Area::new(capture_layer.id)
                        .order(capture_layer.order)
                        .fixed_pos(screen.min)
                        .constrain(false)
                        .movable(false)
                        .interactable(true)
                        .show(ui.ctx(), |ui| {
                            ui.set_min_size(screen.size());
                            ui.interact(screen, capture_layer.id.with("sense"), Sense::click_and_drag());
                        });
                }
                let mut output = egui::ScrollArea::both()
                    .id_salt("scene_wheel_test")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.allocate_space(egui::vec2(4000.0, 4000.0));
                    });
                if let Some(wheel_allowed) = case.forward {
                    forward_wheel_hidden_by_capture_layer(ui, &mut output, capture_layer, wheel_allowed);
                }
                offset = output.state.offset;
            })
            .drop_without_applying_deltas();
        }
        offset
    }

    const NOTCH_DOWN: Vec2 = Vec2::new(0.0, -1.0);

    #[test]
    fn capture_layer_hides_the_wheel_from_the_scroll_area() {
        // The defect this forwarding exists for: egui alone drops the wheel under the area.
        let hidden = WheelCase { raise_capture: true, forward: None, modifiers: egui::Modifiers::NONE };
        assert_eq!(wheel_scroll_offset(hidden, NOTCH_DOWN), Vec2::ZERO);
    }

    #[test]
    fn forwarded_wheel_matches_egui_native_scroll() {
        let native = WheelCase { raise_capture: false, forward: None, modifiers: egui::Modifiers::NONE };
        let forwarded = WheelCase { raise_capture: true, forward: Some(true), modifiers: egui::Modifiers::NONE };
        let native_offset = wheel_scroll_offset(native, NOTCH_DOWN);
        assert!(native_offset.y > 0.0, "egui scrolls a bare ScrollArea: {native_offset:?}");
        assert_eq!(wheel_scroll_offset(forwarded, NOTCH_DOWN), native_offset);
    }

    #[test]
    fn forwarded_shift_wheel_scrolls_horizontally_like_egui() {
        let native = WheelCase { raise_capture: false, forward: None, modifiers: egui::Modifiers::SHIFT };
        let forwarded = WheelCase { raise_capture: true, forward: Some(true), modifiers: egui::Modifiers::SHIFT };
        let native_offset = wheel_scroll_offset(native, NOTCH_DOWN);
        assert!(native_offset.x > 0.0 && native_offset.y == 0.0, "egui folds Shift+wheel into X: {native_offset:?}");
        assert_eq!(wheel_scroll_offset(forwarded, NOTCH_DOWN), native_offset);
    }

    #[test]
    fn suppressed_wheel_is_not_forwarded() {
        // `wheel_allowed == false`: a claim locks the view, the zoom modifier is held or a zoom
        // drag runs (`CanvasFrameParams::suppress_wheel_scroll`).
        let locked = WheelCase { raise_capture: true, forward: Some(false), modifiers: egui::Modifiers::NONE };
        assert_eq!(wheel_scroll_offset(locked, NOTCH_DOWN), Vec2::ZERO);
    }

    #[test]
    fn zoom_modifier_wheel_never_scrolls_when_forwarded() {
        // egui turns a Command/Ctrl wheel into zoom, so no scroll delta is left to forward.
        let zoom = WheelCase { raise_capture: true, forward: Some(true), modifiers: egui::Modifiers::COMMAND };
        assert_eq!(wheel_scroll_offset(zoom, NOTCH_DOWN), Vec2::ZERO);
    }

    #[test]
    fn forwarding_is_inert_without_the_capture_layer() {
        let native = WheelCase { raise_capture: false, forward: None, modifiers: egui::Modifiers::NONE };
        let forwarding = WheelCase { raise_capture: false, forward: Some(true), modifiers: egui::Modifiers::NONE };
        assert_eq!(wheel_scroll_offset(forwarding, NOTCH_DOWN), wheel_scroll_offset(native, NOTCH_DOWN));
    }
}
