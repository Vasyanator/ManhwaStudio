/*
File: tab/mesh_geometry.rs

Purpose:
Geometry, hit-testing, and deform-mesh math for the typing tab's on-canvas
overlay editing (selection/handle drawing, quad/mesh sampling, pointer target
resolution, page/scene/UV conversions and clamping). No `self`, no state.

Main responsibilities:
- draw selection paths, transform/bend/frame/grid handles, and textured deform
  mesh wireframes;
- hit-test transform handles and classify pointer targets across text/raster
  overlays (`unified_topmost_pointer_target` compares by the composite owner's
  `ordering::composite_rank`; callers pass only items the composite plan keeps)
  and order the «Слои» panel rows (`order_unified_layer_rows`, the owner's
  `ordering::composite_plan` order reversed, so panel order == canvas order);
- sample and deform quad/mesh control points, and convert between page, scene,
  and UV coordinate spaces with clamping;
- layer-MOVE pure math shared by the pointer drag and the arrow nudge
  (`moved_center_from_base` / `moved_mesh_from_base` / `snapped_move_center_base` /
  `snapped_move_mesh_base`, `arrow_nudge_step_px`): apply a total delta to a session
  BASE, never to the live geometry. Behaviour lives in `tab/move_layer.rs`.
- centering-assist ("Помочь с центровкой") pure math: chosen-center mapping
  (`centering_chosen_center_page_px` incl. the affine + deform-mesh cases and the
  image/mean/median fallback), guide-frame corner positions
  (`centering_frame_corners_page_px`), and the opposite-corner-fixed corner-drag
  resize (`centering_frame_corner_drag`). Interaction/drawing live in `draw_page.rs`.

Key structures:
- PageView (Copy per-page page<->scene transform: page_idx + image_rect + zoom;
  methods wrap the free page_size_from_image_rect / scene_from_page_px /
  page_px_from_scene conversions)

Key enums:
- SampledHandleMode
- TypingPointerTarget
- TypingLayerRow

Notes:
Layer geometry is the shared owner's (`ms_models::layer_model::geometry`): the bilinear sampler
(`MeshGrid`; `sample_deform_mesh_page_px_for_size` and `sample_points_norm_bilinear` add only their
fallbacks and page clamp) and the quad homography expansion (`deform_mesh_from_quad` adds the UV clamp
and page scaling). `default_overlay_quad_scene` stays here as scene-space display math.
Extracted verbatim from `tab.rs`. Free fns and enums are `pub(super)` so `tab.rs`
and sibling submodules of `tab` can use them. `PageView` is
`pub(crate)` and re-exported by `tab.rs` so the sibling `mask.rs`
can name it. `use super::*;` pulls in the parent module's types and imports.
*/

use super::*;

/// Dark half of the width-guide dash pair (deep blue, visible on light backgrounds).
pub(super) const WIDTH_GUIDE_DASH_DARK: Color32 = Color32::from_rgb(0x1E, 0x3C, 0xB4);
/// Bright half of the width-guide dash pair (orange, visible on dark/mid-gray backgrounds).
pub(super) const WIDTH_GUIDE_DASH_BRIGHT: Color32 = Color32::from_rgb(0xFF, 0x96, 0x00);
/// Dark half of the centering-frame dash pair (deep purple, visible on light backgrounds).
pub(super) const CENTERING_FRAME_DASH_DARK: Color32 = Color32::from_rgb(0x78, 0x1E, 0xB4);
/// Bright half of the centering-frame dash pair (cyan, visible on dark/mid-gray backgrounds).
pub(super) const CENTERING_FRAME_DASH_BRIGHT: Color32 = Color32::from_rgb(0x00, 0xC8, 0xE6);

/// Draws `path` as an alternating two-color dashed polyline: `dark` dashes with the
/// `bright` dashes offset by exactly one dash length so they fill the gaps. Pairing a
/// dark and a bright color guarantees at least one of them contrasts on any page
/// background (white paper, black ink, gray screentones).
pub(super) fn draw_dashed_path_with_colors(
    painter: &egui::Painter,
    path: &[Pos2],
    dark: Color32,
    bright: Color32,
) {
    if path.len() < 2 {
        return;
    }
    let dash_length = 8.0;
    let gap_length = 6.0;
    let bright_offset = dash_length;
    let mut shapes = Vec::new();
    for segment in path.windows(2) {
        egui::Shape::dashed_line_many(
            segment,
            Stroke::new(2.0, dark),
            dash_length,
            gap_length,
            &mut shapes,
        );
        egui::Shape::dashed_line_many_with_offset(
            segment,
            Stroke::new(2.0, bright),
            &[dash_length],
            &[gap_length],
            bright_offset,
            &mut shapes,
        );
    }
    painter.extend(shapes);
}

/// Black-white variant of [`draw_dashed_path_with_colors`], reserved for the SELECTION
/// outline (the width guide and centering frame use their own color pairs so the three
/// dashed decorations stay tellable apart).
pub(super) fn draw_dashed_selection_path(painter: &egui::Painter, path: &[Pos2]) {
    draw_dashed_path_with_colors(painter, path, Color32::BLACK, Color32::WHITE);
}

/// Draws the dashed "specified width" guide line + "N px" label above a selected text overlay.
///
/// `render_width_px` is the layer's CONFIGURED width (source px, from `text_params.width_px`) and is
/// what the label prints. The line length is that width scaled to screen by
/// `display_scale_px_per_source_px` (= `zoom * user_scale`). The scale is deliberately taken from the
/// overlay's placement transform, NOT from its on-screen bounding box: a raster-rotated overlay's AABB
/// inflates with the rotation, which would stretch the guide and make it disagree with its own label.
/// The guide therefore always reflects the specified width regardless of raster rotation.
pub(super) fn draw_text_overlay_width_guide(
    painter: &egui::Painter,
    selection_bounds_rect: Rect,
    render_width_px: u32,
    display_scale_px_per_source_px: f32,
) {
    let guide_width = render_width_px.max(1) as f32 * display_scale_px_per_source_px.max(0.0);
    let half_width = guide_width.max(1.0) * 0.5;
    let center_x = selection_bounds_rect.center().x;
    let line_y = selection_bounds_rect.top() - TEXT_OVERLAY_WIDTH_GUIDE_GAP_PX;
    let left = Pos2::new(center_x - half_width, line_y);
    let right = Pos2::new(center_x + half_width, line_y);
    let tick_top_y = line_y - TEXT_OVERLAY_WIDTH_GUIDE_TICK_HALF_PX;
    let tick_bottom_y = line_y + TEXT_OVERLAY_WIDTH_GUIDE_TICK_HALF_PX;

    draw_dashed_path_with_colors(
        painter,
        &[
            Pos2::new(left.x, tick_top_y),
            Pos2::new(left.x, tick_bottom_y),
        ],
        WIDTH_GUIDE_DASH_DARK,
        WIDTH_GUIDE_DASH_BRIGHT,
    );
    draw_dashed_path_with_colors(
        painter,
        &[left, right],
        WIDTH_GUIDE_DASH_DARK,
        WIDTH_GUIDE_DASH_BRIGHT,
    );
    draw_dashed_path_with_colors(
        painter,
        &[
            Pos2::new(right.x, tick_top_y),
            Pos2::new(right.x, tick_bottom_y),
        ],
        WIDTH_GUIDE_DASH_DARK,
        WIDTH_GUIDE_DASH_BRIGHT,
    );

    let label = format!("{} px", render_width_px.max(1));
    let label_pos = Pos2::new(center_x, tick_top_y - TEXT_OVERLAY_WIDTH_GUIDE_LABEL_GAP_PX);
    let font_id = egui::FontId::proportional(13.0);
    painter.text(
        label_pos + Vec2::new(1.0, 1.0),
        egui::Align2::CENTER_BOTTOM,
        label.as_str(),
        font_id.clone(),
        Color32::BLACK,
    );
    painter.text(
        label_pos,
        egui::Align2::CENTER_BOTTOM,
        label,
        font_id,
        Color32::WHITE,
    );
}

/// Computes the new configured text width (source px) for a width-guide tick drag.
///
/// The guide is CENTERED on the overlay, so a single tick's screen-x offset (`pointer_dx_screen`,
/// current pointer x minus the drag-start x) changes the TOTAL width by twice its source-px
/// equivalent. `display_scale_px_per_source_px` (= `zoom * user_scale`) converts screen px to source
/// px. `right` is the dragged tick: the right tick widens on a positive (rightward) offset, the left
/// tick is mirrored. The result is clamped to
/// [`TEXT_OVERLAY_WIDTH_MIN_PX`, `TEXT_OVERLAY_WIDTH_MAX_PX`].
pub(super) fn width_from_guide_drag(
    start_width_px: u32,
    right: bool,
    pointer_dx_screen: f32,
    display_scale_px_per_source_px: f32,
) -> u32 {
    let sign = if right { 1.0 } else { -1.0 };
    let delta_source_px = pointer_dx_screen / display_scale_px_per_source_px.max(f32::EPSILON);
    (start_width_px as f32 + 2.0 * sign * delta_source_px)
        .round()
        .clamp(
            TEXT_OVERLAY_WIDTH_MIN_PX as f32,
            TEXT_OVERLAY_WIDTH_MAX_PX as f32,
        ) as u32
}

pub(super) fn mesh_boundary_path(mesh_scene: &[Pos2], cols: usize, rows: usize) -> Vec<Pos2> {
    if cols < 2 || rows < 2 || mesh_scene.len() != cols.saturating_mul(rows) {
        return Vec::new();
    }

    let idx = |col: usize, row: usize| -> usize { row * cols + col };
    let mut path = Vec::with_capacity(cols.saturating_mul(2) + rows.saturating_mul(2) + 1);

    for col in 0..cols {
        path.push(mesh_scene[idx(col, 0)]);
    }
    for row in 1..rows {
        path.push(mesh_scene[idx(cols - 1, row)]);
    }
    if rows > 1 {
        for col in (0..(cols - 1)).rev() {
            path.push(mesh_scene[idx(col, rows - 1)]);
        }
    }
    if cols > 1 {
        for row in (1..(rows - 1)).rev() {
            path.push(mesh_scene[idx(0, row)]);
        }
    }
    if let Some(first) = path.first().copied() {
        path.push(first);
    }
    path
}

pub(super) fn expand_selection_mesh_to_min_screen_side(
    mesh_scene: &[Pos2],
    cols: usize,
    rows: usize,
) -> Vec<Pos2> {
    if cols < 2 || rows < 2 || mesh_scene.len() != cols.saturating_mul(rows) {
        return mesh_scene.to_vec();
    }

    if cols == 2 && rows == 2 {
        return expand_quad_selection_mesh_to_min_screen_side(mesh_scene);
    }

    expand_axis_aligned_selection_mesh_to_min_screen_side(mesh_scene)
}

pub(super) fn expand_quad_selection_mesh_to_min_screen_side(mesh_scene: &[Pos2]) -> Vec<Pos2> {
    let quad = [mesh_scene[0], mesh_scene[1], mesh_scene[3], mesh_scene[2]];
    let width = ((quad[0].distance(quad[1]) + quad[3].distance(quad[2])) * 0.5).max(f32::EPSILON);
    let height = ((quad[0].distance(quad[3]) + quad[1].distance(quad[2])) * 0.5).max(f32::EPSILON);
    if width >= TEXT_OVERLAY_MIN_SELECTION_SIDE_SCREEN_PX
        && height >= TEXT_OVERLAY_MIN_SELECTION_SIDE_SCREEN_PX
    {
        return mesh_scene.to_vec();
    }

    let scale_x = (TEXT_OVERLAY_MIN_SELECTION_SIDE_SCREEN_PX / width).max(1.0);
    let scale_y = (TEXT_OVERLAY_MIN_SELECTION_SIDE_SCREEN_PX / height).max(1.0);
    let center = quad_center_scene(&quad);
    let top_axis = normalized_or_none(quad[1] - quad[0]);
    let left_axis = normalized_or_none(quad[3] - quad[0]);
    let (Some(x_axis), Some(y_axis)) = (top_axis, left_axis) else {
        return expand_axis_aligned_selection_mesh_to_min_screen_side(mesh_scene);
    };

    mesh_scene
        .iter()
        .map(|point| {
            let delta = *point - center;
            center + x_axis * delta.dot(x_axis) * scale_x + y_axis * delta.dot(y_axis) * scale_y
        })
        .collect()
}

pub(super) fn expand_axis_aligned_selection_mesh_to_min_screen_side(mesh_scene: &[Pos2]) -> Vec<Pos2> {
    let bounds = deform_mesh_bounds(mesh_scene);
    if !bounds.is_positive() {
        return mesh_scene.to_vec();
    }
    let width = bounds.width().max(f32::EPSILON);
    let height = bounds.height().max(f32::EPSILON);
    if width >= TEXT_OVERLAY_MIN_SELECTION_SIDE_SCREEN_PX
        && height >= TEXT_OVERLAY_MIN_SELECTION_SIDE_SCREEN_PX
    {
        return mesh_scene.to_vec();
    }

    let center = bounds.center();
    let scale_x = (TEXT_OVERLAY_MIN_SELECTION_SIDE_SCREEN_PX / width).max(1.0);
    let scale_y = (TEXT_OVERLAY_MIN_SELECTION_SIDE_SCREEN_PX / height).max(1.0);
    mesh_scene
        .iter()
        .map(|point| {
            Pos2::new(
                center.x + (point.x - center.x) * scale_x,
                center.y + (point.y - center.y) * scale_y,
            )
        })
        .collect()
}

pub(super) fn normalized_or_none(vector: Vec2) -> Option<Vec2> {
    let len = vector.length();
    if len <= f32::EPSILON {
        None
    } else {
        Some(vector / len)
    }
}

pub(super) fn draw_perspective_handles(painter: &egui::Painter, quad: &[Pos2; 4]) {
    for corner in quad {
        painter.circle_filled(
            *corner,
            TEXT_OVERLAY_TRANSFORM_HANDLE_RADIUS_PX,
            Color32::from_rgba_unmultiplied(255, 80, 80, 230),
        );
        painter.circle_stroke(
            *corner,
            TEXT_OVERLAY_TRANSFORM_HANDLE_RADIUS_PX,
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(0, 0, 0, 200)),
        );
    }
}

pub(super) fn draw_bend_handles(painter: &egui::Painter, mesh_scene: &[Pos2], cols: usize, rows: usize) {
    for handle_idx in 0..bend_handle_count() {
        let Some((surface_col, surface_row)) = bend_handle_surface_coord(handle_idx, cols, rows)
        else {
            continue;
        };
        let point = mesh_scene[surface_row * cols + surface_col];
        painter.circle_filled(
            point,
            TEXT_OVERLAY_BEND_HANDLE_RADIUS_PX,
            Color32::from_rgba_unmultiplied(255, 110, 110, 215),
        );
        painter.circle_stroke(
            point,
            TEXT_OVERLAY_BEND_HANDLE_RADIUS_PX,
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(0, 0, 0, 180)),
        );
    }
}

