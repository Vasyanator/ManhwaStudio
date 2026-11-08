/*
File: tab/transform_layer/editor.rs

Purpose:
The canvas side of transformation layers, per drawn page, in two passes around the layer pass
(`draw_page_overlays`). A layer has two editable things: its GRID (the four page-px corners of the
perspective; dragged inside its outline it moves whole) and its SOURCE (the flat, real-size shape the
grid maps; drawn only for the selected layer, at its own cosmetic display position). The page
OUTLINE (clip and hit test) is derived from the two and never edited.
- `transform_layer_page_input` (BEFORE the layers, so every layer widget lies above it): one page
  widget for the empty-page menu («Создать текст» / «Создать слой трансформации») and, in the edit
  mode, the layers' bodies (select, menu, grid drag), the selected source's body (drag = display
  only) and a double-click on a source edge (adds a vertex);
- `transform_layer_page_overlay` (AFTER the layers, edit mode only): the outlines, and for the
  selected layer the grid lines with their corner handles (when the grid is shown) and the source
  with its vertex and box-corner handles (when the source is shown; a vertex's menu removes it,
  never below three; a box corner scales the source, the opposite corner fixed).
Every drag edits a working copy rebuilt from its base each frame (`drag_working`), keeps the last
VALID copy, previews the bound layers live, and settles ONCE on release through
`write_surface_edit` (grid -> `set_surface_quad`, source shape / size -> `set_surface_source`,
source position -> `set_surface_source_display`), driven by `drive_transform_layer_drag_settle`.

Input: every gesture is a declared `ms-input` action resolved with `InputFrame::gesture_for`
(`tab/input.rs`: `typing.transform_layer.*`, `typing.page.menu`). The page widget lies OVER the
canvas' page row, so egui gives it every click of the page (egui picks a press's click target from
the previous frame's widgets, so a widget cannot step aside for one button only): it also resolves
the canvas' own `canvas.page.click` and hands that click back to the tab, which runs the one
deselect decision (`CanvasHooks::on_page_click`) after the layer pass. Hit-testing glue (a documented
raw read): its `Sense` adds drags only while the pointer's last position is over a transformation
layer or the selected source in the edit mode.
*/

use super::create::SurfaceWrite;
use super::*;
use ms_input::ActionId;
use ms_input::touch::context_menu_popup;
use ms_models::layer_model::surface::geometry::{point_in_polygon, polygon_bounds};
use ms_models::layer_model::surface::source;

/// Radius of a handle, screen points.
const HANDLE_RADIUS_PX: f32 = 6.0;
/// Distance from a source edge (screen points) within which a double-click adds a vertex.
const EDGE_HIT_PX: f32 = 6.0;
/// Flat-space grid lines drawn per side for the selected layer (the perspective made visible).
const GRID_DIVISIONS: usize = 4;
/// Points per drawn grid line (a projected straight line is straight: its two ends suffice).
const GRID_LINE_POINTS: usize = 2;
/// Smallest source box side (flat units) a resize may produce.
const MIN_SOURCE_SIDE: f32 = 1.0;

/// What the page widget's popup shows (set on the frame that opened it).
#[derive(Debug, Clone, PartialEq)]
pub(super) enum PageMenuTarget {
    /// The empty-page menu, opened at this page point.
    Page([f32; 2]),
    /// The menu of transformation layer `uid`.
    Surface(String),
}

/// One handle of the selected transformation layer (`handle_widget`).
#[derive(Debug, Clone, Copy)]
struct HandleSpec<'a> {
    uid: &'a str,
    kind: SurfaceDragKind,
    /// Page px.
    point: [f32; 2],
    /// Vertices of the source (a vertex is removable above three).
    vertex_count: usize,
}

/// Screen position of page point `p` (unclamped: handles may sit outside the page).
fn scene_of(view: PageView, p: [f32; 2]) -> Pos2 {
    Pos2::new(view.image_rect.left() + p[0] * view.zoom, view.image_rect.top() + p[1] * view.zoom)
}

/// The index (into `surfaces`) of the topmost transformation layer whose derived outline contains
/// `point`.
#[must_use]
pub(super) fn topmost_surface_at(surfaces: &[ProjectedSurface], point: [f32; 2]) -> Option<usize> {
    surfaces
        .iter()
        .enumerate()
        .filter(|(_, surface)| point_in_polygon(point, &surface.outline_px))
        .max_by_key(|(_, surface)| surface.z)
        .map(|(idx, _)| idx)
}

