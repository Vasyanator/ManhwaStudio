/*
File: tab/transform_layer/editor.rs

Purpose:
The canvas side of transformation layers, per drawn page, in two passes around the layer pass
(`draw_page_overlays`). A layer has two editable things: its GRID (the four page-px corners of the
perspective, the lattice of a rectangle-grid layer, or the contour grid's handles on the source contour,
its inner rings and centre; dragged inside its outline it moves whole) and its
SOURCE (the flat, real-size shape the grid maps; drawn only for the selected layer, at its own
cosmetic display position). The page
OUTLINE (clip and hit test) is derived from the two and never edited. A smooth source (the ellipse
preset) is drawn, hit-tested and boxed by its flattened shape polygon (`source::shape_polygon`),
while its vertex handles are its CONTROL points.
- `transform_layer_page_input` (BEFORE the layers, so every layer widget lies above it): one page
  widget for the empty-page menu («Создать текст» / «Создать слой трансформации») and, in the edit
  mode, the layers' bodies (select, menu, grid drag; only visible, active layers are hit, and a
  repeated select click at the same point cycles down through the overlapping ones: `surfaces_at`,
  `pick_on_click`, `press_target`), the selected source's body (drag = display only) and a double-click on a source edge (adds a vertex; on a smooth source, a control point into
  the control segment that edge belongs to);
- `transform_layer_page_overlay` (AFTER the layers, edit mode only): the outlines, and for the
  selected layer, while the grid is shown, the grid lines (`grid_lines_flat`, drawn through its
  mapping: straight on a perspective layer, the lattice's own curves on a rectangle-grid one, the
  contour curve, inner rings and spokes on a contour-grid one; faded grid colour), the grid handles in
  the grid colour (orange; the four quad corners, the lattice points — boundary always, interior only while the
  lattice's interior handles are free —, or every contour-grid handle, its look by role:
  `grid_handle_look`) and the rotation handle (`rotation_handle`: a round handle on a leader, a fixed
  screen distance outward from the middle of the grid's top edge), and the source in the source
  colour (blue) with its vertex and box-corner handles (only while the source is shown; a vertex's menu removes it,
  never below three; a box corner scales the source, the opposite corner fixed; a box side middle
  stretches it along that side's normal only, the opposite side fixed; both scale the points about
  the fixed side / corner, which scales a smooth curve identically). A box handle that would
  overlap another handle is drawn pushed outward with a dashed leader to its true place
  (`box_handle_offset`).
A drag's mapping and outline are built once per changed working copy and kept in the drag (idle
frames draw through the projection's cached mapping); a source shape drag on a contour grid previews
the release's own re-layout (`source_edit_preview_grid`), a refused shape drawn refused.
Every drag edits a working copy rebuilt from its base each frame (`drag_working`; a lattice whose
interior handles are not free gets the model's derived interior, `SurfaceGrid::canonical`), keeps the
last VALID copy (a folding lattice or a non-convex quad is refused), previews the bound layers live,
and settles ONCE on release through
`write_surface_edit` (grid, rotation included -> `set_surface_grid`, source shape / size -> `set_surface_source`,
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
use ms_models::layer_model::surface::source::{self, SourceShape};
use ms_models::layer_model::surface::mapping::MappingError;
use ms_models::layer_model::surface::{ContourHandle, ContourLayout, SurfaceEditError, grid_after_source_edit};

/// Radius of a handle, screen points.
const HANDLE_RADIUS_PX: f32 = 6.0;
/// Distance from a source edge (screen points) within which a double-click adds a vertex.
const EDGE_HIT_PX: f32 = 6.0;
/// Flat-space grid lines drawn per side for the selected layer (the perspective made visible).
const GRID_DIVISIONS: usize = 4;
/// Points per drawn grid line on a perspective layer (a projected straight line is straight: its two
/// ends suffice).
const GRID_LINE_POINTS: usize = 2;
/// Points per drawn grid line on a rectangle-grid layer (its lines are curves).
const MESH_GRID_LINE_POINTS: usize = 33;
/// Points per handle step along a drawn ring of a contour-grid layer (the rings are curves).
const CONTOUR_RING_POINTS_PER_HANDLE: usize = 8;
/// Points per drawn spoke (contour handle -> centre) of a contour-grid layer.
const CONTOUR_SPOKE_POINTS: usize = 17;
/// Smallest source box side (flat units) a resize may produce.
const MIN_SOURCE_SIDE: f32 = 1.0;
/// Screen distance (points) from the middle of the grid's top edge to the rotation handle.
const ROTATE_HANDLE_DISTANCE_PX: f32 = 28.0;
/// Half the flat-space step (fraction of the source width) of the finite difference that gives the
/// top edge's direction at its middle.
const ROTATE_TANGENT_HALF_STEP: f32 = 0.05;
/// Screen distance (points) within which a select click repeats the previous one and cycles to the
/// next overlapping transformation layer below.
const SELECT_CYCLE_TOLERANCE_PX: f32 = 4.0;
/// Screen distance between two handle centres below which they overlap (two radii plus a gap).
const HANDLE_CLEARANCE_PX: f32 = HANDLE_RADIUS_PX * 2.0 + 2.0;
/// How far (screen points, outward from the box) a box handle moves out of an overlap.
const BOX_HANDLE_PUSH_PX: f32 = HANDLE_RADIUS_PX * 2.0 + 8.0;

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
    /// Where the handle is drawn relative to `point`, screen points (a box corner pushed out of an
    /// overlap, `box_handle_offset`; zero otherwise). A drag is delta-based, so it is unaffected.
    screen_offset: Vec2,
    /// How a grid handle is drawn (`grid_handle_look`; ignored by every other kind).
    look: GridHandleLook,
}

/// How a grid handle is drawn, by its role (`grid_handle_look`); every look is the grid colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GridHandleLook {
    /// A full square: a quad corner, a lattice point, a polygon vertex on a contour grid, or any
    /// handle of a smooth contour (it has no vertices).
    Vertex,
    /// A smaller square: a contour handle between two polygon vertices.
    OnSide,
    /// A round handle: a handle of an inner ring of a contour grid.
    Ring,
    /// A diamond: the centre of a contour grid with inner rings.
    Centre,
}

/// Screen position of page point `p` (unclamped: handles may sit outside the page).
fn scene_of(view: PageView, p: [f32; 2]) -> Pos2 {
    Pos2::new(view.image_rect.left() + p[0] * view.zoom, view.image_rect.top() + p[1] * view.zoom)
}

/// The indices (into `surfaces`) of the transformation layers the canvas can hit at `point`, topmost
/// (highest Z) first: visible, active (a hidden or inert layer is selected only from the «Слои»
/// list) and with a derived outline containing the point.
#[must_use]
pub(super) fn surfaces_at(surfaces: &[ProjectedSurface], point: [f32; 2]) -> Vec<usize> {
    let mut hits: Vec<usize> = surfaces
        .iter()
        .enumerate()
        .filter(|(_, surface)| surface.visible && surface.active_mapping.is_some() && point_in_polygon(point, &surface.outline_px))
        .map(|(idx, _)| idx)
        .collect();
    hits.sort_by_key(|idx| std::cmp::Reverse(surfaces[*idx].z));
    hits
}

/// Whether a select click at page point `point` repeats the previous one at `previous` (page px):
/// within `SELECT_CYCLE_TOLERANCE_PX` SCREEN points at `zoom` (screen points per page px).
#[must_use]
pub(super) fn is_repeat_click(previous: Option<[f32; 2]>, point: [f32; 2], zoom: f32) -> bool {
    previous.is_some_and(|prev| (point[0] - prev[0]).hypot(point[1] - prev[1]) * zoom <= SELECT_CYCLE_TOLERANCE_PX)
}

/// The layer a select click picks among `hits` (`surfaces_at`, topmost first): on a `repeat` click
/// (`is_repeat_click`) whose point the selected layer `selected_uid` contains, the next one below it
/// (after the lowest, the topmost again), so every overlapping layer is reachable on the canvas;
/// otherwise the topmost. `None` when nothing is hit.
#[must_use]
pub(super) fn pick_on_click(surfaces: &[ProjectedSurface], hits: &[usize], selected_uid: Option<&str>, repeat: bool) -> Option<usize> {
    let selected_at = selected_uid.filter(|_| repeat).and_then(|uid| hits.iter().position(|idx| surfaces[*idx].uid == uid));
    match selected_at {
        Some(pos) => hits.get((pos + 1) % hits.len()).copied(),
        None => hits.first().copied(),
    }
}

/// The layer a body drag or the layer menu acts on among `hits` (`surfaces_at`): the selected layer
/// `selected_uid` when it contains the point (so a lower layer reached by click cycling can be
/// dragged and opened where a higher one covers it), else the topmost.
#[must_use]
pub(super) fn press_target(surfaces: &[ProjectedSurface], hits: &[usize], selected_uid: Option<&str>) -> Option<usize> {
    selected_uid.and_then(|uid| hits.iter().copied().find(|idx| surfaces[*idx].uid == uid)).or_else(|| hits.first().copied())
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

/// The source points with `point` inserted where edge `shape_edge` of the source's SHAPE polygon
/// lies: on that edge for a polygon source, into the control segment the edge belongs to for a
/// smooth one (`source::control_segment_of_edge`).
#[must_use]
pub(super) fn insert_vertex_on_shape_edge(points: &[[f32; 2]], smooth: bool, shape_edge: usize, point: [f32; 2]) -> Vec<[f32; 2]> {
    insert_vertex(points, source::control_segment_of_edge(shape_edge, smooth), point)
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

/// Flat source points (control points or the shape polygon) where they are drawn on the page:
/// offset by the display position (one flat unit is drawn as one page px).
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

/// The middles of a polygon's bounding-box sides: top, right, bottom, left (`None` when empty).
#[must_use]
pub(super) fn box_side_midpoints(points: &[[f32; 2]]) -> Option<[[f32; 2]; 4]> {
    let (min, max) = polygon_bounds(points)?;
    let mid = [(min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5];
    Some([[mid[0], min[1]], [max[0], mid[1]], [mid[0], max[1]], [min[0], mid[1]]])
}

/// Scales `points` about `anchor` by `(sx, sy)` in place; refuses (`None`, nothing changed) a flip
/// or a box side below `MIN_SOURCE_SIDE` (`size`: the box size before the scale).
fn scale_source_box(points: &mut [[f32; 2]], anchor: [f32; 2], [sx, sy]: [f32; 2], size: [f32; 2]) -> Option<()> {
    if !(sx.is_finite() && sy.is_finite()) || sx * size[0] < MIN_SOURCE_SIDE || sy * size[1] < MIN_SOURCE_SIDE {
        return None;
    }
    for p in points {
        *p = [anchor[0] + (p[0] - anchor[0]) * sx, anchor[1] + (p[1] - anchor[1]) * sy];
    }
    Some(())
}

/// A drag's working copy: `(grid, source points, display position)` (the points are control
/// points of a smooth source).
pub(super) type WorkingCopy = (SurfaceGrid, Vec<[f32; 2]>, [f32; 2]);

/// The working copy a drag of `kind` gives: the base moved by the total pointer delta (page px; a
/// flat unit is drawn as a page px, so source edits use the same delta; `GridCorner(i)` moves grid
/// handle `i` of either mode, `Grid` every handle, `GridRotate` turns every handle about
/// `grid_centre` by the pointer's angle change around it, from `press` to `pointer`). The grid is
/// returned in the model's canonical form (a lattice whose interior handles are not free carries
/// its derived interior, `SurfaceGrid::canonical`). Returns `(grid, source
/// points relative to the base display position, display position)`; `None` for a source resize that
/// would flip or collapse the box. `smooth`: the base points are a smooth source's control points (a
/// vertex drag moves one control point; the box handles work on the box of the flattened curve and
/// scale the control points). Not validated otherwise.
#[must_use]
pub(super) fn drag_working(kind: SurfaceDragKind, base_grid: &SurfaceGrid, base_source: &[[f32; 2]], smooth: bool, base_display: [f32; 2], press: [f32; 2], pointer: [f32; 2]) -> Option<WorkingCopy> {
    let [dx, dy] = [pointer[0] - press[0], pointer[1] - press[1]];
    let shift = |p: [f32; 2]| [p[0] + dx, p[1] + dy];
    let mut grid = base_grid.clone();
    let mut points = base_source.to_vec();
    let mut display = base_display;
    match kind {
        SurfaceDragKind::GridCorner(i) => {
            let handle = match &mut grid {
                SurfaceGrid::Quad(quad) => quad.get_mut(i),
                SurfaceGrid::Mesh(mesh) => mesh.points_px.get_mut(i),
                SurfaceGrid::Contour(contour) => contour.points_px.get_mut(i),
            };
            if let Some(handle) = handle {
                *handle = shift(*handle);
            }
        }
        SurfaceDragKind::Grid => grid = grid.translated([dx, dy]),
        SurfaceDragKind::GridRotate => {
            let centre = grid_centre(base_grid);
            let angle = |p: [f32; 2]| (p[1] - centre[1]).atan2(p[0] - centre[0]);
            grid = grid.rotated_about(centre, angle(pointer) - angle(press));
        }
        SurfaceDragKind::SourceBody => display = shift(display),
        SurfaceDragKind::SourceVertex(i) => {
            if let Some(vertex) = points.get_mut(i) {
                *vertex = shift(*vertex);
            }
        }
        SurfaceDragKind::SourceCorner(i) => {
            let corners = box_corners(&source::shape_polygon(base_source, smooth))?;
            let (corner, anchor) = (*corners.get(i)?, corners[(i + 2) % 4]);
            let moved = shift(corner);
            // Per-axis scale about the opposite corner; a flip or a collapse is refused.
            let factor = |axis: usize| (moved[axis] - anchor[axis]) / (corner[axis] - anchor[axis]);
            scale_source_box(&mut points, anchor, [factor(0), factor(1)], source::source_size(base_source, smooth))?;
        }
        SurfaceDragKind::SourceSide(i) => {
            let sides = box_side_midpoints(&source::shape_polygon(base_source, smooth))?;
            let (side, anchor) = (*sides.get(i)?, sides[(i + 2) % 4]);
            // Top / bottom (even) move along y, right / left (odd) along x; the other axis keeps 1.
            let axis = 1 - i % 2;
            let moved = shift(side);
            let mut scale = [1.0, 1.0];
            scale[axis] = (moved[axis] - anchor[axis]) / (side[axis] - anchor[axis]);
            scale_source_box(&mut points, anchor, scale, source::source_size(base_source, smooth))?;
        }
    }
    Some((grid.canonical(), points, display))
}

/// The four corners of a grid (page px; clockwise TL, TR, BR, BL): the quad, the lattice's corner
/// points, or (a contour grid, which has no corners of its own) the corners of the bounding box of its
/// BOUNDARY handles (the inner rings and the centre lie inside the contour; leaving them out keeps the
/// rotation centre still when the ring count changes).
#[must_use]
pub(super) fn grid_corners(grid: &SurfaceGrid) -> [[f32; 2]; 4] {
    match grid {
        SurfaceGrid::Quad(quad) => *quad,
        SurfaceGrid::Mesh(mesh) => {
            let at = |col: usize, row: usize| mesh.points_px.get(row * mesh.cols + col).copied().unwrap_or_default();
            let (last_col, last_row) = (mesh.cols.saturating_sub(1), mesh.rows.saturating_sub(1));
            [at(0, 0), at(last_col, 0), at(last_col, last_row), at(0, last_row)]
        }
        SurfaceGrid::Contour(contour) => {
            let boundary = contour.points_px.get(..contour.ring_len()).unwrap_or(contour.points_px.as_slice());
            let (min, max) = polygon_bounds(boundary).unwrap_or_default();
            [min, [max[0], min[1]], max, [min[0], max[1]]]
        }
    }
}

/// The centre the rotation handle turns a grid about: the mean of its four corners (`grid_corners`;
/// a contour grid's is the centre of its boundary's bounding box), in every mode (page px).
#[must_use]
pub(super) fn grid_centre(grid: &SurfaceGrid) -> [f32; 2] {
    let corners = grid_corners(grid);
    let sum = corners.iter().fold([0.0, 0.0], |acc, p| [acc[0] + p[0], acc[1] + p[1]]);
    [sum[0] * 0.25, sum[1] * 0.25]
}

/// Where the rotation handle of a grid with `mapping` sits: `(anchor, outward)` — the anchor is the
/// middle of the grid's top edge (the image of flat `(W / 2, 0)`, so on a grid-mode layer it lies on
/// the curved top boundary), `outward` the unit normal of the top edge there pointing away from
/// `centre` (`grid_centre`). The handle is drawn `ROTATE_HANDLE_DISTANCE_PX` screen points along
/// `outward` from the anchor (the view scale is uniform, so the page direction is the screen one).
/// `None` when the mapping has no image there or the edge degenerates.
#[must_use]
pub(super) fn rotation_handle(mapping: &SurfaceMapping, centre: [f32; 2]) -> Option<([f32; 2], [f32; 2])> {
    let [w, _] = mapping.uv_size();
    let anchor = mapping.forward([w * 0.5, 0.0])?;
    let before = mapping.forward([w * (0.5 - ROTATE_TANGENT_HALF_STEP), 0.0])?;
    let after = mapping.forward([w * (0.5 + ROTATE_TANGENT_HALF_STEP), 0.0])?;
    let tangent = [after[0] - before[0], after[1] - before[1]];
    let length = tangent[0].hypot(tangent[1]);
    if !(length.is_finite() && length > f32::EPSILON) {
        return None;
    }
    let normal = [tangent[1] / length, -tangent[0] / length];
    // Away from the centre: flip the normal when it points towards it.
    let away = (anchor[0] - centre[0]) * normal[0] + (anchor[1] - centre[1]) * normal[1];
    Some((anchor, if away < 0.0 { [-normal[0], -normal[1]] } else { normal }))
}

/// The active body a working copy would make (the doc's own validity rule: a simple source shape, a
/// usable grid — convex quad or fold-free lattice —, a valid derived outline), with its mapping;
/// `None` when unusable.
#[must_use]
pub(super) fn working_body(grid: &SurfaceGrid, points: &[[f32; 2]], smooth: bool, display: [f32; 2]) -> Option<(Vec<[f32; 2]>, SurfaceMapping, [f32; 2])> {
    let (normalized, _, size) = source::normalize(points, smooth).ok()?;
    let (body, mapping) = source::active_body(grid.clone(), SurfaceSourceRec { points: normalized, display_px: display, smooth }, SurfaceTransformKind::Raster).ok()?;
    Some((body.outline_px, mapping, size))
}

/// The handles the selected layer shows, with their page points: while the grid is shown, its grid
/// handles (`GridCorner`: the four corners of a perspective layer; the lattice points of a
/// rectangle-grid one — the boundary always, the interior only while `interior` is on, since
/// otherwise the model derives it; every handle of a contour grid — the boundary, and the inner rings
/// and the centre when it has rings, since the model derives none); ONLY while the source is shown,
/// the source's own handles: its vertices (`points_page`: control points of a
/// smooth source), the four corners and four side middles of the box of its shape polygon
/// (`shape_page`). The rotation handle is placed apart (`rotation_handle`, it needs the mapping). The
/// page outline has no handle (it is derived); it is drawn whatever the two views say.
#[must_use]
pub(super) fn handle_kinds(grid: &SurfaceGrid, points_page: &[[f32; 2]], shape_page: &[[f32; 2]], grid_visible: bool, source_visible: bool) -> Vec<(SurfaceDragKind, [f32; 2])> {
    let mut handles: Vec<(SurfaceDragKind, [f32; 2])> = Vec::new();
    if grid_visible {
        match grid {
            SurfaceGrid::Quad(quad) => handles.extend(quad.iter().enumerate().map(|(corner, point)| (SurfaceDragKind::GridCorner(corner), *point))),
            SurfaceGrid::Mesh(mesh) => {
                let boundary = |idx: usize| {
                    let (col, row) = (idx % mesh.cols.max(1), idx / mesh.cols.max(1));
                    col == 0 || row == 0 || col + 1 == mesh.cols || row + 1 == mesh.rows
                };
                handles.extend(mesh.points_px.iter().enumerate().filter(|(idx, _)| mesh.interior || boundary(*idx)).map(|(idx, point)| (SurfaceDragKind::GridCorner(idx), *point)));
            }
            // Every stored handle is free (rings 0 stores no interior handle at all); the role only
            // decides the look (`grid_handle_look`).
            SurfaceGrid::Contour(contour) => handles.extend(contour.points_px.iter().enumerate().map(|(idx, point)| (SurfaceDragKind::GridCorner(idx), *point))),
        }
    }
    if source_visible {
        handles.extend(points_page.iter().enumerate().map(|(vertex, point)| (SurfaceDragKind::SourceVertex(vertex), *point)));
        if let Some(corners) = box_corners(shape_page) {
            handles.extend(corners.iter().enumerate().map(|(corner, point)| (SurfaceDragKind::SourceCorner(corner), *point)));
        }
        if let Some(sides) = box_side_midpoints(shape_page) {
            handles.extend(sides.iter().enumerate().map(|(side, point)| (SurfaceDragKind::SourceSide(side), *point)));
        }
    }
    handles
}

/// How grid handle `idx` of `grid` is drawn: the role of a contour-grid handle
/// (`ContourGrid::handle`): a polygon vertex or any handle of a smooth contour `Vertex`, a handle
/// between two vertices `OnSide`, an inner-ring handle `Ring`, the centre `Centre`. Every quad corner
/// and lattice point is a `Vertex` (an index past the grid too).
#[must_use]
pub(super) fn grid_handle_look(grid: &SurfaceGrid, idx: usize) -> GridHandleLook {
    match grid {
        SurfaceGrid::Quad(_) | SurfaceGrid::Mesh(_) => GridHandleLook::Vertex,
        SurfaceGrid::Contour(contour) => match contour.handle(idx) {
            Some(ContourHandle::Boundary { side_start: false, .. }) if !contour.density.is_smooth() => GridHandleLook::OnSide,
            Some(ContourHandle::Boundary { .. }) | None => GridHandleLook::Vertex,
            Some(ContourHandle::Inner { .. }) => GridHandleLook::Ring,
            Some(ContourHandle::Centre) => GridHandleLook::Centre,
        },
    }
}

/// Screen offset of a source box handle (a corner or a side middle) at screen point `at`: when it
/// would overlap one of `others` (the screen centres of the source vertices / control points, which
/// sit on the box of a rectangle, under a triangle's apex or an ellipse's axis points, of the grid
/// handles and of the rotation handle) it moves `BOX_HANDLE_PUSH_PX`
/// outward; a free handle stays put. Outward is fixed per handle (the box is axis-aligned: a corner
/// along its diagonal, a side along its normal), so the handle never crosses into the box.
#[must_use]
pub(super) fn box_handle_offset(kind: SurfaceDragKind, at: Pos2, others: &[Pos2]) -> Vec2 {
    // `box_corners` order (clockwise from the top-left) and `box_side_midpoints` order.
    const CORNER_OUTWARD: [[f32; 2]; 4] = [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0]];
    const SIDE_OUTWARD: [[f32; 2]; 4] = [[0.0, -1.0], [1.0, 0.0], [0.0, 1.0], [-1.0, 0.0]];
    let outward = match kind {
        SurfaceDragKind::SourceCorner(i) => CORNER_OUTWARD.get(i).map(|d| Vec2::new(d[0], d[1]) * std::f32::consts::FRAC_1_SQRT_2),
        SurfaceDragKind::SourceSide(i) => SIDE_OUTWARD.get(i).map(|d| Vec2::new(d[0], d[1])),
        SurfaceDragKind::GridCorner(_) | SurfaceDragKind::Grid | SurfaceDragKind::GridRotate | SurfaceDragKind::SourceBody | SurfaceDragKind::SourceVertex(_) => None,
    };
    match outward {
        Some(direction) if others.iter().any(|other| other.distance(at) < HANDLE_CLEARANCE_PX) => direction * BOX_HANDLE_PUSH_PX,
        Some(_) | None => Vec2::ZERO,
    }
}

/// The working grid of a drag frame: for a source SHAPE drag (vertex, box corner / side) the grid
/// the release writes for that shape (`surface::grid_after_source_edit` against the press-time grid
/// and mapping — a contour grid is re-laid out on the new shape with its bend reset, any other grid
/// is kept), else `grid` itself. `Err(true)`: the shape is one the release refuses as not
/// star-shaped (shown refused); `Err(false)`: an otherwise unusable frame. Both keep the last valid
/// copy.
pub(super) fn source_edit_preview_grid(drag: &SurfaceDrag, grid: SurfaceGrid, points: &[[f32; 2]]) -> Result<SurfaceGrid, bool> {
    let shape_drag = match drag.kind {
        SurfaceDragKind::SourceVertex(_) | SurfaceDragKind::SourceCorner(_) | SurfaceDragKind::SourceSide(_) => true,
        SurfaceDragKind::GridCorner(_) | SurfaceDragKind::Grid | SurfaceDragKind::GridRotate | SurfaceDragKind::SourceBody => false,
    };
    if !shape_drag {
        return Ok(grid);
    }
    let (normalized, min, _) = source::normalize(points, drag.smooth).map_err(|_| false)?;
    let old = SurfaceSourceRec { points: drag.base_source.clone(), display_px: drag.base_display, smooth: drag.smooth };
    let new = SurfaceSourceRec { points: normalized, display_px: [drag.base_display[0] + min[0], drag.base_display[1] + min[1]], smooth: drag.smooth };
    grid_after_source_edit(&drag.base_grid, &drag.base_mapping, &old, &new).map_err(|err| matches!(err, SurfaceEditError::Mapping(MappingError::NotStarShaped)))
}

/// Whether a drag's new working copy (`grid`, source `points`) needs its mapping and outline built
/// again: only when either differs from the drag's last valid copy.
#[must_use]
pub(super) fn drag_needs_rebuild(drag: &SurfaceDrag, grid: &SurfaceGrid, points: &[[f32; 2]]) -> bool {
    *grid != drag.grid || points != drag.source.as_slice()
}

/// Whether `kind` is a handle of the source box (a corner or a side middle).
fn is_box_handle(kind: SurfaceDragKind) -> bool {
    matches!(kind, SurfaceDragKind::SourceCorner(_) | SurfaceDragKind::SourceSide(_))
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
        let hits = pointer_page.map(|point| surfaces_at(surfaces, point)).unwrap_or_default();
        let selected_here = self.transform_layers.selected().filter(|(page, _)| *page == page_idx).map(|(_, uid)| uid.to_owned());
        // The body a press drags or opens the menu of (the selected layer where it is hit).
        let hit = press_target(surfaces, &hits, selected_here.as_deref()).map(|idx| surfaces[idx].uid.clone());
        // The layer a select click picks: cycles down through the overlapping layers on a repeat.
        let repeat = pointer_page.is_some_and(|point| is_repeat_click(self.transform_layers.last_select_click(page_idx), point, view.zoom));
        let click_pick = pick_on_click(surfaces, &hits, selected_here.as_deref(), repeat).map(|idx| surfaces[idx].uid.clone());
        // The selected layer's drawn source (only while it is shown).
        let selected_source = self
            .transform_layers
            .selected()
            .filter(|(page, _)| *page == page_idx && self.transform_layers.source_visible())
            .and_then(|(page, uid)| self.transform_layers.surface(page, uid))
            .and_then(|surface| surface.editable().map(|(_, src)| (surface.uid.clone(), src.clone())));
        // The drawn source is its shape polygon (a smooth source's flattened curve).
        let shape_page = selected_source.as_ref().map(|(_, src)| source_on_page(&source::shape_polygon(&src.points, src.smooth), src.display_px));
        let source_hit = shape_page.as_ref().zip(pointer_page).is_some_and(|(shape, point)| point_in_polygon(point, shape));
        let edge_hit = selected_source.as_ref().zip(shape_page.as_ref()).zip(pointer_page).and_then(|(((uid, _), shape), point)| {
            nearest_edge(shape, point, EDGE_HIT_PX / view.zoom.max(f32::EPSILON)).map(|(edge, on)| (uid.clone(), edge, on))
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
                let points = insert_vertex_on_shape_edge(&src.points, src.smooth, *edge, flat);
                self.write_surface_edit(page_idx, &uid, SurfaceWrite::Source(SourceShape { points, smooth: src.smooth }));
            } else if is(input::TRANSFORM_LAYER_MOVE_SOURCE, HitPhase::DragStarted)
                && let (Some((uid, _)), Some(press)) = (&selected_source, press_page)
            {
                let uid = uid.clone();
                self.begin_layer_gesture(gesture.button);
                self.begin_surface_drag(page_idx, &uid, SurfaceDragKind::SourceBody, press);
            } else if is(input::TRANSFORM_LAYER_SELECT, HitPhase::Clicked)
                && let Some(uid) = &click_pick
            {
                self.transform_layers.set_last_select_click(page_idx, pointer_page);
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
            // The drag's stored working outline: nothing is rebuilt per frame. A shape the release
            // would refuse is drawn refused over the last valid one.
            let dragged = drag.as_ref().filter(|drag| drag.uid == surface.uid);
            let outline = dragged.map_or(&surface.outline_px, |drag| &drag.working_outline);
            let refused = dragged.is_some_and(|drag| drag.refused);
            draw_outline(&painter, view, outline, surface.active_mapping.is_some() && !refused, selected);
        }
        let Some(surface) = selected_uid.as_deref().and_then(|uid| surfaces.iter().find(|surface| surface.uid == uid)) else {
            return;
        };
        let Some((doc_grid, doc_source)) = surface.editable() else {
            // An inert layer cannot be edited: its outline only.
            return;
        };
        // The mapping is never built here: the drag's working one, else the projection's cache.
        let (grid, flat_points, display, mapping) = match drag.as_ref().filter(|drag| drag.uid == surface.uid) {
            Some(drag) => (drag.grid.clone(), drag.source.clone(), drag.display, Some(drag.working_mapping.clone())),
            None => (doc_grid, doc_source.points.clone(), doc_source.display_px, surface.active_mapping.clone()),
        };
        let smooth = doc_source.smooth;
        let points_page = source_on_page(&flat_points, display);
        let shape_page = source_on_page(&source::shape_polygon(&flat_points, smooth), display);
        let grid_visible = self.transform_layers.grid_visible();
        let source_visible = self.transform_layers.source_visible();
        let mut rotate = None;
        if grid_visible && let Some(mapping) = mapping {
            draw_flat_grid(&painter, view, &mapping, &grid_lines_flat(&grid, mapping.uv_size()));
            rotate = rotation_handle(&mapping, grid_centre(&grid)).map(|(anchor, outward)| (anchor, Vec2::new(outward[0], outward[1]) * ROTATE_HANDLE_DISTANCE_PX));
        }
        if source_visible {
            draw_source(&painter, view, &shape_page);
        }
        let vertex_count = flat_points.len();
        let handles = handle_kinds(&grid, &points_page, &shape_page, grid_visible, source_visible);
        let mut others: Vec<Pos2> = handles.iter().filter(|(kind, _)| !is_box_handle(*kind)).map(|(_, point)| scene_of(view, *point)).collect();
        others.extend(rotate.map(|(anchor, offset)| scene_of(view, anchor) + offset));
        for (kind, point) in handles {
            let screen_offset = box_handle_offset(kind, scene_of(view, point), &others);
            let look = match kind {
                SurfaceDragKind::GridCorner(idx) => grid_handle_look(&grid, idx),
                SurfaceDragKind::Grid | SurfaceDragKind::GridRotate | SurfaceDragKind::SourceBody | SurfaceDragKind::SourceVertex(_) | SurfaceDragKind::SourceCorner(_) | SurfaceDragKind::SourceSide(_) => GridHandleLook::Vertex,
            };
            self.handle_widget(ui, view, input, HandleSpec { uid: &surface.uid, kind, point, vertex_count, screen_offset, look });
        }
        // Last, so it lies over a grid handle it may come near on a small grid.
        if let Some((anchor, screen_offset)) = rotate {
            self.handle_widget(ui, view, input, HandleSpec { uid: &surface.uid, kind: SurfaceDragKind::GridRotate, point: anchor, vertex_count, screen_offset, look: GridHandleLook::Vertex });
        }
    }

    /// One handle: draws it, starts / drives its drag, and (source vertices) its menu.
    fn handle_widget(&mut self, ui: &mut egui::Ui, view: PageView, input: &InputFrame, handle: HandleSpec<'_>) {
        let HandleSpec { uid, kind, point, vertex_count, screen_offset, look } = handle;
        let page_idx = view.page_idx;
        let anchor_point = scene_of(view, point);
        let centre = anchor_point + screen_offset;
        let rect = Rect::from_center_size(centre, Vec2::splat(HANDLE_RADIUS_PX * 2.0));
        let tag = match kind {
            SurfaceDragKind::GridCorner(i) => ("grid_corner", i),
            SurfaceDragKind::SourceVertex(i) => ("source_vertex", i),
            SurfaceDragKind::SourceCorner(i) => ("source_corner", i),
            SurfaceDragKind::SourceSide(i) => ("source_side", i),
            SurfaceDragKind::Grid => ("grid", 0),
            SurfaceDragKind::GridRotate => ("grid_rotate", 0),
            SurfaceDragKind::SourceBody => ("source", 0),
        };
        let response = ui.interact(rect, Id::new(("typing.transform_layer.handle", page_idx, uid, tag.0, tag.1)), Sense::click_and_drag());
        let painter = ui.painter();
        // Grid handles are the grid colour (orange), source handles the source colour (blue).
        match kind {
            SurfaceDragKind::GridCorner(_) => draw_grid_handle(painter, rect, look),
            SurfaceDragKind::SourceCorner(_) | SurfaceDragKind::SourceSide(_) => {
                // A handle pushed out of an overlap is tied to its corner by a dashed leader.
                if screen_offset != Vec2::ZERO {
                    painter.extend(egui::Shape::dashed_line(&[anchor_point, centre], Stroke::new(1.0, ms_theme::canvas::SELECTION), 3.0, 3.0));
                }
                let square = rect.shrink(2.0);
                painter.rect_filled(square, 0.0, Color32::WHITE);
                painter.rect_stroke(square, 0.0, Stroke::new(1.5, ms_theme::canvas::SELECTION), egui::StrokeKind::Inside);
            }
            // The text layers' rotation-handle look: a leader from the top edge to a round handle.
            SurfaceDragKind::GridRotate => draw_rotation_handle_at(painter, anchor_point, centre),
            SurfaceDragKind::SourceVertex(_) | SurfaceDragKind::Grid | SurfaceDragKind::SourceBody => {
                let fill = if response.hovered() { ms_theme::canvas::SELECTION_HOVER } else { ms_theme::canvas::SELECTION };
                painter.circle_filled(centre, HANDLE_RADIUS_PX * 0.8, fill);
                painter.circle_stroke(centre, HANDLE_RADIUS_PX * 0.8, Stroke::new(1.5, Color32::WHITE));
            }
        }
        if response.hovered() {
            // egui has no rotation cursor; `Alias` (a curved arrow on most platforms) is the closest.
            let cursor = if kind == SurfaceDragKind::GridRotate { egui::CursorIcon::Alias } else { egui::CursorIcon::Grab };
            ui.ctx().set_cursor_icon(cursor);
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
                let shape = self
                    .transform_layers
                    .surface(page_idx, uid)
                    .and_then(|surface| surface.editable())
                    .and_then(|(_, src)| remove_vertex(&src.points, vertex).map(|points| SourceShape { points, smooth: src.smooth }));
                if let Some(shape) = shape {
                    ms_log::trace_log!(cat::TYPING, "transform_layer remove_vertex page={} uid={} vertex={}", page_idx, uid, vertex);
                    self.write_surface_edit(page_idx, uid, SurfaceWrite::Source(shape));
                }
                menu_ui.close();
            }
        });
    }

    /// Opens an editor drag of transformation layer `uid` (an active one) from page point `press`.
    pub(super) fn begin_surface_drag(&mut self, page_idx: usize, uid: &str, kind: SurfaceDragKind, press: [f32; 2]) {
        let Some((grid, src, outline, mapping)) = self.transform_layers.surface(page_idx, uid).and_then(|surface| {
            let (grid, src) = surface.editable()?;
            Some((grid, src.clone(), surface.outline_px.clone(), surface.active_mapping.clone()?))
        }) else {
            return;
        };
        ms_log::trace_log!(cat::TYPING, "transform_layer drag begin page={} uid={} kind={:?}", page_idx, uid, kind);
        self.transform_layers.drag = Some(SurfaceDrag {
            page_idx,
            uid: uid.to_owned(),
            kind,
            base_grid: grid.clone(),
            base_source: src.points.clone(),
            smooth: src.smooth,
            base_display: src.display_px,
            press_page_px: press,
            grid,
            source: src.points,
            display: src.display_px,
            working_outline: outline,
            working_mapping: mapping.clone(),
            base_mapping: mapping,
            refused: false,
            changed: false,
        });
    }

    /// One frame of the open editor drag with the pointer at `pointer` (page px): the working copy
    /// follows when it stays valid, and the layers bound to the transformation layer follow a changed
    /// grid or source size (runtime preview only). The working mapping and outline are built only
    /// when the grid or the source points changed (`drag_needs_rebuild`): a still pointer or a move
    /// of the drawn source alone builds nothing.
    pub(super) fn update_surface_drag(&mut self, pointer: [f32; 2]) {
        let Some(drag) = self.transform_layers.drag.as_mut() else {
            return;
        };
        let Some((grid, points, display)) = drag_working(drag.kind, &drag.base_grid, &drag.base_source, drag.smooth, drag.base_display, drag.press_page_px, pointer) else {
            return;
        };
        // A source shape edit re-lays a contour grid out exactly as the release will.
        let grid = match source_edit_preview_grid(drag, grid, &points) {
            Ok(grid) => {
                drag.refused = false;
                grid
            }
            Err(refused) => {
                drag.refused = refused;
                return;
            }
        };
        if !drag_needs_rebuild(drag, &grid, &points) {
            // The drawn position is cosmetic: it changes neither the mapping nor the outline.
            drag.changed = grid != drag.base_grid || points != drag.base_source || display != drag.base_display;
            drag.display = display;
            return;
        }
        let Some((outline, mapping, size)) = working_body(&grid, &points, drag.smooth, display) else {
            return;
        };
        drag.changed = grid != drag.base_grid || points != drag.base_source || display != drag.base_display;
        drag.grid = grid;
        drag.source = points;
        drag.display = display;
        drag.working_outline = outline;
        drag.working_mapping = mapping.clone();
        let (page_idx, uid, old_size) = (drag.page_idx, drag.uid.clone(), source::source_size(&drag.base_source, drag.smooth));
        self.preview_bound_layers(page_idx, &uid, &mapping, old_size, size);
    }

    /// Re-materializes, runtime only, every layer of `page_idx` bound to transformation layer `uid`
    /// on `mapping`, its flat position re-placed from a source box of `old_size` to `new_size` as
    /// the doc does (`source::rescale_binding`) — an editor drag's live preview; the settle's
    /// projection replaces it.
    fn preview_bound_layers(&mut self, page_idx: usize, uid: &str, mapping: &SurfaceMapping, old_size: [f32; 2], new_size: [f32; 2]) {
        let page_size = self.page_size_px(page_idx);
        let mut dirty = Vec::new();
        for (idx, overlay) in self.overlays.iter_mut().enumerate() {
            if overlay.page_idx != page_idx {
                continue;
            }
            let Some(binding) = overlay.surface_binding.as_ref().filter(|binding| binding.surface_uid == uid) else {
                continue;
            };
            if let Ok((transform, deform)) = placement_of(&source::rescale_binding(binding, old_size, new_size), mapping, overlay.size_px) {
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
                if let Ok((transform, deform)) = placement_of(&source::rescale_binding(binding, old_size, new_size), mapping, layer.image.size) {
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
            SurfaceDragKind::GridCorner(_) | SurfaceDragKind::Grid | SurfaceDragKind::GridRotate => SurfaceWrite::Grid(drag.grid),
            SurfaceDragKind::SourceVertex(_) | SurfaceDragKind::SourceCorner(_) | SurfaceDragKind::SourceSide(_) => SurfaceWrite::Source(SourceShape { points: drag.source, smooth: drag.smooth }),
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

/// Draws the selected layer's source where it is displayed, in the source colour (the blue family of
/// its handles, never the grid's orange): its shape polygon (a smooth source's flattened curve) on a
/// dark backing, and its bounding box dashed (the box the grid maps).
fn draw_source(painter: &egui::Painter, view: PageView, source_page: &[[f32; 2]]) {
    let points: Vec<Pos2> = source_page.iter().map(|p| scene_of(view, *p)).collect();
    if points.len() < 3 {
        return;
    }
    painter.add(egui::Shape::closed_line(points.clone(), Stroke::new(3.0, ms_theme::canvas::OUTLINE_BACKING)));
    painter.add(egui::Shape::closed_line(points, Stroke::new(1.5, ms_theme::canvas::SELECTION_HOVER)));
    if let Some(corners) = box_corners(source_page) {
        let mut closed: Vec<Pos2> = corners.iter().map(|p| scene_of(view, *p)).collect();
        closed.push(closed[0]);
        painter.extend(egui::Shape::dashed_line(&closed, Stroke::new(1.0, ms_theme::canvas::SELECTION_HOVER.gamma_multiply(0.7)), 4.0, 4.0));
    }
}

/// Draws one grid handle in the grid colour inside `rect`, shaped by its `look`.
fn draw_grid_handle(painter: &egui::Painter, rect: Rect, look: GridHandleLook) {
    let stroke = Stroke::new(1.0, ms_theme::canvas::CROP_HANDLE_STROKE);
    let fill = ms_theme::canvas::CROP_FRAME;
    match look {
        GridHandleLook::Vertex | GridHandleLook::OnSide => {
            let square = rect.shrink(if look == GridHandleLook::Vertex { 1.0 } else { 2.5 });
            painter.rect_filled(square, 1.0, fill);
            painter.rect_stroke(square, 1.0, stroke, egui::StrokeKind::Inside);
        }
        GridHandleLook::Ring => {
            painter.circle_filled(rect.center(), HANDLE_RADIUS_PX * 0.75, fill);
            painter.circle_stroke(rect.center(), HANDLE_RADIUS_PX * 0.75, stroke);
        }
        GridHandleLook::Centre => {
            let (c, r) = (rect.center(), HANDLE_RADIUS_PX);
            let diamond = vec![Pos2::new(c.x, c.y - r), Pos2::new(c.x + r, c.y), Pos2::new(c.x, c.y + r), Pos2::new(c.x - r, c.y)];
            painter.add(egui::Shape::convex_polygon(diamond, fill, stroke));
        }
    }
}

/// The grid lines of the selected layer as FLAT polylines over a source box of `uv_size` (flat
/// units), to be drawn through the mapping (`draw_flat_grid`): on a perspective layer
/// `GRID_DIVISIONS` + 1 lines of constant `u` and of constant `v` (two points each: a projected
/// straight line is straight); on a rectangle-grid layer the lattice's own lines (`cols` constant-`u`
/// and `rows` constant-`v` lines of `MESH_GRID_LINE_POINTS`, through the lattice handles, which sit at
/// uniform flat parameters); on a contour-grid layer the contour curve and each inner ring (closed,
/// `CONTOUR_RING_POINTS_PER_HANDLE` points per handle step, through the handles), then one spoke per
/// boundary handle to the centre (`CONTOUR_SPOKE_POINTS`) — drawn whatever the ring count, since
/// they show the warp inside the contour.
#[must_use]
pub(super) fn grid_lines_flat(grid: &SurfaceGrid, uv_size: [f32; 2]) -> Vec<Vec<[f32; 2]>> {
    match grid {
        SurfaceGrid::Quad(_) => box_lines_flat(uv_size, [GRID_DIVISIONS, GRID_DIVISIONS], GRID_LINE_POINTS),
        SurfaceGrid::Mesh(mesh) => box_lines_flat(uv_size, [mesh.cols.saturating_sub(1).max(1), mesh.rows.saturating_sub(1).max(1)], MESH_GRID_LINE_POINTS),
        SurfaceGrid::Contour(contour) => contour_lines_flat(&contour.layout(uv_size)),
    }
}

/// Lines of constant `u` across the width, then of constant `v` down the height, dividing a box of
/// `[w, h]` into `divisions` cells, `line_points` (>= 2) points each.
fn box_lines_flat([w, h]: [f32; 2], divisions: [usize; 2], line_points: usize) -> Vec<Vec<[f32; 2]>> {
    // Division and point counts are tiny (at most `MESH_MAX_SIDE` lines): the conversions are exact.
    let line = |from: [f32; 2], to: [f32; 2]| -> Vec<[f32; 2]> {
        (0..line_points)
            .map(|i| {
                let t = i as f32 / (line_points - 1) as f32;
                [from[0] + (to[0] - from[0]) * t, from[1] + (to[1] - from[1]) * t]
            })
            .collect()
    };
    let constant_u = (0..=divisions[0]).map(|k| {
        let f = k as f32 / divisions[0] as f32;
        line([f * w, 0.0], [f * w, h])
    });
    let constant_v = (0..=divisions[1]).map(|k| {
        let f = k as f32 / divisions[1] as f32;
        line([0.0, f * h], [w, f * h])
    });
    constant_u.chain(constant_v).collect()
}

/// The rings (the contour curve first, then each inner ring, each closed) and the spokes (one per
/// boundary handle, from the contour to the centre) of a contour layout, as flat polylines.
fn contour_lines_flat(layout: &ContourLayout) -> Vec<Vec<[f32; 2]>> {
    let ring_len = layout.ring_len();
    if ring_len == 0 {
        return Vec::new();
    }
    // Handle, ring and point counts are tiny (at most `CONTOUR_MAX_COUNT` handles): the conversions
    // are exact.
    let step = CONTOUR_RING_POINTS_PER_HANDLE as f32;
    let rings = (0..=layout.rings()).map(|ring| {
        let t = layout.ring_t(ring);
        // `0..=` closes the ring: the contour parameter wraps at `ring_len`.
        (0..=ring_len * CONTOUR_RING_POINTS_PER_HANDLE).map(|i| layout.flat_point(i as f32 / step, t)).collect::<Vec<_>>()
    });
    let spokes = (0..ring_len).map(|k| (0..CONTOUR_SPOKE_POINTS).map(|i| layout.flat_point(k as f32, i as f32 / (CONTOUR_SPOKE_POINTS - 1) as f32)).collect::<Vec<_>>());
    rings.chain(spokes).collect()
}

/// Draws the flat-space grid of the selected layer: every flat polyline of `lines`
/// (`grid_lines_flat`) through the mapping (the warp made visible), dashed in the faded grid colour
/// (the grid handles' orange); a line with a point beyond the mapping's horizon is skipped.
fn draw_flat_grid(painter: &egui::Painter, view: PageView, mapping: &SurfaceMapping, lines: &[Vec<[f32; 2]>]) {
    let stroke = Stroke::new(1.0, ms_theme::canvas::CROP_FRAME.gamma_multiply(0.6));
    for line in lines {
        let points: Option<Vec<Pos2>> = line.iter().map(|p| mapping.forward(*p).map(|p| scene_of(view, p))).collect();
        if let Some(points) = points {
            painter.extend(egui::Shape::dashed_line(&points, stroke, 4.0, 4.0));
        }
    }
}