pub(super) fn draw_frame_handles(
    painter: &egui::Painter,
    mesh_scene: &[Pos2],
    cols: usize,
    rows: usize,
    side_points: usize,
) {
    for handle_idx in 0..frame_handle_count(side_points) {
        let Some((surface_col, surface_row)) =
            frame_handle_surface_coord(handle_idx, side_points, cols, rows)
        else {
            continue;
        };
        let point = mesh_scene[surface_row * cols + surface_col];
        painter.circle_filled(
            point,
            TEXT_OVERLAY_FRAME_HANDLE_RADIUS_PX,
            Color32::from_rgba_unmultiplied(255, 140, 110, 220),
        );
        painter.circle_stroke(
            point,
            TEXT_OVERLAY_FRAME_HANDLE_RADIUS_PX,
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(0, 0, 0, 180)),
        );
    }
}

pub(super) fn draw_grid_handles(
    painter: &egui::Painter,
    mesh_scene: &[Pos2],
    cols: usize,
    rows: usize,
    side_points: usize,
) {
    for handle_idx in 0..grid_handle_count(side_points) {
        let Some((surface_col, surface_row)) =
            grid_handle_surface_coord(handle_idx, side_points, cols, rows)
        else {
            continue;
        };
        let point = mesh_scene[surface_row * cols + surface_col];
        painter.circle_filled(
            point,
            TEXT_OVERLAY_FRAME_HANDLE_RADIUS_PX,
            Color32::from_rgba_unmultiplied(255, 180, 110, 225),
        );
        painter.circle_stroke(
            point,
            TEXT_OVERLAY_FRAME_HANDLE_RADIUS_PX,
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(0, 0, 0, 180)),
        );
    }
}

/// The four scene-space corners of a raster layer's image quad (top-left, top-right, bottom-right,
/// bottom-left), from its `TransformRec` (center page px, uniform scale, rotation radians). Mirrors
/// the corner math in `draw_one_raster_layer`.
pub(super) fn raster_quad_scene(
    transform: &ms_models::layer_model::manifest::TransformRec,
    size: [usize; 2],
    view: PageView,
) -> [Pos2; 4] {
    let (sin_a, cos_a) = transform.rotation.sin_cos();
    let hw = size[0] as f32 * 0.5 * transform.scale;
    let hh = size[1] as f32 * 0.5 * transform.scale;
    let corners = [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)];
    let mut quad = [Pos2::ZERO; 4];
    for (i, (dx, dy)) in corners.iter().enumerate() {
        let rx = dx * cos_a - dy * sin_a;
        let ry = dx * sin_a + dy * cos_a;
        quad[i] = view.scene_from_page_px([transform.cx + rx, transform.cy + ry]);
    }
    quad
}

/// The 4 corner scene points of a deform mesh grid (TL, TR, BR, BL), for perspective-handle drag.
pub(super) fn deform_mesh_corners_scene(
    deform: &ms_models::layer_model::manifest::DeformRec,
    view: PageView,
) -> Option<[Pos2; 4]> {
    let (c, r) = (deform.cols, deform.rows);
    if c < 2 || r < 2 || deform.points_px.len() != c * r {
        return None;
    }
    let at = |col: usize, row: usize| view.scene_from_page_px(deform.points_px[row * c + col]);
    Some([at(0, 0), at(c - 1, 0), at(c - 1, r - 1), at(0, r - 1)])
}

/// All scene points of a deform mesh grid (row-major), for drawing the wireframe.
pub(super) fn deform_mesh_scene_points(
    deform: &ms_models::layer_model::manifest::DeformRec,
    view: PageView,
) -> Vec<Pos2> {
    deform
        .points_px
        .iter()
        .map(|p| view.scene_from_page_px(*p))
        .collect()
}

/// Draws a deform mesh's grid lines (row + column segments) — the wireframe shown while a raster is in
/// perspective transform mode.
pub(super) fn draw_textured_deform_mesh_wire(painter: &egui::Painter, mesh_scene: &[Pos2], cols: usize, rows: usize) {
    if cols < 2 || rows < 2 || mesh_scene.len() != cols * rows {
        return;
    }
    let stroke = Stroke::new(1.0, Color32::from_rgba_unmultiplied(90, 185, 255, 170));
    let at = |c: usize, r: usize| mesh_scene[r * cols + c];
    for r in 0..rows {
        for c in 0..cols {
            if c + 1 < cols {
                painter.line_segment([at(c, r), at(c + 1, r)], stroke);
            }
            if r + 1 < rows {
                painter.line_segment([at(c, r), at(c, r + 1)], stroke);
            }
        }
    }
}

/// Pushes the rotation handle OUT along its own corner->handle direction until its center is
/// at least `clearance` away from every obstacle point (the centering-frame corner handles) —
/// the rotation handle is the one that yields, so the two handle sets never overlap. Exact
/// single pass: each obstacle's `< clearance` zone cuts a ray-parameter interval
/// (circle-ray intersection); walking `t` forward past every interval containing it lands on
/// the nearest clear spot. A degenerate direction falls back to +X.
pub(super) fn push_rotation_handle_clear(
    corner: Pos2,
    handle: Pos2,
    obstacles: &[Pos2],
    clearance: f32,
) -> Pos2 {
    let raw_dir = handle - corner;
    let dir = if raw_dir.length_sq() <= f32::EPSILON {
        Vec2::new(1.0, 0.0)
    } else {
        raw_dir.normalized()
    };
    let mut intervals: Vec<(f32, f32)> = obstacles
        .iter()
        .filter_map(|obstacle| {
            let rel = *obstacle - handle;
            let along = rel.dot(dir);
            let perp_sq = (rel.length_sq() - along * along).max(0.0);
            let half_sq = clearance * clearance - perp_sq;
            if half_sq <= 0.0 {
                // The ray never comes closer than `clearance` to this obstacle.
                return None;
            }
            let half = half_sq.sqrt();
            Some((along - half, along + half))
        })
        .collect();
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut t = 0.0f32;
    for (start, end) in intervals {
        // Sorted by start, so one forward pass resolves the union of overlapping intervals.
        if start <= t && t < end {
            t = end;
        }
    }
    handle + dir * t
}

pub(super) fn draw_rotation_handle(painter: &egui::Painter, quad: &[Pos2; 4], image_rect: Rect) {
    let (corner, handle) = rotation_handle_scene_with_corner(quad, image_rect);
    draw_rotation_handle_at(painter, corner, handle);
}

/// Paints the rotation handle at a precomputed position (the text-overlay pass adjusts
/// `handle` away from the centering-frame corner handles before drawing).
pub(super) fn draw_rotation_handle_at(painter: &egui::Painter, corner: Pos2, handle: Pos2) {
    painter.line_segment(
        [corner, handle],
        Stroke::new(2.0, Color32::from_rgba_unmultiplied(0, 0, 0, 180)),
    );
    painter.circle_filled(
        handle,
        TEXT_OVERLAY_ROTATE_HANDLE_RADIUS_PX,
        Color32::from_rgba_unmultiplied(90, 185, 255, 235),
    );
    painter.circle_stroke(
        handle,
        TEXT_OVERLAY_ROTATE_HANDLE_RADIUS_PX,
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(0, 0, 0, 210)),
    );
}

pub(super) fn draw_brush_preview(painter: &egui::Painter, center: Pos2, radius_px: f32) {
    painter.circle_stroke(
        center,
        radius_px.max(2.0),
        Stroke::new(1.5, Color32::from_rgba_unmultiplied(255, 215, 120, 220)),
    );
    painter.circle_stroke(
        center,
        3.0,
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 245, 210, 180)),
    );
}

pub(super) fn hit_test_transform_handle(pointer_scene: Pos2, quad_scene: &[Pos2; 4]) -> Option<usize> {
    for (idx, corner) in quad_scene.iter().enumerate() {
        if pointer_scene.distance(*corner) <= TEXT_OVERLAY_TRANSFORM_HANDLE_RADIUS_PX * 2.0 {
            return Some(idx);
        }
    }
    None
}

pub(super) fn hit_test_bend_handle(
    pointer_scene: Pos2,
    mesh_scene: &[Pos2],
    cols: usize,
    rows: usize,
) -> Option<usize> {
    for handle_idx in 0..bend_handle_count() {
        let Some((surface_col, surface_row)) = bend_handle_surface_coord(handle_idx, cols, rows)
        else {
            continue;
        };
        let point_idx = surface_row * cols + surface_col;
        if pointer_scene.distance(mesh_scene[point_idx]) <= TEXT_OVERLAY_BEND_HANDLE_RADIUS_PX * 2.0
        {
            return Some(handle_idx);
        }
    }
    None
}

pub(super) fn hit_test_frame_handle(
    pointer_scene: Pos2,
    mesh_scene: &[Pos2],
    cols: usize,
    rows: usize,
    side_points: usize,
) -> Option<usize> {
    for handle_idx in 0..frame_handle_count(side_points) {
        let Some((surface_col, surface_row)) =
            frame_handle_surface_coord(handle_idx, side_points, cols, rows)
        else {
            continue;
        };
        let point_idx = surface_row * cols + surface_col;
        if pointer_scene.distance(mesh_scene[point_idx])
            <= TEXT_OVERLAY_FRAME_HANDLE_RADIUS_PX * 2.0
        {
            return Some(handle_idx);
        }
    }
    None
}

pub(super) fn hit_test_grid_handle(
    pointer_scene: Pos2,
    mesh_scene: &[Pos2],
    cols: usize,
    rows: usize,
    side_points: usize,
) -> Option<usize> {
    for handle_idx in 0..grid_handle_count(side_points) {
        let Some((surface_col, surface_row)) =
            grid_handle_surface_coord(handle_idx, side_points, cols, rows)
        else {
            continue;
        };
        let point_idx = surface_row * cols + surface_col;
        if pointer_scene.distance(mesh_scene[point_idx])
            <= TEXT_OVERLAY_FRAME_HANDLE_RADIUS_PX * 2.0
        {
            return Some(handle_idx);
        }
    }
    None
}

pub(super) fn bend_handle_count() -> usize {
    TEXT_OVERLAY_BEND_HANDLE_COLS
        .saturating_sub(2)
        .saturating_mul(TEXT_OVERLAY_BEND_HANDLE_ROWS.saturating_sub(2))
}

pub(super) fn frame_handle_count(side_points: usize) -> usize {
    if side_points < 3 {
        0
    } else {
        side_points.saturating_sub(1).saturating_mul(4)
    }
}