/// The polygon edge nearest to `point` within `max_distance`: `(edge index, the point projected onto
/// it)`; edge `i` runs from vertex `i` to vertex `i + 1` (closing edge last).
#[must_use]
pub(super) fn nearest_edge(polygon: &[[f32; 2]], point: [f32; 2], max_distance: f32) -> Option<(usize, [f32; 2])> {
    let n = polygon.len();
    if n < 2 {
        return None;
    }
    let mut best: Option<(usize, [f32; 2], f32)> = None;
    for i in 0..n {
        let (a, b) = (polygon[i], polygon[(i + 1) % n]);
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let len_sq = dx * dx + dy * dy;
        let t = if len_sq > 0.0 { (((point[0] - a[0]) * dx + (point[1] - a[1]) * dy) / len_sq).clamp(0.0, 1.0) } else { 0.0 };
        let on = [a[0] + dx * t, a[1] + dy * t];
        let distance = (point[0] - on[0]).hypot(point[1] - on[1]);
        if distance <= max_distance && best.is_none_or(|(_, _, d)| distance < d) {
            best = Some((i, on, distance));
        }
    }
    best.map(|(edge, on, _)| (edge, on))
}

/// `polygon` with `point` inserted on edge `edge` (after vertex `edge`).
#[must_use]
pub(super) fn insert_vertex(polygon: &[[f32; 2]], edge: usize, point: [f32; 2]) -> Vec<[f32; 2]> {
    let mut out = polygon.to_vec();
    out.insert((edge + 1).min(out.len()), point);
    out
}

/// `polygon` without vertex `idx`; `None` when that would leave fewer than three vertices.
#[must_use]
pub(super) fn remove_vertex(polygon: &[[f32; 2]], idx: usize) -> Option<Vec<[f32; 2]>> {
    if polygon.len() <= 3 || idx >= polygon.len() {
        return None;
    }
    let mut out = polygon.to_vec();
    out.remove(idx);
    Some(out)
}

/// The source points drawn on the page: flat points offset by the display position (one flat unit
/// is drawn as one page px).
#[must_use]
pub(super) fn source_on_page(points: &[[f32; 2]], display_px: [f32; 2]) -> Vec<[f32; 2]> {
    points.iter().map(|p| [p[0] + display_px[0], p[1] + display_px[1]]).collect()
}

/// The four corners of a polygon's bounding box, clockwise from the top-left (`None` when empty).
#[must_use]
pub(super) fn box_corners(points: &[[f32; 2]]) -> Option<[[f32; 2]; 4]> {
    let (min, max) = polygon_bounds(points)?;
    Some([[min[0], min[1]], [max[0], min[1]], [max[0], max[1]], [min[0], max[1]]])
}

/// A drag's working copy: `(grid quad, source points, display position)`.
pub(super) type WorkingCopy = ([[f32; 2]; 4], Vec<[f32; 2]>, [f32; 2]);

/// The working copy a drag of `kind` gives: the base moved by the total pointer delta (page px; a
/// flat unit is drawn as a page px, so source edits use the same delta). Returns `(grid quad, source
/// points relative to the base display position, display position)`; `None` for a source resize that
/// would flip or collapse the box. Not validated otherwise.
#[must_use]
pub(super) fn drag_working(kind: SurfaceDragKind, base_quad: &[[f32; 2]; 4], base_source: &[[f32; 2]], base_display: [f32; 2], press: [f32; 2], pointer: [f32; 2]) -> Option<WorkingCopy> {
    let [dx, dy] = [pointer[0] - press[0], pointer[1] - press[1]];
    let shift = |p: [f32; 2]| [p[0] + dx, p[1] + dy];
    let mut quad = *base_quad;
    let mut points = base_source.to_vec();
    let mut display = base_display;
    match kind {
        SurfaceDragKind::GridCorner(i) => {
            if let Some(corner) = quad.get_mut(i) {
                *corner = shift(*corner);
            }
        }
        SurfaceDragKind::Grid => quad = quad.map(shift),
        SurfaceDragKind::SourceBody => display = shift(display),
        SurfaceDragKind::SourceVertex(i) => {
            if let Some(vertex) = points.get_mut(i) {
                *vertex = shift(*vertex);
            }
        }
        SurfaceDragKind::SourceCorner(i) => {
            let corners = box_corners(base_source)?;
            let (corner, anchor) = (*corners.get(i)?, corners[(i + 2) % 4]);
            let moved = shift(corner);
            // Per-axis scale about the opposite corner; a flip or a collapse is refused.
            let factor = |axis: usize| (moved[axis] - anchor[axis]) / (corner[axis] - anchor[axis]);
            let (sx, sy) = (factor(0), factor(1));
            let size = source::source_size(base_source);
            if !(sx.is_finite() && sy.is_finite()) || sx * size[0] < MIN_SOURCE_SIDE || sy * size[1] < MIN_SOURCE_SIDE {
                return None;
            }
            for p in &mut points {
                *p = [anchor[0] + (p[0] - anchor[0]) * sx, anchor[1] + (p[1] - anchor[1]) * sy];
            }
        }
    }
    Some((quad, points, display))
}