pub(super) fn grid_handle_count(side_points: usize) -> usize {
    if side_points < 2 {
        0
    } else {
        side_points.saturating_mul(side_points)
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum SampledHandleMode {
    Frame,
    Grid,
}

pub(super) fn bend_handle_surface_coord(
    handle_idx: usize,
    surface_cols: usize,
    surface_rows: usize,
) -> Option<(usize, usize)> {
    if surface_cols < 3
        || surface_rows < 3
        || TEXT_OVERLAY_BEND_HANDLE_COLS < 3
        || TEXT_OVERLAY_BEND_HANDLE_ROWS < 3
    {
        return None;
    }
    let handle_cols = TEXT_OVERLAY_BEND_HANDLE_COLS - 2;
    let handle_rows = TEXT_OVERLAY_BEND_HANDLE_ROWS - 2;
    if handle_idx >= handle_cols.saturating_mul(handle_rows) {
        return None;
    }
    let handle_row = handle_idx / handle_cols + 1;
    let handle_col = handle_idx % handle_cols + 1;
    Some((
        sample_control_axis_to_surface(handle_col, TEXT_OVERLAY_BEND_HANDLE_COLS, surface_cols),
        sample_control_axis_to_surface(handle_row, TEXT_OVERLAY_BEND_HANDLE_ROWS, surface_rows),
    ))
}

pub(super) fn frame_handle_surface_coord(
    handle_idx: usize,
    side_points: usize,
    surface_cols: usize,
    surface_rows: usize,
) -> Option<(usize, usize)> {
    if side_points < 3 || surface_cols < 2 || surface_rows < 2 {
        return None;
    }

    let side_points = side_points.min(surface_cols.min(surface_rows));
    let top_count = side_points;
    let right_count = side_points - 1;
    let bottom_count = side_points - 1;
    let left_count = side_points - 2;
    let total = top_count + right_count + bottom_count + left_count;
    if handle_idx >= total {
        return None;
    }

    if handle_idx < top_count {
        return Some((
            sample_control_axis_to_surface(handle_idx, side_points, surface_cols),
            0,
        ));
    }
    let idx = handle_idx - top_count;
    if idx < right_count {
        return Some((
            surface_cols - 1,
            sample_control_axis_to_surface(idx + 1, side_points, surface_rows),
        ));
    }
    let idx = idx - right_count;
    if idx < bottom_count {
        return Some((
            sample_control_axis_to_surface(side_points - 2 - idx, side_points, surface_cols),
            surface_rows - 1,
        ));
    }
    let idx = idx - bottom_count;
    if idx < left_count {
        return Some((
            0,
            sample_control_axis_to_surface(side_points - 2 - idx, side_points, surface_rows),
        ));
    }
    None
}

pub(super) fn grid_handle_surface_coord(
    handle_idx: usize,
    side_points: usize,
    surface_cols: usize,
    surface_rows: usize,
) -> Option<(usize, usize)> {
    if side_points < 2 || surface_cols < 2 || surface_rows < 2 {
        return None;
    }
    let side_points = side_points.min(surface_cols.min(surface_rows));
    let total = side_points.saturating_mul(side_points);
    if handle_idx >= total {
        return None;
    }
    let row = handle_idx / side_points;
    let col = handle_idx % side_points;
    Some((
        sample_control_axis_to_surface(col, side_points, surface_cols),
        sample_control_axis_to_surface(row, side_points, surface_rows),
    ))
}

pub(super) fn is_frame_handle_surface_point(
    col: usize,
    row: usize,
    side_points: usize,
    surface_cols: usize,
    surface_rows: usize,
) -> bool {
    (0..frame_handle_count(side_points)).any(|handle_idx| {
        frame_handle_surface_coord(handle_idx, side_points, surface_cols, surface_rows)
            .is_some_and(|coord| coord == (col, row))
    })
}

pub(super) fn is_grid_handle_surface_point(
    col: usize,
    row: usize,
    side_points: usize,
    surface_cols: usize,
    surface_rows: usize,
) -> bool {
    (0..grid_handle_count(side_points)).any(|handle_idx| {
        grid_handle_surface_coord(handle_idx, side_points, surface_cols, surface_rows)
            .is_some_and(|coord| coord == (col, row))
    })
}

pub(super) fn sampled_handle_surface_coord(
    mode: SampledHandleMode,
    handle_idx: usize,
    side_points: usize,
    surface_cols: usize,
    surface_rows: usize,
) -> Option<(usize, usize)> {
    match mode {
        SampledHandleMode::Frame => {
            frame_handle_surface_coord(handle_idx, side_points, surface_cols, surface_rows)
        }
        SampledHandleMode::Grid => {
            grid_handle_surface_coord(handle_idx, side_points, surface_cols, surface_rows)
        }
    }
}

pub(super) fn is_sampled_handle_surface_point(
    mode: SampledHandleMode,
    col: usize,
    row: usize,
    side_points: usize,
    surface_cols: usize,
    surface_rows: usize,
) -> bool {
    match mode {
        SampledHandleMode::Frame => {
            is_frame_handle_surface_point(col, row, side_points, surface_cols, surface_rows)
        }
        SampledHandleMode::Grid => {
            is_grid_handle_surface_point(col, row, side_points, surface_cols, surface_rows)
        }
    }
}

pub(super) fn sample_control_axis_to_surface(
    control_idx: usize,
    control_count: usize,
    surface_count: usize,
) -> usize {
    if control_count <= 1 || surface_count <= 1 {
        return 0;
    }
    (((surface_count - 1) as f32 * control_idx as f32) / (control_count - 1) as f32)
        .round()
        .clamp(0.0, (surface_count - 1) as f32) as usize
}

/// Paints a `cols`x`rows` textured deform-mesh quad grid into `painter`.
///
/// `mesh_scene` holds the scene-space vertex positions in row-major order and
/// must have exactly `cols * rows` entries; UVs are assigned uniformly across
/// `[0,1]`. `tint` is a PREMULTIPLIED per-vertex color multiplied into the
/// sampled texel: pass `Color32::WHITE` for unchanged opaque rendering, or a
/// premultiplied white with reduced alpha (`Color32::from_white_alpha`) to fade
/// the whole quad. Does nothing when the grid is degenerate (`cols < 2`,
/// `rows < 2`, or the vertex count mismatches).
pub(super) fn draw_textured_deform_mesh(
    painter: &egui::Painter,
    texture_id: egui::TextureId,
    mesh_scene: &[Pos2],
    cols: usize,
    rows: usize,
    tint: Color32,
) {
    if let Some(mesh) = build_textured_deform_mesh(texture_id, mesh_scene, cols, rows, tint) {
        painter.add(egui::Shape::mesh(mesh));
    }
}

/// Builds the row-major `cols`x`rows` textured deform-mesh quad grid.
///
/// See `draw_textured_deform_mesh` for the parameter contract. Returns `None`
/// when the grid is degenerate (`cols < 2`, `rows < 2`, or `mesh_scene.len()`
/// does not equal `cols * rows`); otherwise every emitted vertex carries `tint`.
fn build_textured_deform_mesh(
    texture_id: egui::TextureId,
    mesh_scene: &[Pos2],
    cols: usize,
    rows: usize,
    tint: Color32,
) -> Option<Mesh> {
    if cols < 2 || rows < 2 || mesh_scene.len() != cols.saturating_mul(rows) {
        return None;
    }

    let mut mesh = Mesh::with_texture(texture_id);
    mesh.reserve_vertices(mesh_scene.len());
    mesh.reserve_triangles((cols - 1) * (rows - 1) * 2);

    for row in 0..rows {
        let t = row as f32 / (rows - 1) as f32;
        for col in 0..cols {
            let s = col as f32 / (cols - 1) as f32;
            mesh.vertices.push(egui::epaint::Vertex {
                pos: mesh_scene[row * cols + col],
                uv: Pos2::new(s, t),
                color: tint,
            });
        }
    }

    for row in 0..(rows - 1) {
        for col in 0..(cols - 1) {
            let i0 = (row * cols + col) as u32;
            let i1 = i0 + 1;
            let i2 = ((row + 1) * cols + col) as u32;
            let i3 = i2 + 1;
            mesh.add_triangle(i0, i1, i2);
            mesh.add_triangle(i2, i1, i3);
        }
    }

    Some(mesh)
}

/// Test fixture: a `cols × rows` control grid (row-major, page px) over the box `origin + size`,
/// bowed downward in the middle (a parabola in `tu`) so a resample to another density moves its
/// interior points. Every coordinate is a multiple of 1/64 (exact in f32 and through JSON).
#[cfg(test)]
pub(super) fn bowed_grid_points(cols: usize, rows: usize, origin: [f32; 2], size: [f32; 2]) -> Vec<[f32; 2]> {
    let mut points = Vec::with_capacity(cols * rows);
    for row in 0..rows {
        for col in 0..cols {
            let tu = col as f32 / (cols - 1) as f32;
            let tv = row as f32 / (rows - 1) as f32;
            let bow = 4.0 * tu * (1.0 - tu) * size[1] * 0.25;
            let quantize = |v: f32| (v * 64.0).round() / 64.0;
            points.push([quantize(origin[0] + size[0] * tu), quantize(origin[1] + size[1] * tv + bow)]);
        }
    }
    points
}

#[cfg(test)]
mod mesh_tint_tests {
    use super::*;

    /// The egui triangle mesh of a stored mesh is built at the STORED density (B4: no resample on
    /// load or draw): a 33×33 grid yields 33×33 vertices at the grid's own positions with the layer
    /// UV `(col / 32, row / 32)`, and two triangles per cell.
    #[test]
    fn build_textured_deform_mesh_draws_a_dense_grid_at_its_own_density() {
        let (cols, rows) = (33usize, 33usize);
        let scene: Vec<Pos2> = bowed_grid_points(cols, rows, [10.0, 20.0], [320.0, 160.0])
            .into_iter()
            .map(|p| Pos2::new(p[0], p[1]))
            .collect();
        let mesh = build_textured_deform_mesh(egui::TextureId::default(), &scene, cols, rows, Color32::WHITE)
            .expect("a 33x33 grid is non-degenerate");
        assert_eq!(mesh.vertices.len(), cols * rows);
        assert_eq!(mesh.indices.len(), (cols - 1) * (rows - 1) * 2 * 3);
        for (col, row) in [(0usize, 0usize), (32, 0), (16, 16), (7, 25), (32, 32)] {
            let vertex = mesh.vertices[row * cols + col];
            assert_eq!(vertex.pos, scene[row * cols + col], "({col}, {row}) position");
            assert_eq!(vertex.uv, Pos2::new(col as f32 / 32.0, row as f32 / 32.0), "({col}, {row}) uv");
        }
    }

    #[test]
    fn build_textured_deform_mesh_applies_tint_to_every_vertex() {
        let scene = [
            Pos2::new(0.0, 0.0),
            Pos2::new(1.0, 0.0),
            Pos2::new(0.0, 1.0),
            Pos2::new(1.0, 1.0),
        ];
        let tint = Color32::from_white_alpha(128);
        let mesh = build_textured_deform_mesh(egui::TextureId::default(), &scene, 2, 2, tint)
            .expect("2x2 grid is non-degenerate");
        assert_eq!(mesh.vertices.len(), 4);
        assert!(mesh.vertices.iter().all(|v| v.color == tint));
    }

    #[test]
    fn build_textured_deform_mesh_rejects_degenerate_grid() {
        let scene = [Pos2::new(0.0, 0.0)];
        assert!(
            build_textured_deform_mesh(egui::TextureId::default(), &scene, 1, 1, Color32::WHITE)
                .is_none()
        );
    }
}

pub(super) fn bilinear_quad_point(quad: [Pos2; 4], s: f32, t: f32) -> Pos2 {
    let top = quad[0].lerp(quad[1], s);
    let bottom = quad[3].lerp(quad[2], s);
    top.lerp(bottom, t)
}

pub(super) fn point_in_quad(point: Pos2, quad: &[Pos2; 4]) -> bool {
    point_in_triangle(point, quad[0], quad[1], quad[2])
        || point_in_triangle(point, quad[0], quad[2], quad[3])
}

pub(super) fn point_in_triangle(point: Pos2, a: Pos2, b: Pos2, c: Pos2) -> bool {
    fn edge_sign(p: Pos2, p1: Pos2, p2: Pos2) -> f32 {
        (p.x - p2.x) * (p1.y - p2.y) - (p1.x - p2.x) * (p.y - p2.y)
    }

    let d1 = edge_sign(point, a, b);
    let d2 = edge_sign(point, b, c);
    let d3 = edge_sign(point, c, a);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos)
}

pub(super) fn segment_intersects_quad(start: Pos2, end: Pos2, quad: &[Pos2; 4]) -> bool {
    if point_in_quad(start, quad) || point_in_quad(end, quad) {
        return true;
    }
    for edge_idx in 0..4 {
        let edge_start = quad[edge_idx];
        let edge_end = quad[(edge_idx + 1) % 4];
        if line_segments_intersect(start, end, edge_start, edge_end) {
            return true;
        }
    }
    false
}

pub(super) fn quads_intersect(a: &[Pos2; 4], b: &[Pos2; 4]) -> bool {
    if !quad_bounds(a).intersects(quad_bounds(b)) {
        return false;
    }
    if a.iter().any(|point| point_in_quad(*point, b))
        || b.iter().any(|point| point_in_quad(*point, a))
    {
        return true;
    }
    for a_idx in 0..4 {
        let a_start = a[a_idx];
        let a_end = a[(a_idx + 1) % 4];
        for b_idx in 0..4 {
            let b_start = b[b_idx];
            let b_end = b[(b_idx + 1) % 4];
            if line_segments_intersect(a_start, a_end, b_start, b_end) {
                return true;
            }
        }
    }
    false
}

pub(super) fn line_segments_intersect(a1: Pos2, a2: Pos2, b1: Pos2, b2: Pos2) -> bool {
    const EPS: f32 = 0.001;

    fn cross(origin: Pos2, a: Pos2, b: Pos2) -> f32 {
        (a.x - origin.x) * (b.y - origin.y) - (a.y - origin.y) * (b.x - origin.x)
    }

    fn on_segment(a: Pos2, p: Pos2, b: Pos2) -> bool {
        p.x >= a.x.min(b.x) - EPS
            && p.x <= a.x.max(b.x) + EPS
            && p.y >= a.y.min(b.y) - EPS
            && p.y <= a.y.max(b.y) + EPS
    }

    let d1 = cross(a1, a2, b1);
    let d2 = cross(a1, a2, b2);
    let d3 = cross(b1, b2, a1);
    let d4 = cross(b1, b2, a2);

    if ((d1 > EPS && d2 < -EPS) || (d1 < -EPS && d2 > EPS))
        && ((d3 > EPS && d4 < -EPS) || (d3 < -EPS && d4 > EPS))
    {
        return true;
    }

    (d1.abs() <= EPS && on_segment(a1, b1, a2))
        || (d2.abs() <= EPS && on_segment(a1, b2, a2))
        || (d3.abs() <= EPS && on_segment(b1, a1, b2))
        || (d4.abs() <= EPS && on_segment(b1, a2, b2))
}

pub(super) fn quad_bounds(quad: &[Pos2; 4]) -> Rect {
    let mut min_x = quad[0].x;
    let mut min_y = quad[0].y;
    let mut max_x = quad[0].x;
    let mut max_y = quad[0].y;
    for point in quad.iter().skip(1) {
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    Rect::from_min_max(Pos2::new(min_x, min_y), Pos2::new(max_x, max_y))
}

pub(super) fn quad_center_scene(quad: &[Pos2; 4]) -> Pos2 {
    let (sum_x, sum_y) = quad.iter().fold((0.0f32, 0.0f32), |(acc_x, acc_y), p| {
        (acc_x + p.x, acc_y + p.y)
    });
    Pos2::new(sum_x / 4.0, sum_y / 4.0)
}

pub(super) fn rotation_handle_scene_with_corner(quad: &[Pos2; 4], image_rect: Rect) -> (Pos2, Pos2) {
    let corner_idx = select_rotation_handle_corner(quad, image_rect);
    let corner = quad[corner_idx];
    let center = quad_center_scene(quad);
    let dir = corner - center;
    let len_sq = dir.length_sq();
    if len_sq <= f32::EPSILON {
        return (
            corner,
            corner + Vec2::new(TEXT_OVERLAY_ROTATE_HANDLE_OFFSET_PX, 0.0),
        );
    }
    (
        corner,
        corner + dir / len_sq.sqrt() * TEXT_OVERLAY_ROTATE_HANDLE_OFFSET_PX,
    )
}

/// Finds the TOPMOST raster (last in `entries`, which are bottom-to-top) under `pointer`, SKIPPING the
/// currently-selected idx so the normal-mode interaction never creates a second response for the
/// selected raster (egui duplicate-Id). A raster is "under" the pointer if the point is inside its quad
/// OR within the rotate-handle radius. Returns `(idx, quad, center, on_rotate)`. Pure (geometry only),
/// so it is unit-testable. `excluded` (the selected idx) is skipped; pass `None` to consider every entry.
pub(super) fn topmost_raster_target(
    entries: &[(usize, [Pos2; 4], Pos2)],
    pointer: Option<Pos2>,
    image_rect: Rect,
    excluded: Option<usize>,
) -> Option<(usize, [Pos2; 4], Pos2, bool)> {
    let p = pointer?;
    entries.iter().rev().find_map(|(idx, quad, center)| {
        if excluded == Some(*idx) {
            return None;
        }
        let (_, handle) = rotation_handle_scene_with_corner(quad, image_rect);
        let on_rotate = p.distance(handle) <= TEXT_OVERLAY_ROTATE_HANDLE_RADIUS_PX * 2.0;
        if point_in_quad(p, quad) || on_rotate {
            Some((*idx, *quad, *center, on_rotate))
        } else {
            None
        }
    })
}

/// Which kind of layer the pointer should interact with when a text overlay and a raster overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TypingPointerTarget {
    Overlay,
    Raster,
    None,
}

/// Picks the TOPMOST item (text overlay vs raster) under the pointer by the composite plan's sort key,
/// so the click goes to whatever is drawn on top — matching the canvas fill pass exactly. `overlay_z` /
/// `raster_z` are the band-Z of the topmost overlay / raster under the pointer AMONG THE ITEMS THE
/// COMPOSITE PLAN KEEPS (else `None`): the callers skip omitted items (`topmost_overlay_at` per overlay,
/// `composited_raster_flags` for rasters), so a hidden or hidden-group item never wins here. The two are
/// compared by `ordering::composite_rank`, under which a text ranks above a raster at an equal band-Z,
/// so ties go to the OVERLAY. Pure, so it is unit-testable.
pub(super) fn unified_topmost_pointer_target(
    overlay_z: Option<u32>,
    raster_z: Option<u32>,
) -> TypingPointerTarget {
    use ms_models::layer_model::ordering::{CompositeKind, composite_rank};
    match (overlay_z, raster_z) {
        (Some(oz), Some(rz)) => {
            if composite_rank(oz, CompositeKind::Text) > composite_rank(rz, CompositeKind::Raster) {
                TypingPointerTarget::Overlay
            } else {
                TypingPointerTarget::Raster
            }
        }
        (Some(_), None) => TypingPointerTarget::Overlay,
        (None, Some(_)) => TypingPointerTarget::Raster,
        (None, None) => TypingPointerTarget::None,
    }
}

/// How many text-preview characters fit in a text row's available label width, with a floor of
/// `LAYERS_PANEL_MIN_PREVIEW_CHARS`. `available_px` is the row width left for the preview text (panel
/// content width minus the fixed row overhead — buttons, `Текст (…)` wrapper, spacing); `char_px` is a
/// representative glyph width. Wider panel → more chars before the dots; never below the min. Pure.
pub(super) fn preview_char_budget(available_px: f32, char_px: f32) -> usize {
    if char_px <= 0.0 || !available_px.is_finite() {
        return LAYERS_PANEL_MIN_PREVIEW_CHARS;
    }
    let fits = (available_px / char_px).floor();
    let fits = if fits.is_finite() && fits > 0.0 { fits as usize } else { 0 };
    fits.max(LAYERS_PANEL_MIN_PREVIEW_CHARS)
}

/// Builds the `{preview}` shown inside a text row's `Текст ({preview})` label.
///
/// - Takes the first `max_chars` CHARACTERS (Unicode `chars()`, NOT bytes — text is Cyrillic) of `text`
///   after trimming leading whitespace. `max_chars` grows with the panel width (min 5).
/// - Ensures the run of trailing "dot-equivalents" is AT LEAST 3, accounting for dots already present:
///   a regular dot `.` counts 1, the single ellipsis char `…` (U+2026) counts 3. Trailing dots are
///   counted from the end of the prefix until the first non-dot char; then `max(0, 3 - count)` regular
///   dots are appended.
/// - Empty (after trim) → `""` (the caller then shows just `Текст`, no parentheses).
///
/// Crate-visible so other tabs (e.g. the PS editor layers panel) reuse the SAME preview logic.
pub fn text_preview_label(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut prefix: String = trimmed.chars().take(max_chars).collect();
    // Count trailing dot-equivalents (regular dot = 1, ellipsis = 3), stopping at the first non-dot.
    let mut existing = 0u32;
    for ch in prefix.chars().rev() {
        match ch {
            '.' => existing += 1,
            '…' => existing += 3,
            _ => break,
        }
    }
    let needed = 3u32.saturating_sub(existing);
    for _ in 0..needed {
        prefix.push('.');
    }
    prefix
}

/// One row in the unified "Слои страницы" list: a text/image overlay (index into `self.overlays`), a
/// raster (index into `raster_layers_by_page[page]`) or a transformation layer (index into the page's
/// projected transformation layers, `TypingTransformLayerState::page_surfaces`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TypingLayerRow {
    Overlay(usize),
    Raster(usize),
    Surface(usize),
}