/// The active body a working copy would make (the doc's own validity rule: a simple source, a
/// convex grid, a valid derived outline), with its homography; `None` when unusable.
#[must_use]
pub(super) fn working_body(quad: [[f32; 2]; 4], points: &[[f32; 2]], display: [f32; 2]) -> Option<(Vec<[f32; 2]>, Homography, [f32; 2])> {
    let (normalized, _, size) = source::normalize(points).ok()?;
    let (body, homography) = source::active_body(quad, SurfaceSourceRec { points: normalized, display_px: display }, SurfaceTransformKind::Raster).ok()?;
    Some((body.outline_px, homography, size))
}

/// The handles the selected layer shows, with their page points: the four grid corners while the
/// grid is shown, the source vertices and its four box corners while the source is shown. The page
/// outline has no handle (it is derived); it is drawn whatever the two views say.
#[must_use]
pub(super) fn handle_kinds(quad: &[[f32; 2]; 4], source_page: &[[f32; 2]], grid_visible: bool, source_visible: bool) -> Vec<(SurfaceDragKind, [f32; 2])> {
    let mut handles: Vec<(SurfaceDragKind, [f32; 2])> = Vec::new();
    if grid_visible {
        handles.extend(quad.iter().enumerate().map(|(corner, point)| (SurfaceDragKind::GridCorner(corner), *point)));
    }
    if source_visible {
        handles.extend(source_page.iter().enumerate().map(|(vertex, point)| (SurfaceDragKind::SourceVertex(vertex), *point)));
        if let Some(corners) = box_corners(source_page) {
            handles.extend(corners.iter().enumerate().map(|(corner, point)| (SurfaceDragKind::SourceCorner(corner), *point)));
        }
    }
    handles
}

impl TypingTextOverlayLayer {
    /// The page widget of `view` (see the file header): page menu and, in the edit mode, the bodies
    /// of the transformation layers, the selected source and its edges. Runs BEFORE the layer pass.
    /// Returns the position of a `canvas.page.click` it took from the canvas row (the caller runs the
    /// page-click deselect).
    #[must_use]
    pub(in crate::tab) fn transform_layer_page_input(&mut self, ui: &mut egui::Ui, view: PageView, input: &InputFrame) -> Option<Pos2> {
        let page_idx = view.page_idx;
        let mode = self.transform_layers.mode_open();
        // Hit-test glue: the widget's sense is decided before egui's hit test can be asked.
        let pointer_page = ui.ctx().pointer_latest_pos().map(|pos| view.page_px_from_scene(pos)).filter(|_| mode);
        let surfaces = self.transform_layers.page_surfaces(page_idx);
        let hit = pointer_page.and_then(|point| topmost_surface_at(surfaces, point)).map(|idx| surfaces[idx].uid.clone());
        // The selected layer's drawn source (only while it is shown).
        let selected_source = self
            .transform_layers
            .selected()
            .filter(|(page, _)| *page == page_idx && self.transform_layers.source_visible())
            .and_then(|(page, uid)| self.transform_layers.surface(page, uid))
            .and_then(|surface| surface.editable().map(|(_, src)| (surface.uid.clone(), src.clone())));
        let source_hit = selected_source.as_ref().zip(pointer_page).is_some_and(|((_, src), point)| point_in_polygon(point, &source_on_page(&src.points, src.display_px)));
        let edge_hit = selected_source.as_ref().zip(pointer_page).and_then(|((uid, src), point)| {
            nearest_edge(&source_on_page(&src.points, src.display_px), point, EDGE_HIT_PX / view.zoom.max(f32::EPSILON)).map(|(edge, on)| (uid.clone(), edge, on))
        });
        let page_drag = self
            .transform_layers
            .drag
            .as_ref()
            .is_some_and(|drag| drag.page_idx == page_idx && matches!(drag.kind, SurfaceDragKind::Grid | SurfaceDragKind::SourceBody));
        let sense = if mode && (hit.is_some() || source_hit || edge_hit.is_some() || page_drag) { Sense::click_and_drag() } else { Sense::click() };
        let response = ui.interact(view.image_rect, Id::new(("typing.transform_layer.page", page_idx)), sense);
        let candidates = [
            (input::TARGET_TRANSFORM_EDGE, edge_hit.is_some()),
            (input::TARGET_TRANSFORM_SOURCE, source_hit || page_drag),
            (input::TARGET_TRANSFORM_BODY, hit.is_some() || page_drag),
            (input::TARGET_PAGE, true),
            // The canvas row's own target: its `canvas.page.click` is handed back to the tab.
            (canvas::input::TARGET_PAGE, true),
        ];
        let gesture = input.gesture_for(&response, &candidates);
        let press_page = response.interact_pointer_pos().map(|pos| view.page_px_from_scene(pos));
        let mut menu_opened = false;
        let mut page_click = None;
        if let Some(gesture) = &gesture {
            let is = |action: ActionId, phase: HitPhase| gesture.action == action && gesture.phase == phase;
            // The actions are distinct, so a branch whose target is missing falls through to none.
            if is(input::TRANSFORM_LAYER_ADD_VERTEX, HitPhase::DoubleClicked)
                && let (Some((uid, edge, on)), Some((_, src))) = (&edge_hit, &selected_source)
            {
                let flat = [on[0] - src.display_px[0], on[1] - src.display_px[1]];
                ms_log::trace_log!(cat::TYPING, "transform_layer add_vertex page={} uid={} edge={}", page_idx, uid, edge);
                let uid = uid.clone();
                self.write_surface_edit(page_idx, &uid, SurfaceWrite::Source(insert_vertex(&src.points, *edge, flat)));
            } else if is(input::TRANSFORM_LAYER_MOVE_SOURCE, HitPhase::DragStarted)
                && let (Some((uid, _)), Some(press)) = (&selected_source, press_page)
            {
                let uid = uid.clone();
                self.begin_layer_gesture(gesture.button);
                self.begin_surface_drag(page_idx, &uid, SurfaceDragKind::SourceBody, press);
            } else if is(input::TRANSFORM_LAYER_SELECT, HitPhase::Clicked)
                && let Some(uid) = &hit
            {
                self.select_transform_layer(page_idx, uid);
            } else if is(input::TRANSFORM_LAYER_MOVE, HitPhase::DragStarted)
                && let (Some(uid), Some(press)) = (&hit, press_page)
            {
                self.select_transform_layer(page_idx, uid);
                // A hidden grid is not edited: the drag only selected the layer.
                if self.transform_layers.grid_visible() {
                    self.begin_layer_gesture(gesture.button);
                    self.begin_surface_drag(page_idx, uid, SurfaceDragKind::Grid, press);
                }
            } else if is(input::TRANSFORM_LAYER_MENU, HitPhase::Clicked)
                && let Some(uid) = &hit
            {
                self.select_transform_layer(page_idx, uid);
                self.transform_layers.page_menu = Some((page_idx, PageMenuTarget::Surface(uid.clone())));
                menu_opened = true;
            } else if is(input::PAGE_MENU, HitPhase::Clicked)
                && let Some(point) = press_page
            {
                self.transform_layers.page_menu = Some((page_idx, PageMenuTarget::Page(point)));
                menu_opened = true;
            } else if is(canvas::input::PAGE_CLICK, HitPhase::Clicked) {
                page_click = response.interact_pointer_pos();
            }
        }
        if page_drag
            && response.dragged()
            && let Some(pointer) = response.interact_pointer_pos()
        {
            self.update_surface_drag(view.page_px_from_scene(pointer));
        }
        self.show_page_menu(&response, page_idx, menu_opened);
        page_click
    }