/// Orders the page's layer rows for the «Слои» panel TOP-first, as exactly the canvas composite order
/// reversed. `rows` must come in the canvas fill pass's input order — rasters in cache order, then
/// overlays in overlay-index order — each with its composite key (`raster` uid / `text_composite_key`).
/// They enter the one owner, `ordering::composite_plan`, as order-only items (visible, opaque,
/// ungrouped), so band Z (uid-first), raster below overlay at an equal Z and later-input-on-top among
/// equal ranks decide exactly as on the canvas, while hidden / dimmed rows stay listed. Pure.
pub(super) fn order_unified_layer_rows(
    bands: &[ms_models::layer_model::ordering::Band],
    rows: &[(TypingLayerRow, ms_models::layer_model::ordering::CompositeKey<'_>)],
) -> Vec<TypingLayerRow> {
    use ms_models::layer_model::ordering::{CompositeItem, composite_plan};
    let items: Vec<CompositeItem<'_>> = rows
        .iter()
        .map(|(_, key)| CompositeItem {
            key: *key,
            group_uid: None,
            visible: true,
            opacity: 1.0,
        })
        .collect();
    // Every item is visible, opaque and ungrouped, so the plan omits none; it is bottom-to-top.
    composite_plan(bands, &[], &items)
        .iter()
        .rev()
        .filter_map(|step| rows.get(step.item).map(|(row, _)| *row))
        .collect()
}

pub(super) fn select_rotation_handle_corner(quad: &[Pos2; 4], image_rect: Rect) -> usize {
    const ROTATION_HANDLE_CORNER_ORDER: [usize; 4] = [1, 0, 3, 2];

    for corner_idx in ROTATION_HANDLE_CORNER_ORDER {
        let handle = rotation_handle_scene_for_corner(quad, corner_idx);
        let handle_rect = Rect::from_center_size(
            handle,
            Vec2::splat(TEXT_OVERLAY_ROTATE_HANDLE_RADIUS_PX * 2.0),
        );
        if image_rect.contains_rect(handle_rect) {
            return corner_idx;
        }
    }

    1
}

pub(super) fn rotation_handle_scene_for_corner(quad: &[Pos2; 4], corner_idx: usize) -> Pos2 {
    let corner = quad[corner_idx];
    let center = quad_center_scene(quad);
    let dir = corner - center;
    let len_sq = dir.length_sq();
    if len_sq <= f32::EPSILON {
        return corner + Vec2::new(TEXT_OVERLAY_ROTATE_HANDLE_OFFSET_PX, 0.0);
    }
    corner + dir / len_sq.sqrt() * TEXT_OVERLAY_ROTATE_HANDLE_OFFSET_PX
}

pub(super) fn pointer_angle_rad(center: Pos2, pointer: Pos2) -> f32 {
    (pointer.y - center.y).atan2(pointer.x - center.x)
}

pub(super) fn overlay_quad_scene(overlay: &TypingOverlayRuntime, view: PageView) -> [Pos2; 4] {
    if overlay.deform_mesh.is_none() {
        return default_overlay_quad_scene(overlay, view);
    }
    let mesh = overlay_deform_mesh(overlay, view);
    [
        view.scene_from_page_px(mesh.point(0, 0)),
        view.scene_from_page_px(mesh.point(mesh.cols - 1, 0)),
        view.scene_from_page_px(mesh.point(mesh.cols - 1, mesh.rows - 1)),
        view.scene_from_page_px(mesh.point(0, mesh.rows - 1)),
    ]
}

pub(super) fn overlay_scene_geometry(
    overlay: &TypingOverlayRuntime,
    view: PageView,
) -> TypingOverlaySceneGeometry {
    if overlay.deform_mesh.is_none() {
        let quad_scene = default_overlay_quad_scene(overlay, view);
        return TypingOverlaySceneGeometry {
            quad_scene,
            mesh_scene: vec![quad_scene[0], quad_scene[1], quad_scene[3], quad_scene[2]],
            mesh_cols: 2,
            mesh_rows: 2,
            bounds_rect: quad_bounds(&quad_scene),
        };
    }

    let deform_mesh = overlay_deform_mesh(overlay, view);
    let quad_scene = [
        view.scene_from_page_px(deform_mesh.point(0, 0)),
        view.scene_from_page_px(deform_mesh.point(deform_mesh.cols - 1, 0)),
        view.scene_from_page_px(deform_mesh.point(deform_mesh.cols - 1, deform_mesh.rows - 1)),
        view.scene_from_page_px(deform_mesh.point(0, deform_mesh.rows - 1)),
    ];
    let mesh_scene = scene_mesh_points(&deform_mesh, view);
    let bounds_rect = deform_mesh_bounds(&mesh_scene);
    TypingOverlaySceneGeometry {
        quad_scene,
        mesh_scene,
        mesh_cols: deform_mesh.cols,
        mesh_rows: deform_mesh.rows,
        bounds_rect,
    }
}

/// The scene mesh a press must land in to GRAB an overlay (mouse press or click, finger tap or
/// hold): the overlay's own scene mesh, grown to the minimum on-screen selection side when it is
/// the SELECTED TEXT overlay, so a tiny selected text stays grabbable. The one rule shared by
/// `draw_page_overlays` (the mouse) and the finger path (`touch_layers.rs`).
pub(super) fn overlay_grab_mesh_scene(mesh_scene: &[Pos2], cols: usize, rows: usize, is_selected_text: bool) -> Vec<Pos2> {
    if is_selected_text {
        expand_selection_mesh_to_min_screen_side(mesh_scene, cols, rows)
    } else {
        mesh_scene.to_vec()
    }
}

// ===================== Centering assist geometry (pure) =====================
// The "Помочь с центровкой" (centering assist) feature anchors a guide FRAME to the page and keeps a
// chosen text center bound to the frame center. These are the pure math primitives; the interaction,
// drawing, and per-frame reconciliation live in `draw_page.rs`, the state on `TypingOverlayRuntime`.

/// Rotates a page-space vector by `angle_deg` about the origin. Matches the screen y-down rotation of
/// `default_overlay_quad_scene`, so a page-px offset rotates consistently with the drawn overlay quad.
pub(super) fn rotate_page_vec_deg(v: [f32; 2], angle_deg: f32) -> [f32; 2] {
    let (sin_a, cos_a) = angle_deg.to_radians().sin_cos();
    [v[0] * cos_a - v[1] * sin_a, v[0] * sin_a + v[1] * cos_a]
}

/// The chosen center in IMAGE pixels for `kind`, falling back to the plain geometric image center
/// (`size_px / 2`) when the requested renderer metric is absent (mean/median not computed).
pub(super) fn centering_chosen_img_px(
    size_px: [usize; 2],
    extra: &RenderedTextExtraInfo,
    kind: CenteringAssistCenterKind,
) -> [f32; 2] {
    // Image dimensions are far below f32's 2^24 integer-exact range, so `usize as f32` is lossless.
    let plain = [size_px[0] as f32 * 0.5, size_px[1] as f32 * 0.5];
    match kind {
        CenteringAssistCenterKind::Image => plain,
        CenteringAssistCenterKind::Mean => extra.mean_center.unwrap_or(plain),
        CenteringAssistCenterKind::Median => extra.median_center.unwrap_or(plain),
    }
}

/// Maps a chosen image-pixel point to PAGE pixels for an AFFINE (non-deform) placement:
/// `center + R(angle) * ((chosen_img - size/2) * user_scale)`. `angle_deg` is the RASTER angle only —
/// vector `global_rotation_deg` is already baked into the pixels and into `extra`.
pub(super) fn affine_chosen_center_page_px(
    center_page_px: [f32; 2],
    size_px: [usize; 2],
    user_scale: f32,
    angle_deg: f32,
    chosen_img_px: [f32; 2],
) -> [f32; 2] {
    // Image dimensions are far below f32's 2^24 integer-exact range, so `usize as f32` is lossless.
    let half = [size_px[0] as f32 * 0.5, size_px[1] as f32 * 0.5];
    let local = [
        (chosen_img_px[0] - half[0]) * user_scale,
        (chosen_img_px[1] - half[1]) * user_scale,
    ];
    let rotated = rotate_page_vec_deg(local, angle_deg);
    [center_page_px[0] + rotated[0], center_page_px[1] + rotated[1]]
}

/// Bilinear interpolation of a page-space quad `[TL, TR, BR, BL]` at `(s, t)` in `[0, 1]`.
pub(super) fn bilinear_page_quad(quad: [[f32; 2]; 4], s: f32, t: f32) -> [f32; 2] {
    let lerp2 = |a: [f32; 2], b: [f32; 2], k: f32| [a[0] + (b[0] - a[0]) * k, a[1] + (b[1] - a[1]) * k];
    let top = lerp2(quad[0], quad[1], s);
    let bottom = lerp2(quad[3], quad[2], s);
    lerp2(top, bottom, t)
}

/// The overlay's bound center in PAGE pixels for `kind`. Handles both the affine placement and the
/// deform-mesh (bilinear over the four outer quad corners) approximation, with the kind-based
/// image-px fallback. This is the point the centering frame binds to.
pub(super) fn centering_chosen_center_page_px(
    overlay: &TypingOverlayRuntime,
    kind: CenteringAssistCenterKind,
    page_size: [usize; 2],
) -> [f32; 2] {
    let chosen_img = centering_chosen_img_px(overlay.size_px, &overlay.extra, kind);
    if overlay.deform_mesh.is_some() {
        let mesh = overlay_deform_mesh_for_page(overlay, page_size);
        let quad = [
            mesh.point(0, 0),
            mesh.point(mesh.cols - 1, 0),
            mesh.point(mesh.cols - 1, mesh.rows - 1),
            mesh.point(0, mesh.rows - 1),
        ];
        // Image dimensions are far below f32's 2^24 integer-exact range, so `usize as f32` is lossless.
        let w = overlay.size_px[0].max(1) as f32;
        let h = overlay.size_px[1].max(1) as f32;
        bilinear_page_quad(
            quad,
            (chosen_img[0] / w).clamp(0.0, 1.0),
            (chosen_img[1] / h).clamp(0.0, 1.0),
        )
    } else {
        affine_chosen_center_page_px(
            overlay.center_page_px,
            overlay.size_px,
            overlay.user_scale.max(0.01),
            overlay.angle_deg,
            chosen_img,
        )
    }
}

/// The four PAGE-px corners of a centering frame `[TL, TR, BR, BL]`, rotated by `total_angle_deg`
/// (raster `angle_deg` + vector `global_rotation_deg`).
pub(super) fn centering_frame_corners_page_px(
    frame: &CenteringFrame,
    total_angle_deg: f32,
) -> [[f32; 2]; 4] {
    CenteringFrameCorner::ALL.map(|corner| {
        let sign = corner.sign();
        let local = [
            sign[0] * frame.half_size_page_px[0],
            sign[1] * frame.half_size_page_px[1],
        ];
        let rotated = rotate_page_vec_deg(local, total_angle_deg);
        [frame.center_page_px[0] + rotated[0], frame.center_page_px[1] + rotated[1]]
    })
}

/// Resizes a rotated centering frame by dragging `corner` to `pointer_page_px`. The OPPOSITE corner
/// stays FIXED in page space; the new `(center, half_size)` (half in the frame's local rotated axes)
/// is returned. Each local half-size is clamped to at least `min_half_size_px`, keeping the fixed
/// corner fixed even when the frame is collapsed.
pub(super) fn centering_frame_corner_drag(
    start_center_page_px: [f32; 2],
    start_half_size_page_px: [f32; 2],
    corner: CenteringFrameCorner,
    pointer_page_px: [f32; 2],
    total_angle_deg: f32,
    min_half_size_px: f32,
) -> ([f32; 2], [f32; 2]) {
    // Unrotate the pointer into the frame's LOCAL axes about the OLD center.
    let rel = [
        pointer_page_px[0] - start_center_page_px[0],
        pointer_page_px[1] - start_center_page_px[1],
    ];
    let p_local = rotate_page_vec_deg(rel, -total_angle_deg);
    // The opposite (fixed) corner's local coords are `-sign * half`.
    let sign = corner.sign();
    let o_local = [
        -sign[0] * start_half_size_page_px[0],
        -sign[1] * start_half_size_page_px[1],
    ];
    // New half-size per axis from the two opposite corners, clamped to a minimum.
    let half = [
        ((p_local[0] - o_local[0]).abs() * 0.5).max(min_half_size_px),
        ((p_local[1] - o_local[1]).abs() * 0.5).max(min_half_size_px),
    ];
    // Keep the fixed corner truly fixed: place the new center one half-size from it toward the dragged
    // corner. (When not clamped this equals the midpoint of the two corners.)
    let dir = [
        if p_local[0] >= o_local[0] { 1.0 } else { -1.0 },
        if p_local[1] >= o_local[1] { 1.0 } else { -1.0 },
    ];
    let center_local = [o_local[0] + dir[0] * half[0], o_local[1] + dir[1] * half[1]];
    let rotated = rotate_page_vec_deg(center_local, total_angle_deg);
    let center = [
        start_center_page_px[0] + rotated[0],
        start_center_page_px[1] + rotated[1],
    ];
    (center, half)
}

/// Clamps a desired translation of `bounds` (same units as `region`) so at least `fraction` of the box
/// stays inside `region` on each axis after the move. Returns the constrained `(dx, dy)`.
///
/// A zero desired delta reproduces the pull-back `enforce_overlay_visibility_limit` applies to an
/// already-off-region box (its extracted core); a non-zero delta yields a target the visibility limiter
/// will then leave in place — the shared invariant that stops the centering-assist reconcile/limiter
/// ping-pong. A box far larger than `region` under `fraction` cannot satisfy the constraint by
/// translation, so its near edge is kept put (no panic on an inverted clamp range).
pub(super) fn clamp_translation_within_visible(
    bounds: Rect,
    region: Rect,
    fraction: f32,
    desired_dx: f32,
    desired_dy: f32,
) -> (f32, f32) {
    let clamp_axis =
        |box_lo: f32, box_len: f32, region_lo: f32, region_hi: f32, desired: f32| -> f32 {
            let min_visible = box_len * fraction;
            // Feasible range for the box's near edge: from "mostly past the far side" to "mostly before
            // the near side", leaving `min_visible` inside `region`.
            let lo = region_lo + min_visible - box_len;
            let hi = region_hi - min_visible;
            let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
            (box_lo + desired).clamp(lo, hi) - box_lo
        };
    (
        clamp_axis(
            bounds.left(),
            bounds.width(),
            region.left(),
            region.right(),
            desired_dx,
        ),
        clamp_axis(
            bounds.top(),
            bounds.height(),
            region.top(),
            region.bottom(),
            desired_dy,
        ),
    )
}

/// Clamps a rigid translation `delta` (page px) so the control-point bounding box `[box_min, box_max]`
/// stays within the page's overlay bounds (the same extended range `clamp_page_point` enforces) on each
/// axis. Returns the allowed `(dx, dy)`; an axis where the box is already wider than the allowed span
/// yields zero (translation cannot make it fit, so it must not shift). Preserves shape: callers shift
/// ALL points by the returned delta, never per point.
pub(super) fn rigid_box_in_page_delta(
    box_min: [f32; 2],
    box_max: [f32; 2],
    delta: [f32; 2],
    page_size: [usize; 2],
) -> [f32; 2] {
    [
        rigid_axis_delta(delta[0], box_min[0], box_max[0], page_size[0]),
        rigid_axis_delta(delta[1], box_min[1], box_max[1], page_size[1]),
    ]
}

/// One-axis rigid clamp for `rigid_box_in_page_delta`: the allowed shift keeps `[box_min, box_max]`
/// within `[overlay_uv_min * side, overlay_uv_max * side]`; zero when the box already exceeds that span.
fn rigid_axis_delta(delta: f32, box_min: f32, box_max: f32, side_px: usize) -> f32 {
    // Page side is far below f32's 2^24 integer-exact range, so `usize as f32` is lossless.
    let side = side_px.max(1) as f32;
    let lo = overlay_uv_min() * side - box_min;
    let hi = overlay_uv_max() * side - box_max;
    if lo > hi { 0.0 } else { delta.clamp(lo, hi) }
}

// ---------------------------------------------------------------------------
// Layer move — pure "apply a TOTAL delta to a session base" math.
//
// Every mover (pointer drag, arrow nudge; text overlay, raster layer) goes
// through these, so applying the same delta twice to the same base yields the
// same geometry: a held arrow at the page edge cannot accumulate, and a mesh
// keeps its internal shape. See `tab/move_layer.rs` for the behaviour that
// drives them.
// ---------------------------------------------------------------------------

/// Center (page px) after moving `base` by the TOTAL `delta`, clamped to the page's overlay bounds.
///
/// Idempotent in `delta`: the result depends only on `base + delta`, never on the current center, so
/// re-applying the same delta re-lands on the same point.
///
/// The whole-pixel snap under `strict_pixel_movement` runs AFTER the clamp, not only on the session
/// base: the clamp bound is `±0.9 * side`, which is fractional for most page sizes, so a layer driven
/// into the bound would otherwise come to rest off the pixel grid. (Rounding is re-clamped, so at the
/// bound itself the fractional bound wins — the position is feasible, which matters more.)
#[must_use]
pub(super) fn moved_center_from_base(
    base: [f32; 2],
    delta: [f32; 2],
    page_size: [usize; 2],
    strict_pixel_movement: bool,
) -> [f32; 2] {
    let moved = clamp_page_point([base[0] + delta[0], base[1] + delta[1]], page_size);
    if !strict_pixel_movement {
        return moved;
    }
    clamp_page_point([moved[0].round(), moved[1].round()], page_size)
}

/// Mesh after RIGIDLY moving `base` by the TOTAL `delta`, plus the delta actually APPLIED after the
/// page clamp (which is what a paired affine center must be shifted by).
///
/// Rigid means every control point shifts by ONE shared delta (`TypingOverlayDeformMesh::translate_rigid`),
/// so the mesh's internal shape is preserved and a move into the page bound stops instead of piling
/// the leading control points onto it. Under `strict_pixel_movement` the CLAMPED result is snapped
/// back onto the pixel grid by a second rigid shift (same reason as `moved_center_from_base`), and the
/// returned delta covers both shifts.
///
/// LIMITATION (inherited from `rigid_box_in_page_delta`): on an axis where the mesh's control-point
/// box is already WIDER than the page's allowed span (`overlay_uv_max - overlay_uv_min` = 2.8 sides),
/// no translation can make it fit, so the allowed delta is zero and the mesh does not move on that
/// axis. Reaching that state needs a mesh ~2.8× the page side; the rule is shared with the
/// centering-assist reconciliation, whose one-step convergence proof depends on it.
#[must_use]
pub(super) fn moved_mesh_from_base(
    base: &TypingOverlayDeformMesh,
    delta: [f32; 2],
    page_size: [usize; 2],
    strict_pixel_movement: bool,
) -> (TypingOverlayDeformMesh, [f32; 2]) {
    let mut moved = base.clone();
    let mut applied = moved.translate_rigid(delta[0], delta[1], page_size);
    if strict_pixel_movement {
        let centroid = deform_mesh_centroid_px(&moved);
        let snap = moved.translate_rigid(
            centroid[0].round() - centroid[0],
            centroid[1].round() - centroid[1],
            page_size,
        );
        applied = [applied[0] + snap[0], applied[1] + snap[1]];
    }
    (moved, applied)
}

/// The move base for an affine layer after the one-shot whole-pixel snap.
///
/// With `strict_pixel_movement` off this is the identity: the snap exists only so a strict-pixel
/// gesture starts from an integer position and therefore stays on integers for every later delta.
#[must_use]
pub(super) fn snapped_move_center_base(
    center: [f32; 2],
    strict_pixel_movement: bool,
    page_size: [usize; 2],
) -> [f32; 2] {
    if !strict_pixel_movement {
        return center;
    }
    clamp_page_point([center[0].round(), center[1].round()], page_size)
}

/// The move base for a deform mesh after the one-shot whole-pixel snap.
///
/// The mesh is shifted RIGIDLY by the rounding delta of its control-point CENTROID (the value the
/// runtime keeps as the layer center), so the snap can never deform it. Identity when
/// `strict_pixel_movement` is off.
#[must_use]
pub(super) fn snapped_move_mesh_base(
    mesh: &TypingOverlayDeformMesh,
    strict_pixel_movement: bool,
    page_size: [usize; 2],
) -> TypingOverlayDeformMesh {
    if !strict_pixel_movement {
        return mesh.clone();
    }
    let centroid = deform_mesh_centroid_px(mesh);
    let mut snapped = mesh.clone();
    snapped.translate_rigid(
        centroid[0].round() - centroid[0],
        centroid[1].round() - centroid[1],
        page_size,
    );
    snapped
}

/// One nudge step in page px, from the nudge commands fired this frame.
///
/// Both arrays are in `[left, right, up, down]` order: `plain_lrud` are the plain nudge commands
/// (1 px) and `shift_lrud` the fast ones (`input::NUDGE_FAST_STEP_PX`). Opposite directions cancel
/// and a plain + fast command of the same direction add up (a frame may carry several presses).
/// `[0.0, 0.0]` means nothing fired — callers must then leave the layer alone.
#[must_use]
pub(super) fn arrow_nudge_step_px(plain_lrud: [bool; 4], shift_lrud: [bool; 4]) -> [f32; 2] {
    const SHIFT_STEP_PX: f32 = super::input::NUDGE_FAST_STEP_PX;
    let axis = |negative: bool, positive: bool| f32::from(positive) - f32::from(negative);
    [
        axis(plain_lrud[0], plain_lrud[1])
            + axis(shift_lrud[0], shift_lrud[1]) * SHIFT_STEP_PX,
        axis(plain_lrud[2], plain_lrud[3])
            + axis(shift_lrud[2], shift_lrud[3]) * SHIFT_STEP_PX,
    ]
}

/// Arithmetic mean of a mesh's control points (page px) — the value the overlay runtime mirrors as
/// its `center_page_px` (`sync_overlay_center_from_deform_mesh`), unclamped.
#[must_use]
pub(super) fn deform_mesh_centroid_px(mesh: &TypingOverlayDeformMesh) -> [f32; 2] {
    let (sum_x, sum_y) = mesh
        .points_px
        .iter()
        .fold((0.0f32, 0.0f32), |(acc_x, acc_y), point| {
            (acc_x + point[0], acc_y + point[1])
        });
    // Page meshes always carry `cols * rows >= 4` points; `max(1)` only guards a degenerate empty mesh.
    let count = mesh.points_px.len().max(1) as f32;
    [sum_x / count, sum_y / count]
}

/// Fixed-point target CENTER (page px) for one centering-assist reconciliation step.
///
/// Forms the ideal target `current_center + (frame_center - chosen)` (which would place the chosen bound
/// center exactly on the frame center), then pushes it through the SAME constraints the downstream
/// position-correcting systems apply afterwards: the visibility limit (`enforce_overlay_visibility_limit`)
/// and, under `strict_pixel_movement`, whole-pixel snapping — plus the apply-step clamp (a deform mesh
/// translates rigidly so its whole control-point box stays on the page; an affine placement clamps its
/// center to the page). `bounds` is the overlay's current page-px extent (`centering_overlay_page_bounds`).
///
/// Because both the chosen center and the bounding box translate rigidly with the center, the ideal
/// target is INDEPENDENT of the current center; the returned target is therefore a fixed point — feeding
/// it back yields itself. Callers move only when it differs from the current center by more than the
/// reconcile epsilon, so an unreachable (off-page) frame center converges in ONE move with no ping-pong.
pub(super) fn centering_reconcile_target_center(
    current_center: [f32; 2],
    chosen: [f32; 2],
    frame_center: [f32; 2],
    bounds: Rect,
    is_deform: bool,
    strict_pixel_movement: bool,
    page_size: [usize; 2],
) -> [f32; 2] {
    // Page dimensions are far below f32's 2^24 integer-exact range, so `usize as f32` is lossless.
    let page_w = page_size[0].max(1) as f32;
    let page_h = page_size[1].max(1) as f32;
    let region = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(page_w, page_h));
    let box_min = [bounds.left(), bounds.top()];
    let box_max = [bounds.right(), bounds.bottom()];

    // (a) Visibility limit: clamp the desired move so the overlay stays as visible as the limiter
    // requires, so the limiter will not pull the result back next frame.
    let desired_dx = frame_center[0] - chosen[0];
    let desired_dy = frame_center[1] - chosen[1];
    let (vdx, vdy) = clamp_translation_within_visible(
        bounds,
        region,
        TEXT_OVERLAY_MIN_VISIBLE_FRACTION,
        desired_dx,
        desired_dy,
    );

    // Second constraint mirrors the APPLY step so target == what actually lands.
    let apply = |dx: f32, dy: f32| -> [f32; 2] {
        if is_deform {
            let allowed = rigid_box_in_page_delta(box_min, box_max, [dx, dy], page_size);
            [current_center[0] + allowed[0], current_center[1] + allowed[1]]
        } else {
            clamp_page_point([current_center[0] + dx, current_center[1] + dy], page_size)
        }
    };
    let mut target = apply(vdx, vdy);

    // (b) Whole-pixel snapping under strict mode, re-applying the apply-step clamp so the snapped target
    // is still feasible (matches what strict-mode snapping produces downstream).
    if strict_pixel_movement {
        let snapped = [target[0].round(), target[1].round()];
        target = apply(snapped[0] - current_center[0], snapped[1] - current_center[1]);
    }
    target
}

/// The overlay's current page-px axis-aligned extent used by the centering-assist reconciliation. For a
/// deform mesh it is the raw control-point bounding box (what the rigid translate keeps on the page);
/// for an affine placement it is the drawn quad's bounds converted from scene to page px. Both match the
/// extents the visibility limiter / rigid translate reason about.
pub(super) fn centering_overlay_page_bounds(
    overlay: &TypingOverlayRuntime,
    view: PageView,
    page_size: [usize; 2],
) -> Rect {
    if overlay.deform_mesh.is_some() {
        let mesh = overlay_deform_mesh_for_page(overlay, page_size);
        deform_mesh_bounds_px(&mesh)
    } else {
        let image_rect = view.image_rect;
        let z = view.zoom.max(f32::EPSILON);
        let bounds = quad_bounds(&default_overlay_quad_scene(overlay, view));
        let to_page = |x: f32, origin: f32| (x - origin) / z;
        Rect::from_min_max(
            Pos2::new(
                to_page(bounds.left(), image_rect.left()),
                to_page(bounds.top(), image_rect.top()),
            ),
            Pos2::new(
                to_page(bounds.right(), image_rect.left()),
                to_page(bounds.bottom(), image_rect.top()),
            ),
        )
    }
}

pub(super) fn shift_index_after_remove(index: &mut Option<usize>, removed_idx: usize) {
    if let Some(current_idx) = *index {
        *index = if current_idx == removed_idx {
            None
        } else if current_idx > removed_idx {
            Some(current_idx - 1)
        } else {
            Some(current_idx)
        };
    }
}

pub(super) fn default_overlay_quad_scene(
    overlay: &TypingOverlayRuntime,
    view: PageView,
) -> [Pos2; 4] {
    let zoom = view.zoom;
    let center_page_px = clamp_page_point(overlay.center_page_px, view.page_size_px());
    let scale = overlay.user_scale.max(0.01);
    let center = view.scene_from_page_px(center_page_px);
    let size = Vec2::new(
        overlay.size_px[0] as f32 * zoom * scale,
        overlay.size_px[1] as f32 * zoom * scale,
    );
    let rect = Rect::from_center_size(center, size);
    let mut quad = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    if overlay.angle_deg.abs() > f32::EPSILON {
        let radians = overlay.angle_deg.to_radians();
        let (sin_a, cos_a) = radians.sin_cos();
        for point in &mut quad {
            let dx = point.x - center.x;
            let dy = point.y - center.y;
            point.x = center.x + dx * cos_a - dy * sin_a;
            point.y = center.y + dx * sin_a + dy * cos_a;
        }
    }
    quad
}

pub(super) fn default_overlay_quad_uv(
    overlay: &TypingOverlayRuntime,
    view: PageView,
) -> [[f32; 2]; 4] {
    default_overlay_quad_scene(overlay, view).map(|point| {
        page_px_to_uv(view.page_px_from_scene(point), view.page_size_px())
    })
}

pub(super) fn default_overlay_quad_mesh(
    overlay: &TypingOverlayRuntime,
    view: PageView,
) -> TypingOverlayDeformMesh {
    let quad_uv = default_overlay_quad_uv(overlay, view);
    let page_size = view.page_size_px();
    let quad_px = quad_uv.map(|point| uv_to_page_px(point, page_size));
    TypingOverlayDeformMesh::new(
        2,
        2,
        vec![quad_px[0], quad_px[1], quad_px[3], quad_px[2]],
        page_size,
    )
    .unwrap_or_else(|| {
        default_deform_mesh_for_page(overlay.center_page_px, [1, 1], 1.0, 0.0, [1, 1])
    })
}

pub(super) fn overlay_deform_mesh(
    overlay: &TypingOverlayRuntime,
    view: PageView,
) -> Cow<'_, TypingOverlayDeformMesh> {
    overlay.deform_mesh.as_ref().map_or_else(
        || Cow::Owned(default_overlay_deform_mesh(overlay, view)),
        Cow::Borrowed,
    )
}

pub(super) fn overlay_deform_mesh_for_page(
    overlay: &TypingOverlayRuntime,
    page_size: [usize; 2],
) -> Cow<'_, TypingOverlayDeformMesh> {
    overlay.deform_mesh.as_ref().map_or_else(
        || {
            Cow::Owned(default_deform_mesh_for_page(
                overlay.center_page_px,
                overlay.size_px,
                overlay.user_scale,
                overlay.angle_deg,
                page_size,
            ))
        },
        Cow::Borrowed,
    )
}

pub(super) fn page_size_from_image_rect(image_rect: Rect, zoom: f32) -> [usize; 2] {
    let zoom = zoom.max(f32::EPSILON);
    [
        (image_rect.width() / zoom).round().max(1.0) as usize,
        (image_rect.height() / zoom).round().max(1.0) as usize,
    ]
}

pub(super) fn scene_from_page_px(image_rect: Rect, zoom: f32, page_px: [f32; 2]) -> Pos2 {
    let page_size = page_size_from_image_rect(image_rect, zoom);
    let clamped = clamp_page_point(page_px, page_size);
    Pos2::new(
        image_rect.left() + clamped[0] * zoom,
        image_rect.top() + clamped[1] * zoom,
    )
}

pub(super) fn page_px_from_scene(image_rect: Rect, zoom: f32, point: Pos2) -> [f32; 2] {
    let zoom = zoom.max(f32::EPSILON);
    [
        (point.x - image_rect.left()) / zoom,
        (point.y - image_rect.top()) / zoom,
    ]
}