    /// The popup of the page widget: the empty-page menu or a transformation layer's menu, whichever
    /// the opening click chose. A secondary click no binding owns skips it for the frame.
    fn show_page_menu(&mut self, response: &egui::Response, page_idx: usize, opened_by_binding: bool) {
        if response.secondary_clicked() && !opened_by_binding {
            return;
        }
        let Some(target) = self.transform_layers.page_menu.as_ref().filter(|(page, _)| *page == page_idx).map(|(_, target)| target.clone()) else {
            return;
        };
        let anchor = (opened_by_binding && !response.secondary_clicked()).then(|| response.interact_pointer_pos()).flatten();
        context_menu_popup(response, anchor).show(|menu_ui| match &target {
            PageMenuTarget::Page(point) => {
                if menu_ui.button(t!("typing.page_menu.create_text")).clicked() {
                    self.transform_layers.pending_create_text_at = Some((page_idx, *point));
                    menu_ui.close();
                }
                if menu_ui.button(t!("typing.page_menu.create_transform_layer")).clicked() {
                    self.create_transform_layer_at(page_idx, *point);
                    menu_ui.close();
                }
            }
            PageMenuTarget::Surface(uid) => {
                if menu_ui.button(t!("typing.transform_layer.delete_button")).clicked() {
                    self.remove_transform_layer(page_idx, uid);
                    menu_ui.close();
                }
            }
        });
    }

    /// Selects transformation layer `uid` of `page_idx`; the layer selection ends (one selection at a
    /// time).
    pub(super) fn select_transform_layer(&mut self, page_idx: usize, uid: &str) {
        self.clear_selection();
        self.transform_layers.select(Some((page_idx, uid.to_owned())));
    }

    /// Edit mode, after the layer pass: the derived outlines of the page's transformation layers
    /// (always, the selected one highlighted), and for the selected one its grid and source with
    /// their handles, each only while shown.
    pub(in crate::tab) fn transform_layer_page_overlay(&mut self, ui: &mut egui::Ui, view: PageView, input: &InputFrame) {
        if !self.transform_layers.mode_open() {
            return;
        }
        let page_idx = view.page_idx;
        let selected_uid = self.transform_layers.selected().filter(|(page, _)| *page == page_idx).map(|(_, uid)| uid.to_owned());
        let drag = self.transform_layers.drag.clone().filter(|drag| drag.page_idx == page_idx);
        let surfaces: Vec<ProjectedSurface> = self.transform_layers.page_surfaces(page_idx).to_vec();
        let painter = ui.painter().clone();
        for surface in &surfaces {
            let selected = selected_uid.as_deref() == Some(surface.uid.as_str());
            let working = drag.as_ref().filter(|drag| drag.uid == surface.uid).and_then(|drag| working_body(drag.quad, &drag.source, drag.display));
            let outline = working.as_ref().map_or_else(|| surface.outline_px.clone(), |(outline, _, _)| outline.clone());
            draw_outline(&painter, view, &outline, surface.homography.is_some(), selected);
        }
        let Some(surface) = selected_uid.as_deref().and_then(|uid| surfaces.iter().find(|surface| surface.uid == uid)) else {
            return;
        };
        let Some((doc_quad, doc_source)) = surface.editable() else {
            // An inert layer cannot be edited: its outline only.
            return;
        };
        let (quad, flat_points, display) = match drag.as_ref().filter(|drag| drag.uid == surface.uid) {
            Some(drag) => (drag.quad, drag.source.clone(), drag.display),
            None => (doc_quad, doc_source.points.clone(), doc_source.display_px),
        };
        let source_page = source_on_page(&flat_points, display);
        let grid_visible = self.transform_layers.grid_visible();
        let source_visible = self.transform_layers.source_visible();
        if grid_visible && let Some((_, homography, _)) = working_body(quad, &flat_points, display) {
            draw_flat_grid(&painter, view, &homography);
        }
        if source_visible {
            draw_source(&painter, view, &source_page);
        }
        let vertex_count = flat_points.len();
        for (kind, point) in handle_kinds(&quad, &source_page, grid_visible, source_visible) {
            self.handle_widget(ui, view, input, HandleSpec { uid: &surface.uid, kind, point, vertex_count });
        }
    }