/// Per-frame page↔scene view transform for one visible page.
///
/// Bundles the three values that together define how a single page maps between its
/// own page-pixel space and the canvas scene space for the current frame: which page
/// (`page_idx`), the page's on-screen rectangle in scene coordinates (`image_rect`),
/// and the scene-pixels-per-page-pixel scale (`zoom`). Constructed ONCE at each canvas
/// hook boundary and threaded through the per-page draw/interaction/geometry helpers so
/// the transform arguments can no longer be swapped or paired with the wrong zoom.
///
/// The conversion methods delegate to the free functions `page_size_from_image_rect`,
/// `scene_from_page_px`, and `page_px_from_scene`, which remain the single source of
/// truth for the math (and stay usable directly for callers that hold a raw rect/zoom).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PageView {
    /// Zero-based index of the page this view transform belongs to.
    pub page_idx: usize,
    /// The page's rectangle in scene coordinates for the current frame.
    pub image_rect: Rect,
    /// Scene pixels per page pixel (must be > 0; callers pass the canvas zoom).
    pub zoom: f32,
}

impl PageView {
    /// The page's source size in page pixels `[width, height]`, derived from the
    /// on-screen rect and zoom. Delegates to `page_size_from_image_rect`.
    #[must_use]
    pub(crate) fn page_size_px(&self) -> [usize; 2] {
        page_size_from_image_rect(self.image_rect, self.zoom)
    }

    /// Maps a page-pixel point to its scene-space position (clamped to the page).
    /// Delegates to `scene_from_page_px`.
    #[must_use]
    pub(crate) fn scene_from_page_px(&self, page_px: [f32; 2]) -> Pos2 {
        scene_from_page_px(self.image_rect, self.zoom, page_px)
    }

    /// Maps a scene-space position back to page-pixel coordinates.
    /// Delegates to `page_px_from_scene`.
    #[must_use]
    pub(crate) fn page_px_from_scene(&self, point: Pos2) -> [f32; 2] {
        page_px_from_scene(self.image_rect, self.zoom, point)
    }
}

pub(super) fn scene_from_uv(image_rect: Rect, u: f32, v: f32) -> Pos2 {
    Pos2::new(
        image_rect.left() + u * image_rect.width(),
        image_rect.top() + v * image_rect.height(),
    )
}

pub(super) fn uv_from_scene(image_rect: Rect, point: Pos2) -> [f32; 2] {
    let w = image_rect.width().max(1.0);
    let h = image_rect.height().max(1.0);
    [
        (point.x - image_rect.left()) / w,
        (point.y - image_rect.top()) / h,
    ]
}

pub(super) fn sync_overlay_center_from_deform_mesh(overlay: &mut TypingOverlayRuntime, page_size: [usize; 2]) {
    let Some(mesh) = overlay.deform_mesh.as_ref() else {
        return;
    };
    let (sum_x, sum_y) = mesh
        .points_px
        .iter()
        .fold((0.0f32, 0.0f32), |(acc_x, acc_y), p| {
            (acc_x + p[0], acc_y + p[1])
        });
    let count = mesh.points_px.len().max(1) as f32;
    overlay.center_page_px = clamp_page_point([sum_x / count, sum_y / count], page_size);
}

pub(super) fn snap_overlay_center_to_pixels_if_enabled(
    overlay: &mut TypingOverlayRuntime,
    strict_pixel_movement: bool,
    page_size: [usize; 2],
) {
    if !strict_pixel_movement {
        return;
    }
    let snapped_center = [
        overlay.center_page_px[0].round(),
        overlay.center_page_px[1].round(),
    ];
    if let Some(mesh) = overlay.deform_mesh.as_mut() {
        let dx_px = snapped_center[0] - overlay.center_page_px[0];
        let dy_px = snapped_center[1] - overlay.center_page_px[1];
        if dx_px.abs() > f32::EPSILON || dy_px.abs() > f32::EPSILON {
            mesh.translate(dx_px, dy_px, page_size);
            sync_overlay_center_from_deform_mesh(overlay, page_size);
        }
    } else {
        overlay.center_page_px = clamp_page_point(snapped_center, page_size);
    }
}

pub(super) fn quantize_drag_page_delta(delta_page_px: [f32; 2], strict_pixel_movement: bool) -> [f32; 2] {
    if !strict_pixel_movement {
        return delta_page_px;
    }
    [
        quantize_drag_page_delta_axis(delta_page_px[0]),
        quantize_drag_page_delta_axis(delta_page_px[1]),
    ]
}

pub(super) fn quantize_drag_page_delta_axis(delta_page_px: f32) -> f32 {
    if delta_page_px.is_sign_negative() {
        delta_page_px.ceil()
    } else {
        delta_page_px.floor()
    }
}

pub(super) fn default_overlay_deform_mesh(
    overlay: &TypingOverlayRuntime,
    view: PageView,
) -> TypingOverlayDeformMesh {
    let [cols, rows] = DEFORM_EDIT_GRID;
    deform_mesh_from_quad(default_overlay_quad_uv(overlay, view), cols, rows, view.page_size_px())
}

pub(super) fn default_deform_mesh_for_page(
    center_page_px: [f32; 2],
    overlay_size_px: [usize; 2],
    user_scale: f32,
    angle_deg: f32,
    page_size: [usize; 2],
) -> TypingOverlayDeformMesh {
    deform_mesh_from_quad(
        default_quad_uv_for_page(
            center_page_px,
            overlay_size_px,
            user_scale,
            angle_deg,
            page_size,
        ),
        DEFORM_EDIT_GRID[0],
        DEFORM_EDIT_GRID[1],
        page_size,
    )
}

pub(super) fn deform_mesh_from_quad(
    quad_uv: [[f32; 2]; 4],
    cols: usize,
    rows: usize,
    page_size: [usize; 2],
) -> TypingOverlayDeformMesh {
    // The homography expansion is the geometry owner's; the UV clamp + page scaling and the page
    // clamp of `TypingOverlayDeformMesh::new` are this runtime's.
    ms_models::layer_model::geometry::projective_mesh_points(quad_uv, cols, rows)
        .and_then(|points_uv| {
            let points_px = points_uv.into_iter().map(|uv| uv_to_page_px(uv, page_size)).collect();
            TypingOverlayDeformMesh::new(cols, rows, points_px, page_size)
        })
        .unwrap_or_else(|| TypingOverlayDeformMesh {
            cols: 2,
            rows: 2,
            points_px: quad_uv
                .into_iter()
                .map(|point| uv_to_page_px(point, page_size))
                .collect(),
        })
}

/// Resamples `mesh` onto the edit grid ([`DEFORM_EDIT_GRID`]) through the shared bilinear sampler,
/// clamped to `page_size`; a mesh already at the edit density is returned unchanged (cloned).
///
/// Called ONLY where a text overlay enters its own transform mode (`ensure_overlay_deform_mesh`;
/// a raster's corner-only perspective mode keeps its stored density): mesh density is an edit-mode property, so the load path, drawing
/// and export keep a stored mesh at its own density. A grid that cannot be rebuilt (unreachable for
/// a validated mesh) falls back to a unit default mesh.
pub(super) fn normalize_deform_mesh_resolution(
    mesh: &TypingOverlayDeformMesh,
    page_size: [usize; 2],
) -> TypingOverlayDeformMesh {
    let [cols, rows] = DEFORM_EDIT_GRID;
    if mesh.cols == cols && mesh.rows == rows {
        return mesh.clone();
    }

    let mut points_px = Vec::with_capacity(cols.saturating_mul(rows));
    for row in 0..rows {
        let tv = row as f32 / (rows - 1) as f32;
        for col in 0..cols {
            let tu = col as f32 / (cols - 1) as f32;
            points_px.push(sample_deform_mesh_page_px_for_size(mesh, tu, tv, page_size));
        }
    }

    TypingOverlayDeformMesh::new(cols, rows, points_px, page_size)
        .unwrap_or_else(|| default_deform_mesh_for_page([0.5, 0.5], [1, 1], 1.0, 0.0, [1, 1]))
}

pub(super) fn scene_mesh_points(mesh: &TypingOverlayDeformMesh, view: PageView) -> Vec<Pos2> {
    mesh.points_px
        .iter()
        .map(|&point| view.scene_from_page_px(point))
        .collect()
}

pub(super) fn mesh_page_size_hint(mesh: &TypingOverlayDeformMesh) -> [usize; 2] {
    let bounds = deform_mesh_bounds_px(mesh);
    [
        bounds.max.x.ceil().max(1.0) as usize,
        bounds.max.y.ceil().max(1.0) as usize,
    ]
}

pub(super) fn deform_mesh_bounds_px(mesh: &TypingOverlayDeformMesh) -> Rect {
    let Some(first) = mesh.points_px.first().copied() else {
        return Rect::NOTHING;
    };
    let mut min_x = first[0];
    let mut max_x = first[0];
    let mut min_y = first[1];
    let mut max_y = first[1];
    for point in mesh.points_px.iter().skip(1) {
        min_x = min_x.min(point[0]);
        max_x = max_x.max(point[0]);
        min_y = min_y.min(point[1]);
        max_y = max_y.max(point[1]);
    }
    Rect::from_min_max(Pos2::new(min_x, min_y), Pos2::new(max_x, max_y))
}

pub(super) fn uv_to_page_px(uv: [f32; 2], page_size: [usize; 2]) -> [f32; 2] {
    [
        clamp_overlay_uv_coord(uv[0]) * page_size[0].max(1) as f32,
        clamp_overlay_uv_coord(uv[1]) * page_size[1].max(1) as f32,
    ]
}

pub(super) fn page_px_to_uv(page_px: [f32; 2], page_size: [usize; 2]) -> [f32; 2] {
    let clamped = clamp_page_point(page_px, page_size);
    [
        clamped[0] / page_size[0].max(1) as f32,
        clamped[1] / page_size[1].max(1) as f32,
    ]
}

pub(super) fn clamp_page_point(point: [f32; 2], page_size: [usize; 2]) -> [f32; 2] {
    [
        clamp_overlay_page_coord(point[0], page_size[0]),
        clamp_overlay_page_coord(point[1], page_size[1]),
    ]
}

pub(super) fn deform_mesh_bounds_uv(mesh: &TypingOverlayDeformMesh, page_size: [usize; 2]) -> Rect {
    let Some(first) = mesh.points_px.first().copied() else {
        return Rect::NOTHING;
    };
    let first_uv = page_px_to_uv(first, page_size);
    let mut min_u = first_uv[0];
    let mut max_u = first_uv[0];
    let mut min_v = first_uv[1];
    let mut max_v = first_uv[1];
    for point in mesh.points_px.iter().skip(1) {
        let uv = page_px_to_uv(*point, page_size);
        min_u = min_u.min(uv[0]);
        max_u = max_u.max(uv[0]);
        min_v = min_v.min(uv[1]);
        max_v = max_v.max(uv[1]);
    }
    Rect::from_min_max(Pos2::new(min_u, min_v), Pos2::new(max_u, max_v))
}

pub(super) fn mesh_cell_quad_scene(mesh_scene: &[Pos2], cols: usize, col: usize, row: usize) -> [Pos2; 4] {
    let idx = |c: usize, r: usize| -> usize { r * cols + c };
    [
        mesh_scene[idx(col, row)],
        mesh_scene[idx(col + 1, row)],
        mesh_scene[idx(col + 1, row + 1)],
        mesh_scene[idx(col, row + 1)],
    ]
}

pub(super) fn build_mesh_occluder_quads(mesh_scene: &[Pos2], cols: usize, rows: usize) -> Vec<[Pos2; 4]> {
    if cols < 2 || rows < 2 {
        return Vec::new();
    }
    let mut quads = Vec::with_capacity(
        cols.saturating_sub(1)
            .saturating_mul(rows.saturating_sub(1)),
    );
    for row in 0..(rows - 1) {
        for col in 0..(cols - 1) {
            quads.push(mesh_cell_quad_scene(mesh_scene, cols, col, row));
        }
    }
    quads
}

pub(super) fn deform_mesh_contains_point(mesh_scene: &[Pos2], cols: usize, rows: usize, point: Pos2) -> bool {
    if cols < 2 || rows < 2 {
        return false;
    }
    if !deform_mesh_bounds(mesh_scene).contains(point) {
        return false;
    }
    for row in 0..(rows - 1) {
        for col in 0..(cols - 1) {
            if point_in_quad(point, &mesh_cell_quad_scene(mesh_scene, cols, col, row)) {
                return true;
            }
        }
    }
    false
}