    /// One handle: draws it, starts / drives its drag, and (source vertices) its menu.
    fn handle_widget(&mut self, ui: &mut egui::Ui, view: PageView, input: &InputFrame, handle: HandleSpec<'_>) {
        let HandleSpec { uid, kind, point, vertex_count } = handle;
        let page_idx = view.page_idx;
        let centre = scene_of(view, point);
        let rect = Rect::from_center_size(centre, Vec2::splat(HANDLE_RADIUS_PX * 2.0));
        let tag = match kind {
            SurfaceDragKind::GridCorner(i) => ("grid_corner", i),
            SurfaceDragKind::SourceVertex(i) => ("source_vertex", i),
            SurfaceDragKind::SourceCorner(i) => ("source_corner", i),
            SurfaceDragKind::Grid => ("grid", 0),
            SurfaceDragKind::SourceBody => ("source", 0),
        };
        let response = ui.interact(rect, Id::new(("typing.transform_layer.handle", page_idx, uid, tag.0, tag.1)), Sense::click_and_drag());
        let painter = ui.painter();
        match kind {
            SurfaceDragKind::GridCorner(_) => {
                painter.rect_filled(rect.shrink(1.0), 1.0, ms_theme::canvas::CROP_FRAME);
                painter.rect_stroke(rect.shrink(1.0), 1.0, Stroke::new(1.0, ms_theme::canvas::CROP_HANDLE_STROKE), egui::StrokeKind::Inside);
            }
            SurfaceDragKind::SourceCorner(_) => {
                let square = rect.shrink(2.0);
                painter.rect_filled(square, 0.0, Color32::WHITE);
                painter.rect_stroke(square, 0.0, Stroke::new(1.5, ms_theme::canvas::SELECTION), egui::StrokeKind::Inside);
            }
            SurfaceDragKind::SourceVertex(_) | SurfaceDragKind::Grid | SurfaceDragKind::SourceBody => {
                let fill = if response.hovered() { ms_theme::canvas::SELECTION_HOVER } else { Color32::WHITE };
                painter.circle_filled(centre, HANDLE_RADIUS_PX * 0.8, fill);
                painter.circle_stroke(centre, HANDLE_RADIUS_PX * 0.8, Stroke::new(1.5, ms_theme::canvas::SELECTION));
            }
        }
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }
        let gesture = input.gesture_for(&response, &[(input::TARGET_TRANSFORM_HANDLE, true)]);
        let mut menu_opened = false;
        if let Some(gesture) = &gesture {
            if gesture.action == input::TRANSFORM_LAYER_DRAG
                && gesture.phase == HitPhase::DragStarted
                && let Some(press) = response.interact_pointer_pos().map(|pos| view.page_px_from_scene(pos))
            {
                self.begin_layer_gesture(gesture.button);
                self.begin_surface_drag(page_idx, uid, kind, press);
            } else if gesture.action == input::TRANSFORM_LAYER_VERTEX_MENU && gesture.phase == HitPhase::Clicked {
                menu_opened = matches!(kind, SurfaceDragKind::SourceVertex(_));
            }
        }
        let dragging_this = self.transform_layers.drag.as_ref().is_some_and(|drag| drag.page_idx == page_idx && drag.uid == uid && drag.kind == kind);
        if dragging_this
            && response.dragged()
            && let Some(pointer) = response.interact_pointer_pos()
        {
            self.update_surface_drag(view.page_px_from_scene(pointer));
        }
        let SurfaceDragKind::SourceVertex(vertex) = kind else {
            return;
        };
        if response.secondary_clicked() && !menu_opened {
            return;
        }
        let anchor = (menu_opened && !response.secondary_clicked()).then(|| response.interact_pointer_pos()).flatten();
        context_menu_popup(&response, anchor).show(|menu_ui| {
            let removable = vertex_count > 3;
            let button = menu_ui
                .add_enabled(removable, egui::Button::new(t!("typing.transform_layer.remove_vertex_button")))
                .on_disabled_hover_text(t!("typing.transform_layer.min_vertices_hint"));
            if button.clicked() {
                let points = self.transform_layers.surface(page_idx, uid).and_then(|surface| surface.editable()).and_then(|(_, src)| remove_vertex(&src.points, vertex));
                if let Some(points) = points {
                    ms_log::trace_log!(cat::TYPING, "transform_layer remove_vertex page={} uid={} vertex={}", page_idx, uid, vertex);
                    self.write_surface_edit(page_idx, uid, SurfaceWrite::Source(points));
                }
                menu_ui.close();
            }
        });
    }

    /// Opens an editor drag of transformation layer `uid` (an active one) from page point `press`.
    pub(super) fn begin_surface_drag(&mut self, page_idx: usize, uid: &str, kind: SurfaceDragKind, press: [f32; 2]) {
        let Some((quad, src)) = self.transform_layers.surface(page_idx, uid).and_then(|surface| surface.editable()).map(|(quad, src)| (quad, src.clone())) else {
            return;
        };
        ms_log::trace_log!(cat::TYPING, "transform_layer drag begin page={} uid={} kind={:?}", page_idx, uid, kind);
        self.transform_layers.drag = Some(SurfaceDrag {
            page_idx,
            uid: uid.to_owned(),
            kind,
            base_quad: quad,
            base_source: src.points.clone(),
            base_display: src.display_px,
            press_page_px: press,
            quad,
            source: src.points,
            display: src.display_px,
            changed: false,
        });
    }

    /// One frame of the open editor drag with the pointer at `pointer` (page px): the working copy
    /// follows when it stays valid, and the layers bound to the transformation layer follow a changed
    /// grid or source size (runtime preview only).
    pub(super) fn update_surface_drag(&mut self, pointer: [f32; 2]) {
        let Some(drag) = self.transform_layers.drag.as_mut() else {
            return;
        };
        let Some((quad, points, display)) = drag_working(drag.kind, &drag.base_quad, &drag.base_source, drag.base_display, drag.press_page_px, pointer) else {
            return;
        };
        let Some((_, homography, size)) = working_body(quad, &points, display) else {
            return;
        };
        let warp_moved = quad != drag.quad || points != drag.source;
        drag.changed = quad != drag.base_quad || points != drag.base_source || display != drag.base_display;
        drag.quad = quad;
        drag.source = points;
        drag.display = display;
        let (page_idx, uid, old_size) = (drag.page_idx, drag.uid.clone(), source::source_size(&drag.base_source));
        if warp_moved {
            self.preview_bound_layers(page_idx, &uid, &homography, old_size, size);
        }
    }

    /// Re-materializes, runtime only, every layer of `page_idx` bound to transformation layer `uid`
    /// on `homography`, its flat position re-placed from a source box of `old_size` to `new_size` as
    /// the doc does (`source::rescale_binding`) — an editor drag's live preview; the settle's
    /// projection replaces it.
    fn preview_bound_layers(&mut self, page_idx: usize, uid: &str, homography: &Homography, old_size: [f32; 2], new_size: [f32; 2]) {
        let page_size = self.page_size_px(page_idx);
        let mut dirty = Vec::new();
        for (idx, overlay) in self.overlays.iter_mut().enumerate() {
            if overlay.page_idx != page_idx {
                continue;
            }
            let Some(binding) = overlay.surface_binding.as_ref().filter(|binding| binding.surface_uid == uid) else {
                continue;
            };
            if let Ok((transform, deform)) = placement_of(&source::rescale_binding(binding, old_size, new_size), homography, overlay.size_px) {
                overlay.center_page_px = [transform.cx, transform.cy];
                overlay.deform_mesh = deform.and_then(|rec| TypingOverlayDeformMesh::from_deform_rec(&rec, page_size));
                dirty.push(idx);
            }
        }
        for idx in dirty {
            self.mark_overlay_geometry_changed(idx, true);
        }
        if let Some(layers) = self.raster_layers_by_page.get_mut(&page_idx) {
            for layer in layers.iter_mut() {
                let Some(binding) = layer.surface_binding.as_ref().filter(|binding| binding.surface_uid == uid) else {
                    continue;
                };
                if let Ok((transform, deform)) = placement_of(&source::rescale_binding(binding, old_size, new_size), homography, layer.image.size) {
                    layer.transform = transform;
                    layer.deform = deform;
                    layer.clip_stale = true;
                }
            }
        }
    }

    /// Writes the open editor drag to the doc (ONE step: the grid, the source, or the source's drawn
    /// position, by its kind) and ends it; a drag that changed nothing records nothing.
    pub(in crate::tab) fn settle_surface_drag(&mut self) {
        let Some(drag) = self.transform_layers.drag.take() else {
            return;
        };
        ms_log::trace_log!(cat::TYPING, "transform_layer drag settle page={} uid={} kind={:?} changed={}", drag.page_idx, drag.uid, drag.kind, drag.changed);
        if !drag.changed {
            return;
        }
        let write = match drag.kind {
            SurfaceDragKind::GridCorner(_) | SurfaceDragKind::Grid => SurfaceWrite::Quad(drag.quad),
            SurfaceDragKind::SourceVertex(_) | SurfaceDragKind::SourceCorner(_) => SurfaceWrite::Source(drag.source),
            SurfaceDragKind::SourceBody => SurfaceWrite::Display(drag.display),
        };
        self.write_surface_edit(drag.page_idx, &drag.uid, write);
    }
}

/// Draws one derived outline: a dark backing under a coloured line (selected: the selection colour;
/// inert: the refused colour, dashed).
fn draw_outline(painter: &egui::Painter, view: PageView, outline: &[[f32; 2]], active: bool, selected: bool) {
    let points: Vec<Pos2> = outline.iter().map(|p| scene_of(view, *p)).collect();
    if points.len() < 2 {
        return;
    }
    if !active {
        let mut closed = points.clone();
        closed.push(points[0]);
        painter.extend(egui::Shape::dashed_line(&closed, Stroke::new(1.5, ms_theme::canvas::REFUSED), 6.0, 4.0));
        return;
    }
    let colour = if selected { ms_theme::canvas::SELECTION } else { ms_theme::canvas::NEUTRAL_BORDER };
    painter.add(egui::Shape::closed_line(points.clone(), Stroke::new(3.0, ms_theme::canvas::OUTLINE_BACKING)));
    painter.add(egui::Shape::closed_line(points, Stroke::new(if selected { 2.0 } else { 1.5 }, colour)));
}

/// Draws the selected layer's source where it is displayed: its polygon on a dark backing, and its
/// bounding box dashed (the box the grid maps).
fn draw_source(painter: &egui::Painter, view: PageView, source_page: &[[f32; 2]]) {
    let points: Vec<Pos2> = source_page.iter().map(|p| scene_of(view, *p)).collect();
    if points.len() < 3 {
        return;
    }
    painter.add(egui::Shape::closed_line(points.clone(), Stroke::new(3.0, ms_theme::canvas::OUTLINE_BACKING)));
    painter.add(egui::Shape::closed_line(points, Stroke::new(1.5, ms_theme::canvas::CROP_FRAME)));
    if let Some(corners) = box_corners(source_page) {
        let mut closed: Vec<Pos2> = corners.iter().map(|p| scene_of(view, *p)).collect();
        closed.push(closed[0]);
        painter.extend(egui::Shape::dashed_line(&closed, Stroke::new(1.0, ms_theme::canvas::CROP_FRAME.gamma_multiply(0.7)), 4.0, 4.0));
    }
}

/// Draws the flat-space grid of the selected layer: `GRID_DIVISIONS` lines of constant `u` and of
/// constant `v` across the source box, through the homography (the perspective made visible).
fn draw_flat_grid(painter: &egui::Painter, view: PageView, homography: &Homography) {
    let [w, h] = homography.uv_size();
    let stroke = Stroke::new(1.0, ms_theme::canvas::SELECTION_HOVER.gamma_multiply(0.6));
    for k in 0..=GRID_DIVISIONS {
        // At most a handful of lines: the conversions are exact.
        let f = k as f32 / GRID_DIVISIONS as f32;
        let lines = [([f * w, 0.0], [f * w, h]), ([0.0, f * h], [w, f * h])];
        for (from, to) in lines {
            let points: Option<Vec<Pos2>> = (0..GRID_LINE_POINTS)
                .map(|i| {
                    let t = i as f32 / (GRID_LINE_POINTS - 1) as f32;
                    homography.forward([from[0] + (to[0] - from[0]) * t, from[1] + (to[1] - from[1]) * t]).map(|p| scene_of(view, p))
                })
                .collect();
            if let Some(points) = points {
                painter.extend(egui::Shape::dashed_line(&points, stroke, 4.0, 4.0));
            }
        }
    }
}