pub(super) fn sample_deform_mesh_page_px(mesh: &TypingOverlayDeformMesh, tu: f32, tv: f32) -> [f32; 2] {
    sample_deform_mesh_page_px_for_size(mesh, tu, tv, mesh_page_size_hint(mesh))
}

/// Bilinear sample of the runtime mesh at grid parameter `(tu, tv)` (each clamped to `[0, 1]`),
/// clamped to the overlay page bounds of `page_size` (the runtime's own policy). The bilinear core
/// is the shared owner's (`ms_models::layer_model::geometry::MeshGrid::sample`). A degenerate grid
/// (fewer than 2 columns or rows, or fewer points than `cols * rows`) samples the fixed `[0.5, 0.5]`.
pub(super) fn sample_deform_mesh_page_px_for_size(
    mesh: &TypingOverlayDeformMesh,
    tu: f32,
    tv: f32,
    page_size: [usize; 2],
) -> [f32; 2] {
    // Only the first `cols * rows` points are the grid: a struct-literal mesh built from an
    // unvalidated stored raster `DeformRec` may carry extra points, which sampling has always ignored.
    let grid = mesh
        .cols
        .checked_mul(mesh.rows)
        .and_then(|count| mesh.points_px.get(..count))
        .and_then(|points| ms_models::layer_model::geometry::MeshGrid::new(mesh.cols, mesh.rows, points));
    grid.map_or([0.5, 0.5], |grid| clamp_page_point(grid.sample(tu, tv), page_size))
}

pub(super) fn sample_deform_mesh_uv(
    mesh: &TypingOverlayDeformMesh,
    tu: f32,
    tv: f32,
    page_size: [usize; 2],
) -> [f32; 2] {
    page_px_to_uv(
        sample_deform_mesh_page_px_for_size(mesh, tu, tv, page_size),
        page_size,
    )
}

pub(super) fn mesh_grid_tuv(mesh: &TypingOverlayDeformMesh, col: usize, row: usize) -> [f32; 2] {
    let tu = if mesh.cols <= 1 {
        0.0
    } else {
        col as f32 / (mesh.cols - 1) as f32
    };
    let tv = if mesh.rows <= 1 {
        0.0
    } else {
        row as f32 / (mesh.rows - 1) as f32
    };
    [tu, tv]
}

pub(super) fn apply_bend_handle_drag(
    mesh: &TypingOverlayDeformMesh,
    handle_idx: usize,
    delta_page_px: [f32; 2],
    page_size: [usize; 2],
) -> TypingOverlayDeformMesh {
    let Some((handle_col, handle_row)) =
        bend_handle_surface_coord(handle_idx, mesh.cols, mesh.rows)
    else {
        return mesh.clone();
    };

    let center_tuv = mesh_grid_tuv(mesh, handle_col, handle_row);
    let radius_u = 1.35 / (TEXT_OVERLAY_BEND_HANDLE_COLS.saturating_sub(1)).max(1) as f32;
    let radius_v = 1.35 / (TEXT_OVERLAY_BEND_HANDLE_ROWS.saturating_sub(1)).max(1) as f32;
    let mut next_points = mesh.points_px.clone();

    for row in 0..mesh.rows {
        for col in 0..mesh.cols {
            let [tu, tv] = mesh_grid_tuv(mesh, col, row);
            let du = (tu - center_tuv[0]) / radius_u.max(1e-4);
            let dv = (tv - center_tuv[1]) / radius_v.max(1e-4);
            let dist = (du * du + dv * dv).sqrt();
            if dist >= 1.0 {
                continue;
            }
            let influence = 1.0 - dist;
            let weight = influence * influence * (3.0 - 2.0 * influence);
            let point_idx = row * mesh.cols + col;
            next_points[point_idx] = clamp_page_point(
                [
                    next_points[point_idx][0] + delta_page_px[0] * weight,
                    next_points[point_idx][1] + delta_page_px[1] * weight,
                ],
                page_size,
            );
        }
    }

    TypingOverlayDeformMesh::new(mesh.cols, mesh.rows, next_points, page_size)
        .unwrap_or_else(|| mesh.clone())
}

pub(super) fn apply_sampled_handle_drag(
    mesh: &TypingOverlayDeformMesh,
    mode: SampledHandleMode,
    side_points: usize,
    handle_idx: usize,
    pull_neighbor_handles: bool,
    delta_page_px: [f32; 2],
    page_size: [usize; 2],
) -> TypingOverlayDeformMesh {
    let Some((handle_col, handle_row)) =
        sampled_handle_surface_coord(mode, handle_idx, side_points, mesh.cols, mesh.rows)
    else {
        return mesh.clone();
    };

    let center_tuv = mesh_grid_tuv(mesh, handle_col, handle_row);
    let spacing = 1.0 / (side_points.saturating_sub(1)).max(1) as f32;
    let radius_u = (spacing * 1.75).max(1e-4);
    let radius_v = (spacing * 1.75).max(1e-4);
    let mut next_points = mesh.points_px.clone();

    for row in 0..mesh.rows {
        for col in 0..mesh.cols {
            if !pull_neighbor_handles
                && (col != handle_col || row != handle_row)
                && is_sampled_handle_surface_point(
                    mode,
                    col,
                    row,
                    side_points,
                    mesh.cols,
                    mesh.rows,
                )
            {
                continue;
            }
            let [tu, tv] = mesh_grid_tuv(mesh, col, row);
            let du = (tu - center_tuv[0]) / radius_u;
            let dv = (tv - center_tuv[1]) / radius_v;
            let dist = (du * du + dv * dv).sqrt();
            if dist >= 1.0 {
                continue;
            }
            let influence = 1.0 - dist;
            let weight = influence * influence * (3.0 - 2.0 * influence);
            let point_idx = row * mesh.cols + col;
            next_points[point_idx] = clamp_page_point(
                [
                    next_points[point_idx][0] + delta_page_px[0] * weight,
                    next_points[point_idx][1] + delta_page_px[1] * weight,
                ],
                page_size,
            );
        }
    }

    TypingOverlayDeformMesh::new(mesh.cols, mesh.rows, next_points, page_size)
        .unwrap_or_else(|| mesh.clone())
}

pub(super) fn apply_perspective_corner_drag(
    mesh: &TypingOverlayDeformMesh,
    handle_idx: usize,
    delta_page_px: [f32; 2],
    page_size: [usize; 2],
) -> TypingOverlayDeformMesh {
    if handle_idx >= 4 || mesh.cols < 2 || mesh.rows < 2 {
        return mesh.clone();
    }

    let mut next_points = Vec::with_capacity(mesh.points_px.len());
    for row in 0..mesh.rows {
        for col in 0..mesh.cols {
            let [tu, tv] = mesh_grid_tuv(mesh, col, row);
            let weights = [
                (1.0 - tu) * (1.0 - tv),
                tu * (1.0 - tv),
                tu * tv,
                (1.0 - tu) * tv,
            ];
            let influence = weights[handle_idx];
            next_points.push(clamp_page_point(
                [
                    mesh.point(col, row)[0] + delta_page_px[0] * influence,
                    mesh.point(col, row)[1] + delta_page_px[1] * influence,
                ],
                page_size,
            ));
        }
    }

    TypingOverlayDeformMesh::new(mesh.cols, mesh.rows, next_points, page_size)
        .unwrap_or_else(|| mesh.clone())
}

/// Applies a brush-mode deform drag to `mesh`, returning the deformed copy (unchanged for a
/// non-brush mode or a degenerate mesh). `view` maps between the scene pointer and page px.
pub(super) fn apply_brush_deform_drag(
    mode: TypingDeformMode,
    mesh: &TypingOverlayDeformMesh,
    default_mesh: &TypingOverlayDeformMesh,
    brush_center_scene: Pos2,
    pointer_scene: Pos2,
    view: PageView,
    settings: &TypingDeformToolSettings,
) -> TypingOverlayDeformMesh {
    if !mode.is_brush_mode() || mesh.cols < 2 || mesh.rows < 2 {
        return mesh.clone();
    }

    let page_size = view.page_size_px();
    let delta_page_px = [
        pointer_scene.x - brush_center_scene.x,
        pointer_scene.y - brush_center_scene.y,
    ];
    let delta_scene = pointer_scene - brush_center_scene;
    let radius_px = settings.brush_radius_px.max(4.0);
    let strength = settings.brush_strength.max(0.01);
    let center_page_px = view.page_px_from_scene(brush_center_scene);
    let radial_drag = (delta_scene.length() / radius_px).min(1.0);
    let mut next_points = mesh.points_px.clone();

    for row in 0..mesh.rows {
        for col in 0..mesh.cols {
            let idx = row * mesh.cols + col;
            let point_page_px = mesh.point(col, row);
            let point_scene = view.scene_from_page_px(point_page_px);
            let to_center = point_scene - brush_center_scene;
            let dist_px = to_center.length();
            if dist_px > radius_px {
                continue;
            }
            let influence = 1.0 - dist_px / radius_px;
            let weight = influence * influence * (3.0 - 2.0 * influence) * strength;
            let next_page_px = match mode {
                TypingDeformMode::Bulge => {
                    let dir = normalize_or_zero_page([
                        point_page_px[0] - center_page_px[0],
                        point_page_px[1] - center_page_px[1],
                    ]);
                    let amount = TEXT_OVERLAY_BULGE_PINCH_BRUSH_SCALE
                        * weight
                        * radial_drag
                        * page_size[0].max(page_size[1]).max(1) as f32;
                    [
                        point_page_px[0] + dir[0] * amount,
                        point_page_px[1] + dir[1] * amount,
                    ]
                }
                TypingDeformMode::Pinch => {
                    let dir = normalize_or_zero_page([
                        center_page_px[0] - point_page_px[0],
                        center_page_px[1] - point_page_px[1],
                    ]);
                    let amount = TEXT_OVERLAY_BULGE_PINCH_BRUSH_SCALE
                        * weight
                        * radial_drag
                        * page_size[0].max(page_size[1]).max(1) as f32;
                    [
                        point_page_px[0] + dir[0] * amount,
                        point_page_px[1] + dir[1] * amount,
                    ]
                }
                TypingDeformMode::Push => [
                    point_page_px[0] + delta_page_px[0] * weight,
                    point_page_px[1] + delta_page_px[1] * weight,
                ],
                TypingDeformMode::Twirl => {
                    let angle = delta_scene.x / radius_px * 1.6 * weight;
                    rotate_page_around_center(point_page_px, center_page_px, angle)
                }
                TypingDeformMode::Restore => {
                    let target = sample_deform_mesh_page_px(
                        default_mesh,
                        mesh_grid_tuv(mesh, col, row)[0],
                        mesh_grid_tuv(mesh, col, row)[1],
                    );
                    [
                        lerp(point_page_px[0], target[0], weight.min(1.0)),
                        lerp(point_page_px[1], target[1], weight.min(1.0)),
                    ]
                }
                TypingDeformMode::Smooth => {
                    let target = smooth_mesh_point(mesh, default_mesh, col, row);
                    [
                        lerp(point_page_px[0], target[0], (weight * 0.85).min(1.0)),
                        lerp(point_page_px[1], target[1], (weight * 0.85).min(1.0)),
                    ]
                }
                TypingDeformMode::Stretch => {
                    let dir = normalize_or_zero_scene(delta_scene);
                    let stretch = (delta_scene.length() / radius_px).min(1.0) * 0.08 * weight;
                    let offset = [
                        (point_page_px[0] - center_page_px[0])
                            * dir.x.abs()
                            * stretch
                            * delta_scene.x.signum(),
                        (point_page_px[1] - center_page_px[1])
                            * dir.y.abs()
                            * stretch
                            * delta_scene.y.signum(),
                    ];
                    [point_page_px[0] + offset[0], point_page_px[1] + offset[1]]
                }
                TypingDeformMode::Fold => {
                    let axis = normalize_or_zero_scene(delta_scene);
                    let signed_side = if dist_px <= f32::EPSILON {
                        0.0
                    } else {
                        (to_center.x * axis.y - to_center.y * axis.x).signum()
                    };
                    let fold_dir = egui::vec2(-axis.y, axis.x) * signed_side;
                    [
                        point_page_px[0] + fold_dir.x * 0.06 * weight,
                        point_page_px[1] + fold_dir.y * 0.06 * weight,
                    ]
                }
                _ => point_page_px,
            };
            next_points[idx] = clamp_page_point(next_page_px, page_size);
        }
    }

    TypingOverlayDeformMesh::new(mesh.cols, mesh.rows, next_points, page_size)
        .unwrap_or_else(|| mesh.clone())
}

pub(super) fn smooth_mesh_point(
    mesh: &TypingOverlayDeformMesh,
    default_mesh: &TypingOverlayDeformMesh,
    col: usize,
    row: usize,
) -> [f32; 2] {
    let mut sum = [0.0f32; 2];
    let mut count = 0.0f32;
    let row_start = row.saturating_sub(1);
    let row_end = (row + 1).min(mesh.rows - 1);
    let col_start = col.saturating_sub(1);
    let col_end = (col + 1).min(mesh.cols - 1);
    for rr in row_start..=row_end {
        for cc in col_start..=col_end {
            let point = mesh.point(cc, rr);
            sum[0] += point[0];
            sum[1] += point[1];
            count += 1.0;
        }
    }
    if count <= 0.0 {
        return mesh.point(col, row);
    }
    let avg = [sum[0] / count, sum[1] / count];
    let default_point = sample_deform_mesh_page_px(
        default_mesh,
        mesh_grid_tuv(mesh, col, row)[0],
        mesh_grid_tuv(mesh, col, row)[1],
    );
    [
        lerp(avg[0], default_point[0], 0.15),
        lerp(avg[1], default_point[1], 0.15),
    ]
}

pub(super) fn rotate_page_around_center(
    point_page_px: [f32; 2],
    center_page_px: [f32; 2],
    angle_rad: f32,
) -> [f32; 2] {
    let dx = point_page_px[0] - center_page_px[0];
    let dy = point_page_px[1] - center_page_px[1];
    let (sin_a, cos_a) = angle_rad.sin_cos();
    [
        center_page_px[0] + dx * cos_a - dy * sin_a,
        center_page_px[1] + dx * sin_a + dy * cos_a,
    ]
}

pub(super) fn normalize_or_zero_page(v: [f32; 2]) -> [f32; 2] {
    let len = (v[0] * v[0] + v[1] * v[1]).sqrt();
    if len <= 1e-6 {
        [0.0, 0.0]
    } else {
        [v[0] / len, v[1] / len]
    }
}

pub(super) fn normalize_or_zero_scene(v: Vec2) -> Vec2 {
    let len = v.length();
    if len <= 1e-6 { Vec2::ZERO } else { v / len }
}


pub(super) fn deform_mesh_bounds(mesh_scene: &[Pos2]) -> Rect {
    let Some(first) = mesh_scene.first().copied() else {
        return Rect::NOTHING;
    };
    let mut min_x = first.x;
    let mut min_y = first.y;
    let mut max_x = first.x;
    let mut max_y = first.y;
    for point in mesh_scene.iter().skip(1) {
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    Rect::from_min_max(Pos2::new(min_x, min_y), Pos2::new(max_x, max_y))
}

pub(super) fn deform_mesh_center_scene(mesh_scene: &[Pos2]) -> Pos2 {
    let (sum_x, sum_y) = mesh_scene
        .iter()
        .fold((0.0f32, 0.0f32), |(acc_x, acc_y), p| {
            (acc_x + p.x, acc_y + p.y)
        });
    let count = mesh_scene.len().max(1) as f32;
    Pos2::new(sum_x / count, sum_y / count)
}

pub(super) fn rotate_mesh_scene(mesh_scene: &[Pos2], center: Pos2, angle_rad: f32) -> Vec<Pos2> {
    let (sin_a, cos_a) = angle_rad.sin_cos();
    mesh_scene
        .iter()
        .map(|point| {
            let dx = point.x - center.x;
            let dy = point.y - center.y;
            Pos2::new(
                center.x + dx * cos_a - dy * sin_a,
                center.y + dx * sin_a + dy * cos_a,
            )
        })
        .collect()
}

pub(super) fn overlay_uv_min() -> f32 {
    -MAX_OUT_OF_BOUNDS_UV
}

pub(super) fn overlay_uv_max() -> f32 {
    1.0 + MAX_OUT_OF_BOUNDS_UV
}

pub(super) fn clamp_overlay_uv_coord(value: f32) -> f32 {
    value.clamp(overlay_uv_min(), overlay_uv_max())
}

pub(super) fn clamp_overlay_page_coord(value: f32, side_px: usize) -> f32 {
    let side_px = side_px.max(1) as f32;
    value.clamp(overlay_uv_min() * side_px, overlay_uv_max() * side_px)
}

// ---------------------------------------------------------------------------
// Vector transform (Phase 3a) — pure page-px <-> normalized conversions.
//
// A text overlay's vector warp is authored over an ORIENTED source rectangle
// centered at `center_page_px` (page px), with content size `(src_w, src_h)`
// (content px) scaled by `scale` and rotated by `angle_deg`. A lattice node's
// normalized position `(u, v)` in `[0, 1]` maps to the page point
//   page = center + Rot(angle) * ((u - 0.5) * src_w * scale, (v - 0.5) * src_h * scale)
// and back. These match the `raster_transform` renderer contract (points_norm are
// normalized over the source rect; Design B normalizes the renderer box over the
// SAME src dims), so a page-px<->normalized round-trip of the identity grid yields
// the identity normalized grid (a renderer no-op).
// ---------------------------------------------------------------------------

/// Read a text overlay's `text_layout_mode` out of its `render_data` JSON (defaulting to
/// `Normal` when absent/unparseable). Pure.
pub(super) fn overlay_text_layout_mode(render_data: Option<&Value>) -> TextLayoutMode {
    render_data
        .and_then(|rd| rd.get("text_params"))
        .and_then(|tp| tp.get("text_layout_mode"))
        .and_then(Value::as_str)
        .and_then(parse_text_layout_mode_config_str)
        .unwrap_or(TextLayoutMode::Normal)
}

/// Whether the on-canvas VECTOR transform mode is allowed for a text overlay's layout mode.
///
/// Enabled for `Normal`, `Shape`, and `CustomVectorLines`; disabled for `Formula` and
/// `CustomRasterLines` (their layouts do not compose with the post-layout vector warp yet). Pure.
pub(super) fn vector_transform_allowed_for_layout_mode(mode: TextLayoutMode) -> bool {
    match mode {
        TextLayoutMode::Normal | TextLayoutMode::Shape | TextLayoutMode::CustomVectorLines => true,
        TextLayoutMode::Formula | TextLayoutMode::CustomRasterLines => false,
    }
}

/// Map a normalized `(u, v)` (source-rect space, `[0, 1]`) to a page-px point over the oriented
/// footprint centered at `center_page_px`, size `(src_w, src_h)` content px scaled by `scale` and
/// rotated by `angle_deg`. Pure.
pub(super) fn vector_footprint_page_point(
    center_page_px: [f32; 2],
    src_w: f32,
    src_h: f32,
    scale: f32,
    angle_deg: f32,
    u: f32,
    v: f32,
) -> [f32; 2] {
    let span_w = src_w * scale;
    let span_h = src_h * scale;
    let local_x = (u - 0.5) * span_w;
    let local_y = (v - 0.5) * span_h;
    let (sin_a, cos_a) = angle_deg.to_radians().sin_cos();
    [
        center_page_px[0] + local_x * cos_a - local_y * sin_a,
        center_page_px[1] + local_x * sin_a + local_y * cos_a,
    ]
}

/// Inverse of [`vector_footprint_page_point`]: map a page-px point to normalized `(u, v)` over the
/// oriented footprint. `src_w * scale` / `src_h * scale` are guarded against zero. Pure.
pub(super) fn vector_footprint_local_uv(
    center_page_px: [f32; 2],
    src_w: f32,
    src_h: f32,
    scale: f32,
    angle_deg: f32,
    page_point: [f32; 2],
) -> [f32; 2] {
    let dx = page_point[0] - center_page_px[0];
    let dy = page_point[1] - center_page_px[1];
    // Rotate by -angle to reach footprint-local space.
    let (sin_a, cos_a) = angle_deg.to_radians().sin_cos();
    let local_x = dx * cos_a + dy * sin_a;
    let local_y = -dx * sin_a + dy * cos_a;
    let span_x = (src_w * scale).abs().max(f32::EPSILON);
    let span_y = (src_h * scale).abs().max(f32::EPSILON);
    [local_x / span_x + 0.5, local_y / span_y + 0.5]
}

/// Bilinearly sample a stored `points_norm` grid (row-major, `cols*rows`) at identity coords
/// `(u, v)` in `[0, 1]`, returning the WARPED normalized position at that identity location. Used to
/// resample a stored warp of arbitrary resolution onto the edit-grid working lattice. Clamps
/// out-of-range and returns `(u, v)` unchanged for a degenerate grid. Pure.
pub(super) fn sample_points_norm_bilinear(
    points_norm: &[[f32; 2]],
    cols: usize,
    rows: usize,
    u: f32,
    v: f32,
) -> [f32; 2] {
    // The bilinear core is the shared mesh sampler (`MeshGrid::sample`); the identity fallback for
    // a degenerate grid is this lattice's own.
    ms_models::layer_model::geometry::MeshGrid::new(cols, rows, points_norm)
        .map_or([u, v], |grid| grid.sample(u, v))
}

/// Characterization of the typing sampler's contract around the shared owner
/// (`ms_models::layer_model::geometry`): the bilinear core is the owner's, pinned bit-exact there;
/// the page clamp and the degenerate-grid fallback are this runtime's own policy.
#[cfg(test)]
mod sampler_characterization_tests {
    use super::*;

    fn mesh_13_points() -> Vec<[f32; 2]> {
        let mut points = Vec::new();
        for r in 0..13usize {
            for c in 0..13usize {
                points.push([
                    120.0 + c as f32 * 37.25 + (r * r) as f32 * 0.75,
                    64.0 + r as f32 * 41.5 + (c * r) as f32 * 0.3125 + (c * c) as f32 * 0.125,
                ]);
            }
        }
        points
    }

    /// Bits recorded from this sampler before it delegated to the owner (same inputs as the owner's
    /// `sampler_is_bit_exact_with_the_former_typing_sampler`).
    #[test]
    fn typing_sampler_output_is_unchanged() {
        let page = [4000usize, 4000usize];
        let mesh = TypingOverlayDeformMesh::new(13, 13, mesh_13_points(), page).expect("valid 13x13");
        let cases: [([f32; 2], [u32; 2]); 5] = [
            ([0.0, 0.0], [0x42f00000, 0x42800000]),
            ([0.123, 0.987], [0x438c251f, 0x440c52b9]),
            ([0.618_034, 0.381_966_1], [0x43ce19a9, 0x4387dfbd]),
            ([-0.2, 0.4], [0x43096666, 0x4383999a]),
            ([0.95, 1.25], [0x44232999, 0x441b419a]),
        ];
        for (tuv, want) in cases {
            let got = sample_deform_mesh_page_px_for_size(&mesh, tuv[0], tuv[1], page);
            assert_eq!([got[0].to_bits(), got[1].to_bits()], want, "{tuv:?}");
        }
        let quad = TypingOverlayDeformMesh::new(2, 2, vec![[10.5, 20.25], [300.75, 15.0], [5.0, 400.5], [310.0, 390.0]], page)
            .expect("valid 2x2");
        let got = sample_deform_mesh_page_px_for_size(&quad, 0.333, 0.25, page);
        assert_eq!([got[0].to_bits(), got[1].to_bits()], [0x42d6032b, 0x42e24120]);
    }

    /// The sampled point is clamped to the overlay page bounds, and a degenerate grid samples the
    /// fixed `[0.5, 0.5]` fallback.
    #[test]
    fn typing_sampler_keeps_its_page_clamp_and_degenerate_fallback() {
        let page = [100usize, 100usize];
        // Built with a struct literal to skip `new`'s per-point clamp, so the SAMPLE clamp is observable.
        let mesh = TypingOverlayDeformMesh {
            cols: 2,
            rows: 2,
            points_px: vec![[-150.0, -150.0], [250.0, -150.0], [-150.0, 250.0], [250.0, 250.0]],
        };
        assert_eq!(sample_deform_mesh_page_px_for_size(&mesh, 0.0, 0.0, page), clamp_page_point([-150.0, -150.0], page));
        assert_ne!(clamp_page_point([-150.0, -150.0], page), [-150.0, -150.0]);
        assert_eq!(sample_deform_mesh_page_px_for_size(&mesh, 1.0, 1.0, page), clamp_page_point([250.0, 250.0], page));
        assert_eq!(sample_deform_mesh_page_px_for_size(&mesh, 0.5, 0.5, page), [50.0, 50.0]);
        let degenerate = TypingOverlayDeformMesh { cols: 1, rows: 3, points_px: vec![[1.0, 2.0]; 3] };
        assert_eq!(sample_deform_mesh_page_px_for_size(&degenerate, 0.3, 0.3, page), [0.5, 0.5]);
    }

    fn bits(p: [f32; 2]) -> [u32; 2] {
        [p[0].to_bits(), p[1].to_bits()]
    }

    /// The default (un-deformed) overlay quad in page UV and its 13×13 projective mesh, recorded
    /// before both delegated to `ms_models::layer_model::geometry`: unrotated, 90° with scale 2, an
    /// arbitrary rotation, a clamped off-page placement, and the scale floor + sub-EPSILON angle skip.
    #[test]
    fn default_overlay_mesh_output_is_unchanged() {
        type Case = ([f32; 2], [usize; 2], f32, f32, [usize; 2], [[u32; 2]; 4], [[u32; 2]; 5]);
        let cases: [Case; 5] = [
            (
                [500.5, 700.25], [301, 157], 1.0, 0.0, [1200, 1800],
                [[0x3e955555, 0x3eb0da74], [0x3f0ae148, 0x3eb0da74], [0x3f0ae148, 0x3edd82d8], [0x3e955555, 0x3edd82d8]],
                [[0x43af0000, 0x441b7000], [0x43bb8aaa, 0x441eb555], [0x43fa4000, 0x442f1000], [0x440ff000, 0x44325555], [0x4422c000, 0x4442b000]],
            ),
            (
                [500.5, 700.25], [301, 157], 2.0, 90.0, [1200, 1800],
                [[0x3f0c4444, 0x3e6320ff], [0x3f0c4444, 0x3f0e6666], [0x3e928f5c, 0x3f0e6666], [0x3e928f5c, 0x3e6320ff]],
                [[0x44246000, 0x43c7a000], [0x441dd556, 0x43e0b556], [0x43fa4000, 0x442f1000], [0x43ed2aaa, 0x4454afff], [0x43abc000, 0x447a4fff]],
            ),
            (
                [1234.75, 88.5], [640, 96], 0.85, 40.107, [1500, 900],
                [[0x3f33b622, 0xbe062e5d], [0x3f7ab8b4, 0x3e844764], [0x3f71bff8, 0x3ea7c8ad], [0x3f2abd66, 0xbd7caf28]],
                [[0x44839fe6, 0xc2ebdd7f], [0x44876940, 0xc2a70dea], [0x449a5800, 0x42b10003], [0x44a6cc6a, 0x4335507f], [0x44b1101a, 0x43937760]],
            ),
            (
                [10.0, 10.0], [33, 77], 1.5, -143.24, [200, 300],
                [[0xbcc1dbae, 0x3e729d3c], [0xbe63468d, 0x3e0d7f66], [0x3dfd43b8, 0xbe2e58f7], [0x3ea4d67a, 0xbd927644]],
                [[0xc09773a0, 0x428e2821], [0xc011c0b4, 0x42739837], [0x41200002, 0x411fffff], [0x40bb1263, 0xc0a3beec], [0x41c5dce9, 0xc24c5043]],
            ),
            (
                [300.0, 300.0], [100, 50], 0.005, 1e-8, [600, 600],
                [[0x3eff92c6, 0x3effc963], [0x3f00369d, 0x3effc963], [0x3f00369d, 0x3f001b4f], [0x3eff92c6, 0x3f001b4f]],
                [[0x4395c000, 0x4395e000], [0x4395caaa, 0x4395e555], [0x4395ffff, 0x43960001], [0x43961fff, 0x43960556], [0x43964000, 0x43962003]],
            ),
        ];
        for (center, size, scale, deg, page, want_quad, want_mesh) in cases {
            assert_eq!(default_quad_uv_for_page(center, size, scale, deg, page).map(bits), want_quad, "{center:?} {deg}");
            let mesh = default_deform_mesh_for_page(center, size, scale, deg, page);
            assert_eq!((mesh.cols, mesh.rows), (13, 13));
            let got = [0usize, 14, 84, 100, 168].map(|i| bits(mesh.points_px[i]));
            assert_eq!(got, want_mesh, "{center:?} {deg}");
        }
    }

    /// The vector-warp lattice sampler, bit-exact with the mesh sampler on the same grid (bits recorded
    /// before it delegated), and its own identity fallback for a degenerate grid.
    #[test]
    fn vector_lattice_sampler_output_is_unchanged() {
        let points = mesh_13_points();
        let cases: [([f32; 2], [u32; 2]); 4] = [
            ([0.123, 0.987], [0x438c251f, 0x440c52b9]),
            ([0.618_034, 0.381_966_1], [0x43ce19a9, 0x4387dfbd]),
            ([-0.2, 0.4], [0x43096666, 0x4383999a]),
            ([0.95, 1.25], [0x44232999, 0x441b419a]),
        ];
        for (tuv, want) in cases {
            assert_eq!(bits(sample_points_norm_bilinear(&points, 13, 13, tuv[0], tuv[1])), want, "{tuv:?}");
        }
        assert_eq!(sample_points_norm_bilinear(&points, 13, 12, 0.4, 0.6), [0.4, 0.6]);
    }
}
