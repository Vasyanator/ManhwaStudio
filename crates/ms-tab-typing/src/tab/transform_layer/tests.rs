/*
File: tab/transform_layer/tests.rs

Purpose:
Unit tests of the typing tab's transformation-layer side: the pure editor and preset math, the
placement intent of bound layers, the outline clip sampling and the "fully clipped draws empty" rule
(S-141, page mask included), and the doc round trips — create at a click, a text dropped onto a
transformation layer binds and is warped, a bound text moves in flat space, dragging it off unbinds,
the warp switch and its undo, and the undo gate during an editor drag; the grid mode — lattice
handles, a lattice point drag (derived interior preview, fold refused, one step), the rotation handle
and its drag, and the panel's mode / lattice size / interior writes; the contour mode — handle looks
by role, handles per view, its grid lines (contour, rings, spokes), its rotation centre, the panel's
three modes and count rules, its doc writes (mode, counts, a handle drag; one step each) and the
not-star-shaped refusal message; the «Векторный» kind — the route owner, the page mesh's accuracy
against the exact mapping and its effect scale, the product key, the PSD case and the panel's write
of the kind.
*/

use super::create::{ELLIPSE_HANDLES_DEFAULT, SourcePreset, clamp_ellipse_rotation, default_quad, default_quad_side, ellipse_rotation_max_deg, free_default_name, preset_source, quad_uv_size};
use super::create::SurfaceWrite;
use super::editor::{GridHandleLook, box_corners, box_handle_offset, box_side_midpoints, drag_working, grid_centre, grid_corners, grid_handle_look, grid_lines_flat, handle_kinds, insert_vertex, insert_vertex_on_shape_edge, nearest_edge, remove_vertex, rotation_handle, source_on_page, is_repeat_click, pick_on_click, press_target, surfaces_at, working_body};
use super::panel::{MODE_CHOICES, contour_count_ranges, contour_counts_write, contour_density_range, mesh_size_write, mode_write, take_when_idle};
use super::*;
use crate::tab::tests::{layer_with_doc_text_nodes, overlay_idx_of, remove_fixture_dir, undo_test_view};
use ms_models::layer_model::manifest::{DeformRec, TransformRec};
use ms_models::layer_model::surface::clip::outline_coverage;
use ms_models::layer_model::surface::mapping::Homography;
use ms_models::layer_model::surface::contour::{CONTOUR_MAX_COUNT, CONTOUR_MAX_PER_SIDE, CONTOUR_MAX_RINGS, CONTOUR_MIN_COUNT};
use ms_models::layer_model::surface::{ContourDensity, ContourGrid, MeshGrid, SurfaceMode, SurfaceParamsValue, mesh, source};

/// An axis-aligned 40×20 mapping quad at (30, 40) with its own pixel size as flat size (scale 1).
fn square_homography() -> SurfaceMapping {
    let quad = [[30.0, 40.0], [70.0, 40.0], [70.0, 60.0], [30.0, 60.0]];
    SurfaceMapping::Homography(Homography::from_quad(quad, quad_uv_size(&quad)).expect("a convex quad"))
}

/// The quad of a perspective grid (panics on a mesh or contour grid: a test fixture).
fn quad_of(grid: &SurfaceGrid) -> [[f32; 2]; 4] {
    match grid {
        SurfaceGrid::Quad(quad) => *quad,
        SurfaceGrid::Mesh(_) | SurfaceGrid::Contour(_) => panic!("a perspective fixture"),
    }
}

fn binding(warp_disabled: bool) -> SurfaceBindingRec {
    SurfaceBindingRec { surface_uid: "s".into(), u: 10.0, v: 5.0, rotation: 0.0, scale: 1.0, warp_disabled }
}

#[test]
fn a_new_layer_quad_is_centred_on_the_click_and_keeps_its_pixel_size_in_flat_space() {
    let quad = default_quad([50.0, 50.0], 40.0);
    assert_eq!(quad, [[30.0, 30.0], [70.0, 30.0], [70.0, 70.0], [30.0, 70.0]]);
    assert_eq!(quad_uv_size(&quad), [40.0, 40.0]);
    // A tiny page still gets a usable layer.
    assert_eq!(default_quad_side(None, [10, 10]), 32.0);
}

#[test]
fn a_new_layer_is_a_square_sized_by_the_visible_area_not_by_a_long_page() {
    // A webtoon page 800 px wide and 20000 px tall seen through a 400 page-px viewport: the side
    // follows the view (0.35 × 400), not the page height.
    assert_eq!(default_quad_side(Some(400.0), [800, 20000]), 140.0);
    // Zoomed in further (viewport 100 page px): the layer shrinks with the view, floored.
    assert_eq!(default_quad_side(Some(100.0), [800, 20000]), 35.0);
    assert_eq!(default_quad_side(Some(20.0), [800, 20000]), 32.0);
    // No viewport yet: the page's shorter side decides (0.4 × 800).
    assert_eq!(default_quad_side(None, [800, 20000]), 320.0);
    // A bad measurement falls back the same way.
    assert_eq!(default_quad_side(Some(f32::NAN), [800, 20000]), 320.0);
}

#[test]
fn a_new_layer_takes_the_smallest_free_number_of_its_page() {
    let name = |n: usize| format!("Layer {n}");
    assert_eq!(free_default_name(&[], name), "Layer 1");
    assert_eq!(free_default_name(&["Layer 1", "Layer 3"], name), "Layer 2", "a deleted layer's number is reused");
    assert_eq!(free_default_name(&["Layer 2", "Layer 1"], name), "Layer 3");
    assert_eq!(free_default_name(&["Mine", "Layer 1"], name), "Layer 2", "renamed layers free their number");
}

#[test]
fn source_presets_fill_the_current_source_box() {
    for (preset, vertices, smooth) in [(SourcePreset::Rectangle, 4, false), (SourcePreset::Triangle, 3, false), (SourcePreset::Ellipse { handles: 4, rotation_deg: 0.0 }, 4, true)] {
        let shape = preset_source(preset, [80.0, 30.0]);
        assert_eq!((shape.points.len(), shape.smooth), (vertices, smooth), "{preset:?}");
        let size = source::source_size(&shape.points, shape.smooth);
        assert!((size[0] - 80.0).abs() < 1e-3 && (size[1] - 30.0).abs() < 1e-3, "{preset:?} keeps the box size: {size:?}");
    }
}

#[test]
fn a_drag_rebuilds_its_working_copy_from_the_base() {
    let quad = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]];
    let grid = SurfaceGrid::Quad(quad);
    let src = source::rectangle(10.0, 10.0);
    let display = [100.0, 0.0];
    let work = |kind, press: [f32; 2], pointer: [f32; 2]| {
        let (g, p, d) = drag_working(kind, &grid, &src, false, display, press, pointer).expect("valid");
        (quad_of(&g), p, d)
    };
    let (q, p, d) = work(SurfaceDragKind::GridCorner(2), [10.0, 10.0], [13.0, 14.0]);
    assert_eq!((q[2], q[0], p.clone(), d), ([13.0, 14.0], [0.0, 0.0], src.clone(), display), "a grid corner moves alone");
    let (q, p, _) = work(SurfaceDragKind::Grid, [5.0, 5.0], [6.0, 7.0]);
    assert_eq!((q[0], q[3], p), ([1.0, 2.0], [1.0, 12.0], src.clone()), "the whole grid moves, the source does not");
    let (q, p, d) = work(SurfaceDragKind::SourceBody, [105.0, 5.0], [125.0, 15.0]);
    assert_eq!((q, p, d), (quad, src.clone(), [120.0, 10.0]), "the source body moves only its display");
    let (_, p, _) = work(SurfaceDragKind::SourceVertex(1), [110.0, 0.0], [112.0, 1.0]);
    assert_eq!(p[1], [12.0, 1.0]);
    // The bottom-right box corner dragged by (+10, +5): the box doubles in width, the top-left fixed.
    let (q, p, _) = work(SurfaceDragKind::SourceCorner(2), [110.0, 10.0], [120.0, 15.0]);
    assert_eq!((q, source::source_size(&p, false), box_corners(&p).map(|c| c[0])), (quad, [20.0, 15.0], Some([0.0, 0.0])));
    // Back to the press restores the base; a flipped box is refused.
    assert_eq!(work(SurfaceDragKind::Grid, [5.0, 5.0], [5.0, 5.0]), (quad, src.clone(), display));
    assert!(drag_working(SurfaceDragKind::SourceCorner(2), &grid, &src, false, display, [110.0, 10.0], [90.0, 10.0]).is_none());
    // The right side's middle dragged by (+10, +7): only the width grows, the left side fixed and the
    // vertical pointer motion ignored.
    let (q, p, _) = work(SurfaceDragKind::SourceSide(1), [110.0, 5.0], [120.0, 12.0]);
    assert_eq!((q, source::source_size(&p, false), box_corners(&p).map(|c| c[0])), (quad, [20.0, 10.0], Some([0.0, 0.0])));
    // The top side's middle dragged up by 5: only the height grows, the bottom side fixed.
    let (_, p, _) = work(SurfaceDragKind::SourceSide(0), [105.0, 0.0], [130.0, -5.0]);
    assert_eq!((source::source_size(&p, false), box_side_midpoints(&p).map(|m| m[2])), ([10.0, 15.0], Some([5.0, 10.0])));
    // A side dragged past the opposite one is refused.
    assert!(drag_working(SurfaceDragKind::SourceSide(3), &grid, &src, false, display, [100.0, 5.0], [115.0, 5.0]).is_none());
    // A folded grid makes no usable body.
    let (q, p, d) = work(SurfaceDragKind::GridCorner(0), [0.0, 0.0], [20.0, 20.0]);
    assert!(working_body(&SurfaceGrid::Quad(q), &p, false, d).is_none());
}

#[test]
fn the_views_choose_the_handles_and_the_outline_has_none() {
    let quad = SurfaceGrid::Quad([[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]]);
    let source_page = source_on_page(&source::triangle(8.0, 4.0), [50.0, 0.0]);
    let count = |grid: bool, src: bool, pick: fn(&SurfaceDragKind) -> bool| handle_kinds(&quad, &source_page, &source_page, grid, src).iter().filter(|(kind, _)| pick(kind)).count();
    let grid_corner = |kind: &SurfaceDragKind| matches!(kind, SurfaceDragKind::GridCorner(_));
    let source_handle = |kind: &SurfaceDragKind| matches!(kind, SurfaceDragKind::SourceVertex(_) | SurfaceDragKind::SourceCorner(_) | SurfaceDragKind::SourceSide(_));
    assert_eq!((count(true, true, grid_corner), count(true, true, source_handle)), (4, 3 + 4 + 4));
    assert_eq!((count(false, true, grid_corner), count(false, true, source_handle)), (0, 11), "a hidden grid has no handles");
    assert_eq!((count(true, false, grid_corner), count(true, false, source_handle)), (4, 0), "a hidden source has no handles");
    assert!(handle_kinds(&quad, &source_page, &source_page, false, false).is_empty(), "both hidden: only the outline is drawn, with no handle");
}

#[test]
fn vertices_are_added_on_an_edge_and_never_removed_below_three() {
    let square = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]];
    let (edge, on) = nearest_edge(&square, [5.0, -1.0], 2.0).expect("near the top edge");
    assert_eq!((edge, on), (0, [5.0, 0.0]));
    assert!(nearest_edge(&square, [5.0, 5.0], 2.0).is_none(), "the middle is far from every edge");
    let five = insert_vertex(&square, edge, on);
    assert_eq!(five, vec![[0.0, 0.0], [5.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]]);
    let four = remove_vertex(&five, 1).expect("five vertices can lose one");
    assert_eq!(four, square);
    let three = remove_vertex(&four, 0).expect("four can lose one");
    assert_eq!(three.len(), 3);
    assert!(remove_vertex(&three, 0).is_none(), "never below three");
}

/// A projected 10×10 transformation layer at the origin for the hit tests (`active`: has a usable
/// mapping; `visible`: its doc visibility).
fn hit_surface(uid: &str, z: u32, visible: bool, active: bool) -> ProjectedSurface {
    ProjectedSurface {
        uid: uid.into(),
        name: uid.into(),
        z,
        visible,
        outline_px: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]],
        mapping: SurfaceMappingRec::Unknown(serde_json::Value::Null),
        source: None,
        transform_kind: SurfaceTransformKind::Raster,
        active_mapping: active.then(square_homography),
    }
}

#[test]
fn the_canvas_hits_visible_active_layers_topmost_first() {
    let surfaces = [hit_surface("low", 1, true, true), hit_surface("high", 4, true, true), hit_surface("mid", 2, true, true), hit_surface("hidden", 9, false, true), hit_surface("inert", 8, true, false)];
    assert_eq!(surfaces_at(&surfaces, [5.0, 5.0]), vec![1, 2, 0], "by Z, hidden and inert layers skipped");
    assert!(surfaces_at(&surfaces, [50.0, 5.0]).is_empty());
}

#[test]
fn a_repeated_click_cycles_down_through_overlapping_layers_and_wraps() {
    let surfaces = [hit_surface("low", 1, true, true), hit_surface("high", 4, true, true), hit_surface("mid", 2, true, true)];
    let hits = surfaces_at(&surfaces, [5.0, 5.0]);
    let uid = |idx: Option<usize>| idx.map(|idx| surfaces[idx].uid.clone());
    // A first click (or one elsewhere) takes the topmost, whatever is selected.
    assert_eq!(uid(pick_on_click(&surfaces, &hits, None, false)), Some("high".into()));
    assert_eq!(uid(pick_on_click(&surfaces, &hits, Some("mid"), false)), Some("high".into()), "a click elsewhere starts from the top");
    // Repeats step down from the selected one, then wrap to the top.
    assert_eq!(uid(pick_on_click(&surfaces, &hits, Some("high"), true)), Some("mid".into()));
    assert_eq!(uid(pick_on_click(&surfaces, &hits, Some("mid"), true)), Some("low".into()));
    assert_eq!(uid(pick_on_click(&surfaces, &hits, Some("low"), true)), Some("high".into()), "wraps around");
    // A repeat whose selection is not under the point starts from the top.
    assert_eq!(uid(pick_on_click(&surfaces, &hits, Some("elsewhere"), true)), Some("high".into()));
    assert_eq!(pick_on_click(&surfaces, &[], Some("high"), true), None);
    // A press drags / opens the menu of the selected layer where it is hit, else the topmost.
    assert_eq!(uid(press_target(&surfaces, &hits, Some("low"))), Some("low".into()));
    assert_eq!(uid(press_target(&surfaces, &hits, None)), Some("high".into()));
}

#[test]
fn a_click_repeats_within_a_few_screen_points_at_any_zoom() {
    assert!(!is_repeat_click(None, [5.0, 5.0], 1.0), "no previous click");
    assert!(is_repeat_click(Some([5.0, 5.0]), [8.0, 5.0], 1.0), "3 screen points away");
    assert!(!is_repeat_click(Some([5.0, 5.0]), [8.0, 5.0], 2.0), "the same page distance is 6 screen points zoomed in");
    assert!(is_repeat_click(Some([5.0, 5.0]), [12.0, 5.0], 0.5), "and 3.5 zoomed out");
}

#[test]
fn a_bound_warping_layer_is_placed_without_its_materialized_mesh() {
    let transform = TransformRec { cx: 1.0, cy: 2.0, rotation: 0.0, scale: 1.0 };
    let mesh = DeformRec { cols: 2, rows: 2, points_px: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]] };
    let bound = NodeGeometry::new(transform, Some(mesh.clone())).with_surface_binding(Some(binding(false)));
    assert!(matches!(placement_intent(&bound), PlacementIntent::Affine { deform: None, .. }));
    let own = NodeGeometry::new(transform, Some(mesh.clone()));
    assert!(matches!(placement_intent(&own), PlacementIntent::Affine { deform: Some(_), .. }), "an own mesh is kept (never bound)");
    let warp_off = NodeGeometry::new(transform, Some(mesh)).with_surface_binding(Some(binding(true)));
    assert!(matches!(placement_intent(&warp_off), PlacementIntent::Affine { deform: Some(_), .. }), "a warp-disabled layer's mesh is its own");
    assert!(TypingTextOverlayLayer::own_transform_blocked(Some(&binding(false))));
    assert!(!TypingTextOverlayLayer::own_transform_blocked(Some(&binding(true))));
    assert!(!TypingTextOverlayLayer::own_transform_blocked(None));
}

#[test]
fn a_page_drag_becomes_the_exact_flat_step() {
    let homography = square_homography();
    let step = flat_delta(&homography, [40.0, 45.0], [5.0, -2.0]).expect("inside the horizon");
    assert!((step[0] - 5.0).abs() < 1e-3 && (step[1] + 2.0).abs() < 1e-3, "{step:?}");
    let (transform, deform) = placement_of(&binding(false), &homography, [4, 2]).expect("materialized");
    assert!((transform.cx - 40.0).abs() < 1e-3 && (transform.cy - 45.0).abs() < 1e-3);
    assert!(deform.is_some(), "a warping binding is materialized as a mesh");
    let (_, deform) = placement_of(&binding(true), &homography, [4, 2]).expect("flat");
    assert!(deform.is_none(), "a warp-disabled binding is placed flat");
}

#[test]
fn the_outline_clip_keeps_the_inside_and_empties_a_layer_fully_outside() {
    // A 4×2 straight-RGBA layer drawn over page px [10, 14) × [10, 12).
    let mesh = [[10.0, 10.0], [14.0, 10.0], [10.0, 12.0], [14.0, 12.0]];
    let opaque = [200u8, 100, 50, 255].repeat(8);
    let inside = outline_coverage(&[[0.0, 0.0], [20.0, 0.0], [20.0, 20.0], [0.0, 20.0]], [30, 30], 2).expect("coverage");
    let mut rgba = opaque.clone();
    assert!(clip::apply_coverage_to_rgba(&mut rgba, [4, 2], 2, 2, &mesh, &inside));
    assert_eq!(rgba, opaque, "fully inside: untouched");
    let elsewhere = outline_coverage(&[[20.0, 20.0], [29.0, 20.0], [29.0, 29.0], [20.0, 29.0]], [30, 30], 2).expect("coverage");
    let mut rgba = opaque.clone();
    assert!(clip::apply_coverage_to_rgba(&mut rgba, [4, 2], 2, 2, &mesh, &elsewhere));
    assert!(rgba.chunks(4).all(|px| px[3] == 0), "fully outside: EMPTY, never unclipped");
    let mut image = ColorImage::filled([4, 2], Color32::from_rgba_premultiplied(100, 50, 25, 255));
    assert!(clip::apply_coverage_to_color_image(&mut image, 2, 2, &mesh, &elsewhere));
    assert!(image.pixels.iter().all(|px| *px == Color32::TRANSPARENT), "the premultiplied form too");
}

/// S-141: a layer fully outside a painted page mask exports EMPTY; a page whose mask has no painted
/// pixel clips nothing.
#[test]
fn a_layer_fully_outside_the_page_mask_is_empty_and_a_cleared_mask_clips_nothing() {
    let mut data = vec![0u8; 10 * 10];
    data[0] = 255; // one painted pixel in the top-left corner
    let mask = crate::mask::TypingMaskExportPage { width: 10, height: 10, data };
    let mesh = TypingOverlayDeformMesh { cols: 2, rows: 2, points_px: vec![[6.0, 6.0], [9.0, 6.0], [6.0, 9.0], [9.0, 9.0]] };
    let rgba = [10u8, 20, 30, 255].repeat(4);
    let clipped = export::export_clip_overlay_rgba_if_needed(&mask, [2, 2], &rgba, &mesh).expect("a painted mask clips");
    assert!(clipped.chunks(4).all(|px| px[3] == 0), "nothing of the layer is inside: it exports empty");
    let cleared = crate::mask::TypingMaskExportPage { width: 10, height: 10, data: vec![0; 100] };
    assert!(export::export_clip_overlay_rgba_if_needed(&cleared, [2, 2], &rgba, &mesh).is_none(), "a cleared mask is no mask");
}

/// Wires the fixture's text `ta` (4×3 at (10, 20)) on a 100×100 page and a transformation layer
/// created at (50, 50) (quad x 30..70, y 37.5..62.5, flat scale 1). Returns the surface uid.
fn layer_with_text_and_surface(dir: &std::path::Path) -> (TypingTextOverlayLayer, Arc<Mutex<LayerDoc>>, String) {
    let (mut layer, doc) = layer_with_doc_text_nodes(dir, &["ta"]);
    assert!(layer.create_transform_layer_at(0, [50.0, 50.0]), "the transformation layer is created");
    let uid = layer.transform_layers.page_surfaces(0)[0].uid.clone();
    (layer, doc, uid)
}

fn doc_binding(doc: &Arc<Mutex<LayerDoc>>, uid: &str) -> Option<SurfaceBindingRec> {
    doc.lock().expect("doc lock").node_geometry(0, uid).and_then(|placed| placed.surface_binding)
}

#[test]
fn creating_at_a_click_adds_a_top_layer_selects_it_and_asks_for_the_mode() {
    let dir = std::env::temp_dir().join(format!("typ_tl_create_{}", std::process::id()));
    let (mut layer, doc, uid) = layer_with_text_and_surface(&dir);
    {
        let guard = doc.lock().expect("doc lock");
        let page = guard.page(0).expect("resident");
        let surface = page.nodes.iter().find(|node| node.uid == uid).expect("the surface node");
        assert!(page.nodes.iter().all(|node| node.z <= surface.z), "on top of the stack");
        assert!(guard.can_undo(), "the add is one undo step");
    }
    assert_eq!(layer.transform_layers.selected(), Some((0, uid.as_str())));
    assert!(layer.transform_layers.take_mode_on_request(), "the panel is asked to turn the mode on");
    assert!(layer.unified_layer_rows(0).contains(&TypingLayerRow::Surface(0)), "listed in «Слои»");
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert!(layer.transform_layers.page_surfaces(0).is_empty(), "undo removes it again");
    remove_fixture_dir(&dir);
}

#[test]
fn a_text_dropped_on_a_transformation_layer_binds_moves_in_flat_space_and_unbinds_when_dragged_off() {
    let dir = std::env::temp_dir().join(format!("typ_tl_bind_{}", std::process::id()));
    let (mut layer, doc, surface_uid) = layer_with_text_and_surface(&dir);
    let idx = overlay_idx_of(&layer, "ta");
    let view = undo_test_view();

    // Drop: an unbound text dragged into the outline binds on release and is warped.
    assert!(layer.begin_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, TypingLayerMoveSource::Pointer, Some(Pos2::new(10.0, 20.0)), view));
    layer.drive_pointer_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, Pos2::new(50.0, 50.0), view, false);
    layer.settle_layer_move();
    let bound = doc_binding(&doc, "ta").expect("bound on drop");
    assert_eq!(bound.surface_uid, surface_uid);
    assert!(layer.overlays[idx].surface_binding.is_some(), "the runtime projects the binding");
    assert!(layer.overlays[idx].deform_mesh.is_some(), "the warp appears on drop");
    let flat_before = [bound.u, bound.v];

    // A move of the bound text changes its flat position, not an affine page placement.
    layer.selected_overlay_idx = Some(idx);
    assert!(layer.nudge_selected_layer([5.0, 0.0], view, false));
    layer.settle_layer_move();
    let moved = doc_binding(&doc, "ta").expect("still bound");
    assert!((moved.u - flat_before[0] - 5.0).abs() < 1e-2 && (moved.v - flat_before[1]).abs() < 1e-2, "{moved:?}");
    assert!(doc.lock().expect("doc lock").node_geometry(0, "ta").and_then(|placed| placed.deform).is_some(), "materialized in the doc");

    // Dragged off every transformation layer: unbound.
    let start = layer.overlays[idx].center_page_px;
    assert!(layer.begin_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, TypingLayerMoveSource::Pointer, Some(Pos2::new(start[0], start[1])), view));
    layer.drive_pointer_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, Pos2::new(start[0], start[1] + 30.0), view, false);
    layer.settle_layer_move();
    assert!(doc_binding(&doc, "ta").is_none(), "off the outline: unbound");
    assert!(layer.overlays[idx].surface_binding.is_none());

    // Each gesture was one step: undo rebinds.
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert!(doc_binding(&doc, "ta").is_some(), "undo restores the binding with its placement");
    remove_fixture_dir(&dir);
}

#[test]
fn a_layer_created_on_a_transformation_layer_binds_and_its_add_is_one_bound_step() {
    let dir = std::env::temp_dir().join(format!("typ_tl_create_bind_{}", std::process::id()));
    let (mut layer, doc, surface_uid) = layer_with_text_and_surface(&dir);
    // Stand-in for a landed create: the text node moved onto the layer without a placement (as the
    // create path inserts it), then the create settle binds it before the add is recorded.
    doc.lock().expect("doc lock").set_transform(0, "ta", TransformRec { cx: 50.0, cy: 50.0, rotation: 0.0, scale: 1.0 });
    layer.sync_from_doc(0, &doc.lock().expect("doc lock"));
    assert!(doc_binding(&doc, "ta").is_none(), "fixture: not bound yet");
    layer.bind_created_layer(0, "ta");
    assert_eq!(doc_binding(&doc, "ta").map(|b| b.surface_uid), Some(surface_uid));
    let idx = overlay_idx_of(&layer, "ta");
    assert!(layer.overlays[idx].surface_binding.is_some() && layer.overlays[idx].deform_mesh.is_some(), "warped at once");
    layer.record_node_added(0, "ta");
    let snapshot = doc.lock().expect("doc lock").node_snapshot(0, "ta").expect("node");
    assert!(snapshot.surface_binding.is_some(), "the recorded add carries the binding");
    remove_fixture_dir(&dir);
}

#[test]
fn a_re_rendered_bound_text_keeps_its_binding_and_takes_the_panel_rotation_and_scale() {
    let dir = std::env::temp_dir().join(format!("typ_tl_refit_{}", std::process::id()));
    let (mut layer, doc, first) = layer_with_text_and_surface(&dir);
    let idx = overlay_idx_of(&layer, "ta");
    let view = undo_test_view();
    assert!(layer.begin_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, TypingLayerMoveSource::Pointer, Some(Pos2::new(10.0, 20.0)), view));
    layer.drive_pointer_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, Pos2::new(50.0, 50.0), view, false);
    layer.settle_layer_move();
    assert_eq!(doc_binding(&doc, "ta").map(|b| b.surface_uid), Some(first.clone()), "fixture: bound to the first layer");
    // A second layer over the text, moved just above the text in Z: nearer than the first.
    assert!(layer.create_transform_layer_at(0, [50.0, 50.0]));
    let second = layer.transform_layers.page_surfaces(0).iter().find(|surface| surface.uid != first).expect("second").uid.clone();
    layer.move_node_in_unified_z(0, &second, false);
    let z_of = |uid: &str| doc.lock().expect("doc lock").node_snapshot(0, uid).expect("node").z;
    assert!(z_of(&second) < z_of(&first), "fixture: the second layer is nearer the text");

    // A re-render at a new size lands.
    let file_name = layer.overlays[idx].file_name.clone();
    let result = TypingEditOverlayResult {
        token: layer.edit_render_latest_token.load(std::sync::atomic::Ordering::Acquire),
        overlay_idx: idx,
        file_name,
        image_original_file_name: None,
        is_image_effects: false,
        user_scale: layer.overlays[idx].user_scale,
        rotation_deg: layer.overlays[idx].angle_deg,
        render_data_json: serde_json::json!({ "text": "ta" }),
        size_px: [6, 4],
        rgba: [0u8, 0, 0, 255].repeat(24),
        warnings: Vec::new(),
        extra: RenderedTextExtraInfo::default(),
    };
    assert!(layer.apply_edit_overlay_render_result(result));
    let binding = doc_binding(&doc, "ta").expect("still bound after the re-render");
    assert_eq!(binding.surface_uid, first, "a re-render never rebinds");
    let flat = [binding.u, binding.v];

    // A panel rotation / scale edit of the bound text lands with its render and sticks.
    let idx = overlay_idx_of(&layer, "ta");
    let result = TypingEditOverlayResult {
        token: layer.edit_render_latest_token.load(std::sync::atomic::Ordering::Acquire),
        overlay_idx: idx,
        file_name: layer.overlays[idx].file_name.clone(),
        image_original_file_name: None,
        is_image_effects: false,
        user_scale: 1.5,
        rotation_deg: 30.0,
        render_data_json: serde_json::json!({ "text": "ta" }),
        size_px: [6, 4],
        rgba: [0u8, 0, 0, 255].repeat(24),
        warnings: Vec::new(),
        extra: RenderedTextExtraInfo::default(),
    };
    assert!(layer.apply_edit_overlay_render_result(result));
    let binding = doc_binding(&doc, "ta").expect("still bound after the slider edit");
    assert_eq!(binding.surface_uid, first, "a slider edit never rebinds");
    assert_eq!([binding.u, binding.v], flat, "and keeps the flat position");
    assert!((binding.rotation - 30_f32.to_radians()).abs() < 1e-5 && (binding.scale - 1.5).abs() < 1e-5, "{binding:?}");
    let idx = overlay_idx_of(&layer, "ta");
    assert!((layer.overlays[idx].angle_deg - 30.0).abs() < 1e-3 && (layer.overlays[idx].user_scale - 1.5).abs() < 1e-5, "the slider value sticks after the projection");
    assert!(layer.overlays[overlay_idx_of(&layer, "ta")].surface_binding.as_ref().is_some_and(|b| b.surface_uid == first));
    remove_fixture_dir(&dir);
}

#[test]
fn the_warp_switch_places_the_layer_flat_and_back() {
    let dir = std::env::temp_dir().join(format!("typ_tl_warp_{}", std::process::id()));
    let (mut layer, doc, _) = layer_with_text_and_surface(&dir);
    let idx = overlay_idx_of(&layer, "ta");
    let view = undo_test_view();
    assert!(layer.begin_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, TypingLayerMoveSource::Pointer, Some(Pos2::new(10.0, 20.0)), view));
    layer.drive_pointer_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, Pos2::new(50.0, 50.0), view, false);
    layer.settle_layer_move();
    assert!(layer.toggle_layer_warp(0, BoundLayerRef::Overlay(idx)));
    assert!(doc_binding(&doc, "ta").is_some_and(|b| b.warp_disabled), "still bound, warp off");
    assert!(layer.overlays[idx].deform_mesh.is_none(), "no warp mesh: the layer ignores the surface");
    assert!(layer.toggle_layer_warp(0, BoundLayerRef::Overlay(idx)));
    assert!(doc_binding(&doc, "ta").is_some_and(|b| !b.warp_disabled));
    assert!(layer.overlays[idx].deform_mesh.is_some(), "warped again");
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert!(doc_binding(&doc, "ta").is_some_and(|b| b.warp_disabled), "the switch is one undo step");
    remove_fixture_dir(&dir);
}

#[test]
fn a_grid_corner_drag_blocks_undo_and_settles_one_step() {
    let dir = std::env::temp_dir().join(format!("typ_tl_drag_{}", std::process::id()));
    let (mut layer, doc, uid) = layer_with_text_and_surface(&dir);
    layer.transform_layers.set_mode_open(true);
    let (before, _) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(grid, src)| (quad_of(&grid), src.clone())).expect("active");
    layer.begin_surface_drag(0, &uid, SurfaceDragKind::GridCorner(0), before[0]);
    layer.update_surface_drag([before[0][0] - 5.0, before[0][1] - 5.0]);
    assert!(layer.undo_blocker().is_some(), "an open editor drag blocks undo");
    layer.settle_surface_drag();
    assert!(layer.undo_blocker().is_none());
    let (after, _) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(grid, src)| (quad_of(&grid), src.clone())).expect("active");
    assert_eq!(after[0], [before[0][0] - 5.0, before[0][1] - 5.0], "the doc holds the dragged corner");
    assert!(doc.lock().expect("doc lock").can_undo());
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert_eq!(layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(grid, _)| quad_of(&grid)), Some(before), "one undo step restores the grid");
    remove_fixture_dir(&dir);
}

/// Binds the fixture text to the layer (dropped at the grid centre); returns the overlay index.
fn bind_text_to_surface(layer: &mut TypingTextOverlayLayer) -> usize {
    let idx = overlay_idx_of(layer, "ta");
    let view = undo_test_view();
    assert!(layer.begin_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, TypingLayerMoveSource::Pointer, Some(Pos2::new(10.0, 20.0)), view));
    layer.drive_pointer_layer_move(TypingLayerMoveTarget::Overlay(idx), 0, Pos2::new(50.0, 50.0), view, false);
    layer.settle_layer_move();
    idx
}

/// The page-px width of overlay `idx`'s drawn mesh.
fn mesh_width(layer: &TypingTextOverlayLayer, idx: usize) -> f32 {
    let mesh = layer.overlays[idx].deform_mesh.as_ref().expect("warped");
    let xs = mesh.points_px.iter().map(|p| p[0]);
    xs.clone().fold(f32::MIN, f32::max) - xs.fold(f32::MAX, f32::min)
}

#[test]
fn dragging_the_source_moves_only_where_it_is_drawn() {
    let dir = std::env::temp_dir().join(format!("typ_tl_src_move_{}", std::process::id()));
    let (mut layer, doc, uid) = layer_with_text_and_surface(&dir);
    layer.transform_layers.set_mode_open(true);
    let idx = bind_text_to_surface(&mut layer);
    let geometry_before = doc.lock().expect("doc lock").node_geometry(0, "ta").expect("text");
    let (quad, src) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(quad, src)| (quad, src.clone())).expect("active");
    let outline = layer.transform_layers.surface(0, &uid).expect("projected").outline_px.clone();
    layer.begin_surface_drag(0, &uid, SurfaceDragKind::SourceBody, src.display_px);
    layer.update_surface_drag([src.display_px[0] + 15.0, src.display_px[1] + 7.0]);
    layer.settle_surface_drag();
    let surface = layer.transform_layers.surface(0, &uid).expect("projected").clone();
    let (quad_after, src_after) = surface.editable().map(|(quad, src)| (quad, src.clone())).expect("active");
    assert_eq!(src_after.display_px, [src.display_px[0] + 15.0, src.display_px[1] + 7.0], "the drawn source moved");
    assert_eq!((quad_after, src_after.points, surface.outline_px), (quad, src.points, outline), "grid, shape and outline untouched");
    assert!(undo::same_geometry(&doc.lock().expect("doc lock").node_geometry(0, "ta").expect("text"), &geometry_before), "the bound text did not move");
    assert!(layer.overlays[idx].surface_binding.is_some());
    remove_fixture_dir(&dir);
}

#[test]
fn a_bigger_source_shows_the_bound_text_smaller_and_leaves_the_grid() {
    let dir = std::env::temp_dir().join(format!("typ_tl_src_size_{}", std::process::id()));
    let (mut layer, doc, uid) = layer_with_text_and_surface(&dir);
    layer.transform_layers.set_mode_open(true);
    let idx = bind_text_to_surface(&mut layer);
    let width_before = mesh_width(&layer, idx);
    let binding_before = doc_binding(&doc, "ta").expect("bound");
    let (quad, src) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(quad, src)| (quad, src.clone())).expect("active");
    let size = source::source_size(&src.points, src.smooth);
    // The bottom-right box corner (page px of the drawn source) dragged out to double the width.
    let corner = [src.display_px[0] + size[0], src.display_px[1] + size[1]];
    layer.begin_surface_drag(0, &uid, SurfaceDragKind::SourceCorner(2), corner);
    layer.update_surface_drag([corner[0] + size[0], corner[1]]);
    layer.settle_surface_drag();
    let (quad_after, src_after) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(quad, src)| (quad, src.clone())).expect("active");
    assert_eq!(quad_after, quad, "the grid does not move");
    assert_eq!(source::source_size(&src_after.points, src_after.smooth), [size[0] * 2.0, size[1]]);
    let binding_after = doc_binding(&doc, "ta").expect("still bound");
    assert_eq!((binding_after.scale, binding_after.rotation), (binding_before.scale, binding_before.rotation), "the flat size of the text is kept");
    let idx = overlay_idx_of(&layer, "ta");
    let width_after = mesh_width(&layer, idx);
    assert!((width_after - width_before * 0.5).abs() < 0.5, "the text shows half as wide: {width_before} -> {width_after}");
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert_eq!(layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(_, src)| source::source_size(&src.points, src.smooth)), Some(size), "one undo step");
    remove_fixture_dir(&dir);
}

#[test]
fn a_preset_sets_the_source_shape_at_its_size() {
    let dir = std::env::temp_dir().join(format!("typ_tl_preset_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    let size = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(_, src)| source::source_size(&src.points, src.smooth)).expect("active");
    layer.apply_source_preset(0, &uid, SourcePreset::Triangle);
    let surface = layer.transform_layers.surface(0, &uid).expect("projected").clone();
    let src = surface.editable().map(|(_, src)| src.clone()).expect("active");
    assert_eq!((src.points.len(), source::source_size(&src.points, src.smooth)), (3, size));
    assert_eq!(surface.outline_px.len(), 3, "the derived outline follows the source");
    remove_fixture_dir(&dir);
}

#[test]
fn the_view_checkboxes_are_tab_preferences_with_shown_defaults() {
    let mut state = TypingTransformLayerState::default();
    assert!(state.grid_visible() && state.source_visible(), "both shown by default");
    state.set_view(false, true);
    assert!(!state.grid_visible() && state.source_visible());
}

#[test]
fn every_selection_asks_for_the_panel_tab_until_the_dock_confirms_it() {
    let mut state = TypingTransformLayerState::default();
    state.set_mode_open(true);
    assert!(!state.panel_focus_requested(), "nothing is selected yet");
    state.select(Some((0, "s1".to_owned())));
    assert!(state.panel_focus_requested());
    state.clear_panel_focus_request();
    // Re-selecting the SAME layer (the user switched to «Параметры» meanwhile) asks again.
    state.select(Some((0, "s1".to_owned())));
    assert!(state.panel_focus_requested(), "a repeated selection must bring the tab back");
    state.select(None);
    assert!(!state.panel_focus_requested(), "a cleared selection drops the request");
    state.select(Some((0, "s1".to_owned())));
    state.set_mode_open(false);
    assert!(!state.panel_focus_requested(), "leaving the mode drops the request");
}

#[test]
fn a_box_handle_steps_outward_only_where_another_handle_covers_it() {
    let corners = [Pos2::new(0.0, 0.0), Pos2::new(100.0, 0.0), Pos2::new(100.0, 80.0), Pos2::new(0.0, 80.0)];
    let sides = [Pos2::new(50.0, 0.0), Pos2::new(100.0, 40.0), Pos2::new(50.0, 80.0), Pos2::new(0.0, 40.0)];
    let centre = Pos2::new(50.0, 40.0);
    // A rectangle source: its vertices sit on every box corner, so every corner handle moves out,
    // and never inward; the side middles stay.
    for (i, corner) in corners.iter().enumerate() {
        let moved = *corner + box_handle_offset(SurfaceDragKind::SourceCorner(i), *corner, &corners);
        assert!(corners.iter().all(|other| other.distance(moved) >= 12.0), "corner {i} still overlaps: {moved:?}");
        assert!(moved.distance(centre) > corner.distance(centre), "corner {i} moved inward");
    }
    for (i, side) in sides.iter().enumerate() {
        assert_eq!(box_handle_offset(SurfaceDragKind::SourceSide(i), *side, &corners), Vec2::ZERO, "side {i}");
    }
    // A triangle's apex covers the top side's middle: that handle moves straight up, the corners stay.
    let apex = [Pos2::new(50.0, 0.0)];
    let top = box_handle_offset(SurfaceDragKind::SourceSide(0), sides[0], &apex);
    assert!(top.x == 0.0 && top.y < -12.0, "the top side handle must move up: {top:?}");
    assert!(corners.iter().enumerate().all(|(i, c)| box_handle_offset(SurfaceDragKind::SourceCorner(i), *c, &apex) == Vec2::ZERO));
    // Handles other than the box's are never moved.
    assert_eq!(box_handle_offset(SurfaceDragKind::SourceVertex(0), corners[0], &corners), Vec2::ZERO);
}

#[test]
fn a_double_click_on_a_smooth_curve_inserts_into_its_control_segment() {
    let controls = source::smooth_ellipse(200.0, 100.0, 4, 0.0);
    let shape = source::shape_polygon(&controls, true);
    // Edge 5 of the flattened curve lies on control segment 0 (top -> right), edge 17 on segment 1.
    let on_first = shape[5];
    let five = insert_vertex_on_shape_edge(&controls, true, 5, on_first);
    assert_eq!(five.len(), 5);
    assert_eq!((five[0], five[1], five[2]), (controls[0], on_first, controls[1]), "inserted between control points 0 and 1");
    let second = insert_vertex_on_shape_edge(&controls, true, source::SMOOTH_SAMPLES_PER_SEGMENT + 1, shape[17]);
    assert_eq!((second[1], second[2], second[3]), (controls[1], shape[17], controls[2]));
    // The closing segment's edges insert after the last control point.
    let last_edge = 4 * source::SMOOTH_SAMPLES_PER_SEGMENT - 1;
    assert_eq!(insert_vertex_on_shape_edge(&controls, true, last_edge, [1.0, 1.0])[4], [1.0, 1.0]);
    // A polygon source inserts on the edge itself.
    let square = source::rectangle(10.0, 10.0);
    assert_eq!(insert_vertex_on_shape_edge(&square, false, 2, [5.0, 10.0])[3], [5.0, 10.0]);
}

#[test]
fn a_smooth_source_box_drag_scales_its_curve_box() {
    let quad = SurfaceGrid::Quad([[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]]);
    // A 3-point curve bulges past its control triangle: the box handles use the CURVE's box.
    let (controls, _, size) = source::normalize(&[[10.0, 10.0], [30.0, 10.0], [20.0, 30.0]], true).expect("valid");
    let corner = box_corners(&source::shape_polygon(&controls, true)).expect("a box")[2];
    let display = [100.0, 0.0];
    let press = [corner[0] + display[0], corner[1] + display[1]];
    let (_, points, _) = drag_working(SurfaceDragKind::SourceCorner(2), &quad, &controls, true, display, press, [press[0] + size[0], press[1]]).expect("valid");
    let scaled = source::source_size(&points, true);
    assert!((scaled[0] - 2.0 * size[0]).abs() < 1e-3 && (scaled[1] - size[1]).abs() < 1e-3, "{size:?} -> {scaled:?}");
    assert_eq!(points.len(), 3, "control points are scaled, never flattened");
}

#[test]
fn the_ellipse_rotation_range_is_one_handle_step_and_a_count_change_clamps_it() {
    assert!((ellipse_rotation_max_deg(4) - 89.9).abs() < 1e-4);
    assert!((ellipse_rotation_max_deg(5) - 71.9).abs() < 1e-4);
    assert_eq!(clamp_ellipse_rotation(-3.0, 4), 0.0);
    assert_eq!(clamp_ellipse_rotation(f32::NAN, 4), 0.0);
    let mut state = TypingTransformLayerState::default();
    assert_eq!((state.ellipse_handles(), state.ellipse_rotation_deg()), (ELLIPSE_HANDLES_DEFAULT, 0.0), "4 handles, no rotation by default");
    state.set_ellipse_params(4, 80.0);
    assert_eq!(state.ellipse_rotation_deg(), 80.0);
    state.set_ellipse_params(5, state.ellipse_rotation_deg());
    assert!((state.ellipse_rotation_deg() - 71.9).abs() < 1e-4, "a count change clamps the rotation into 0..72°");
    state.set_ellipse_params(99, 0.0);
    assert_eq!(state.ellipse_handles(), 32, "the count is clamped to 3..=32");
    state.set_ellipse_params(1, 0.0);
    assert_eq!(state.ellipse_handles(), 3);
}

#[test]
fn the_ellipse_preset_is_smooth_and_its_parameters_regenerate_it() {
    let dir = std::env::temp_dir().join(format!("typ_tl_ellipse_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    let source_of = |layer: &TypingTextOverlayLayer| layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(_, src)| src.clone()).expect("active");
    let size = { let src = source_of(&layer); source::source_size(&src.points, src.smooth) };
    // A polygon source is not regenerated: the parameters only shape the next «Эллипс» press.
    layer.transform_layers.set_ellipse_params(6, 0.0);
    assert!(!layer.regenerate_smooth_ellipse(0, &uid));
    assert!(!source_of(&layer).smooth);
    layer.transform_layers.set_ellipse_params(4, 0.0);
    assert!(layer.apply_source_preset(0, &uid, SourcePreset::Ellipse { handles: layer.transform_layers.ellipse_handles(), rotation_deg: 0.0 }));
    let src = source_of(&layer);
    assert_eq!((src.points.len(), src.smooth), (4, true), "4 handles on a smooth source");
    // A count change regenerates it at the same box size, one undo step.
    layer.transform_layers.set_ellipse_params(7, 20.0);
    assert!(layer.regenerate_smooth_ellipse(0, &uid));
    let src = source_of(&layer);
    let regenerated = source::source_size(&src.points, src.smooth);
    assert_eq!((src.points.len(), src.smooth), (7, true));
    assert!((regenerated[0] - size[0]).abs() < 1e-2 && (regenerated[1] - size[1]).abs() < 1e-2, "the box is kept: {size:?} -> {regenerated:?}");
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert_eq!(source_of(&layer).points.len(), 4, "one undo step back to 4 handles");
    remove_fixture_dir(&dir);
}

/// A grid-mode transformation layer is projected with its lattice, shows its boundary handles,
/// moves whole through the editor drag (ONE `set_surface_grid` step) and keeps its mapping mode.
#[test]
fn a_grid_mode_layer_projects_its_lattice_and_moves_whole() {
    let dir = std::env::temp_dir().join(format!("typ_tl_mesh_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    layer.transform_layers.set_mode_open(true);
    let switched = layer.with_surface_doc(0, |doc| {
        let op = doc.set_surface_mode(0, &uid, ms_models::layer_model::surface::SurfaceMode::Mesh)?;
        doc.record_edit(op);
        Ok::<(), ms_models::layer_model::surface::SurfaceEditError>(())
    });
    assert!(matches!(switched, Some(Ok(()))));
    let surface = layer.transform_layers.surface(0, &uid).expect("projected");
    assert!(surface.active_mapping.as_ref().is_some_and(|mapping| !mapping.keeps_lines_straight()), "a grid-mode mapping");
    let (grid, src) = surface.editable().map(|(grid, src)| (grid, src.clone())).expect("active");
    let SurfaceGrid::Mesh(mesh) = &grid else {
        panic!("the projection holds the lattice");
    };
    assert_eq!(mesh.points_px.len(), mesh.cols * mesh.rows);
    let source_page = source_on_page(&src.points, src.display_px);
    assert_eq!(handle_kinds(&grid, &source_page, &source_page, true, false).len(), 8, "the 3×3 lattice's boundary handles (interior off)");
    // A whole-grid drag moves every lattice point by the pointer travel.
    let press = mesh.points_px[0];
    layer.begin_surface_drag(0, &uid, SurfaceDragKind::Grid, press);
    layer.update_surface_drag([press[0] + 7.0, press[1] - 3.0]);
    layer.settle_surface_drag();
    let (moved, _) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).expect("active");
    let expected = grid.translated([7.0, -3.0]);
    assert!(moved.points().iter().zip(expected.points().iter()).all(|(a, b)| (a[0] - b[0]).abs() < 1e-3 && (a[1] - b[1]).abs() < 1e-3), "{moved:?}");
    assert!(matches!(moved, SurfaceGrid::Mesh(_)), "the mode is kept");
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert_eq!(layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(grid, _)| grid), Some(grid), "one undo step restores the lattice");
    remove_fixture_dir(&dir);
}

/// A 3×3 lattice of the axis-aligned 40×20 square at (30, 40) (interior derived).
fn square_lattice(interior: bool) -> SurfaceGrid {
    let mut points_px = Vec::new();
    for row in 0..3u8 {
        for col in 0..3u8 {
            points_px.push([30.0 + 20.0 * f32::from(col), 40.0 + 10.0 * f32::from(row)]);
        }
    }
    SurfaceGrid::Mesh(MeshGrid { cols: 3, rows: 3, points_px, interior })
}

fn close(a: [f32; 2], b: [f32; 2]) -> bool {
    (a[0] - b[0]).abs() < 1e-3 && (a[1] - b[1]).abs() < 1e-3
}

#[test]
fn the_rotation_handle_sits_outward_off_the_middle_of_the_top_edge() {
    let quad = SurfaceGrid::Quad([[30.0, 40.0], [70.0, 40.0], [70.0, 60.0], [30.0, 60.0]]);
    assert_eq!(grid_centre(&quad), [50.0, 50.0], "the mean of the four corners");
    let (anchor, outward) = rotation_handle(&square_homography(), grid_centre(&quad)).expect("a handle");
    assert!(close(anchor, [50.0, 40.0]) && close(outward, [0.0, -1.0]), "{anchor:?} {outward:?}");
    // A grid-mode layer: the same square as a lattice gives the same place.
    let lattice = square_lattice(false);
    assert_eq!(grid_corners(&lattice), [[30.0, 40.0], [70.0, 40.0], [70.0, 60.0], [30.0, 60.0]]);
    let mapping = SurfaceMapping::from_rec(&lattice.to_rec([40.0, 20.0])).expect("a usable lattice");
    let (anchor, outward) = rotation_handle(&mapping, grid_centre(&lattice)).expect("a handle");
    assert!(close(anchor, [50.0, 40.0]) && close(outward, [0.0, -1.0]), "{anchor:?} {outward:?}");
    // Turned upside down, the flat top edge is at the bottom of the screen: the handle points down,
    // still away from the centre.
    let turned = quad.rotated_about([50.0, 50.0], std::f32::consts::PI);
    let SurfaceGrid::Quad(turned_quad) = turned else { panic!("a quad stays a quad") };
    let turned_mapping = SurfaceMapping::Homography(Homography::from_quad(turned_quad, [40.0, 20.0]).expect("a convex quad"));
    let (anchor, outward) = rotation_handle(&turned_mapping, [50.0, 50.0]).expect("a handle");
    assert!(close(anchor, [50.0, 60.0]) && close(outward, [0.0, 1.0]), "{anchor:?} {outward:?}");
}

#[test]
fn the_rotate_drag_turns_the_grid_about_its_centre_and_leaves_the_source() {
    let quad = SurfaceGrid::Quad([[30.0, 40.0], [70.0, 40.0], [70.0, 60.0], [30.0, 60.0]]);
    let src = source::rectangle(40.0, 20.0);
    // From straight above the centre (50, 50) to its right: a quarter turn clockwise on screen.
    let (grid, points, display) = drag_working(SurfaceDragKind::GridRotate, &quad, &src, false, [0.0, 0.0], [50.0, 30.0], [60.0, 50.0]).expect("a working copy");
    let expected = [[60.0, 30.0], [60.0, 70.0], [40.0, 70.0], [40.0, 30.0]];
    assert!(grid_corners(&grid).iter().zip(expected.iter()).all(|(a, b)| close(*a, *b)), "{grid:?}");
    assert_eq!((points, display), (src.clone(), [0.0, 0.0]), "the source is not turned");
    assert!(working_body(&grid, &src, false, [0.0, 0.0]).is_some(), "any orientation is usable");
    // A lattice turns as a whole too; back at the press it is the base again.
    let lattice = square_lattice(false);
    let (turned, _, _) = drag_working(SurfaceDragKind::GridRotate, &lattice, &src, false, [0.0, 0.0], [50.0, 30.0], [60.0, 50.0]).expect("a working copy");
    let reference = lattice.rotated_about([50.0, 50.0], std::f32::consts::FRAC_PI_2);
    assert!(turned.points().iter().zip(reference.points().iter()).all(|(a, b)| close(*a, *b)));
    let (back, _, _) = drag_working(SurfaceDragKind::GridRotate, &lattice, &src, false, [0.0, 0.0], [50.0, 30.0], [50.0, 30.0]).expect("a working copy");
    assert!(back.points().iter().zip(lattice.points().iter()).all(|(a, b)| close(*a, *b)));
}

#[test]
fn a_lattice_shows_its_interior_handles_only_when_they_are_free_and_only_with_the_grid() {
    let kinds = |grid: &SurfaceGrid, visible: bool| -> Vec<usize> {
        handle_kinds(grid, &[], &[], visible, false)
            .iter()
            .map(|(kind, _)| match kind {
                SurfaceDragKind::GridCorner(idx) => *idx,
                other => panic!("only grid handles: {other:?}"),
            })
            .collect()
    };
    assert_eq!(kinds(&square_lattice(false), true), vec![0, 1, 2, 3, 5, 6, 7, 8], "the boundary only");
    assert_eq!(kinds(&square_lattice(true), true), (0..9).collect::<Vec<_>>(), "every lattice point");
    assert!(kinds(&square_lattice(true), false).is_empty(), "a hidden grid has no handles");
    let lines = grid_lines_flat(&square_lattice(false), [40.0, 20.0]);
    assert_eq!(lines.len(), 6, "three lines each way pass through the 3×3 lattice");
    assert!(lines.iter().any(|line| line.iter().all(|p| (p[0] - 20.0).abs() < 1e-4)), "the middle column");
}

#[test]
fn a_boundary_drag_with_derived_interior_previews_the_model_interior() {
    let lattice = square_lattice(false);
    let src = source::rectangle(40.0, 20.0);
    // The top middle handle up by 4: the derived centre follows by half of it (Coons at a = b = 1/2).
    let (grid, _, _) = drag_working(SurfaceDragKind::GridCorner(1), &lattice, &src, false, [0.0, 0.0], [50.0, 40.0], [50.0, 36.0]).expect("a working copy");
    let SurfaceGrid::Mesh(moved) = &grid else { panic!("a lattice stays a lattice") };
    assert!(close(moved.points_px[1], [50.0, 36.0]) && close(moved.points_px[4], [50.0, 48.0]), "{moved:?}");
    assert_eq!(moved.points_px, mesh::coons_interior(3, 3, &moved.points_px), "the model's own derived interior");
}

/// Switches the fixture layer to «Сетка по прямоугольнику» through the panel's write; returns its lattice.
fn switch_to_grid_mode(layer: &mut TypingTextOverlayLayer, uid: &str) -> MeshGrid {
    assert!(layer.write_surface_edit(0, uid, SurfaceWrite::Mode(SurfaceMode::Mesh)));
    match layer.transform_layers.surface(0, uid).and_then(ProjectedSurface::editable).map(|(grid, _)| grid) {
        Some(SurfaceGrid::Mesh(mesh)) => mesh,
        other => panic!("a grid-mode layer: {other:?}"),
    }
}

#[test]
fn a_lattice_point_drag_keeps_its_last_valid_copy_and_settles_one_step() {
    let dir = std::env::temp_dir().join(format!("typ_tl_lattice_drag_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    layer.transform_layers.set_mode_open(true);
    let base = switch_to_grid_mode(&mut layer, &uid);
    let top_middle = base.points_px[1];
    layer.begin_surface_drag(0, &uid, SurfaceDragKind::GridCorner(1), top_middle);
    layer.update_surface_drag([top_middle[0], top_middle[1] - 3.0]);
    let valid = layer.transform_layers.drag.as_ref().map(|drag| drag.grid.clone()).expect("an open drag");
    assert!(close(valid.points()[1], [top_middle[0], top_middle[1] - 3.0]));
    // Far below the bottom row the lattice folds: the last valid copy stays.
    layer.update_surface_drag([top_middle[0], top_middle[1] + 200.0]);
    assert_eq!(layer.transform_layers.drag.as_ref().map(|drag| drag.grid.clone()), Some(valid.clone()), "a fold is refused");
    layer.settle_surface_drag();
    let settled = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(grid, _)| grid).expect("active");
    assert!(settled.points().iter().zip(valid.points().iter()).all(|(a, b)| close(*a, *b)), "the doc holds the previewed lattice");
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert_eq!(layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(grid, _)| grid), Some(SurfaceGrid::Mesh(base)), "one undo step");
    remove_fixture_dir(&dir);
}

#[test]
fn a_rotate_drag_settles_the_turned_grid_in_one_step() {
    let dir = std::env::temp_dir().join(format!("typ_tl_rotate_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    layer.transform_layers.set_mode_open(true);
    let (base, src) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(grid, src)| (grid, src.clone())).expect("active");
    let centre = grid_centre(&base);
    layer.begin_surface_drag(0, &uid, SurfaceDragKind::GridRotate, [centre[0], centre[1] - 20.0]);
    layer.update_surface_drag([centre[0] + 20.0, centre[1] - 20.0]);
    layer.settle_surface_drag();
    let (turned, settled_src) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(grid, src)| (grid, src.clone())).expect("active");
    let expected = base.rotated_about(centre, std::f32::consts::FRAC_PI_4);
    assert!(turned.points().iter().zip(expected.points().iter()).all(|(a, b)| close(*a, *b)), "{turned:?}");
    assert_eq!(settled_src, src, "the source is not turned");
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert_eq!(layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(grid, _)| grid), Some(base), "one undo step");
    remove_fixture_dir(&dir);
}

#[test]
fn the_panel_rules_write_only_real_changes() {
    assert!(mode_write(SurfaceMode::Perspective, SurfaceMode::Perspective).is_none());
    assert!(matches!(mode_write(SurfaceMode::Perspective, SurfaceMode::Mesh), Some(SurfaceWrite::Mode(SurfaceMode::Mesh))));
    let SurfaceGrid::Mesh(lattice) = square_lattice(false) else { panic!("a lattice") };
    assert!(mesh_size_write(&lattice, 3, 3).is_none(), "the current size writes nothing");
    assert!(matches!(mesh_size_write(&lattice, 5, 3), Some(SurfaceWrite::MeshSize { cols: 5, rows: 3 })));
    assert!(matches!(mesh_size_write(&lattice, 40, 1), Some(SurfaceWrite::MeshSize { cols: 9, rows: 2 })), "clamped into the lattice range");
    let mut pending = Some(4);
    assert_eq!(take_when_idle(true, &mut pending), None, "held while a widget is worked");
    assert_eq!((take_when_idle(false, &mut pending), pending), (Some(4), None), "taken once idle");
}

#[test]
fn the_panel_writes_switch_the_mode_resize_and_free_the_interior_one_step_each() {
    let dir = std::env::temp_dir().join(format!("typ_tl_panel_mesh_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    let grid_of = |layer: &TypingTextOverlayLayer| layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(grid, _)| grid).expect("active");
    let quad = grid_of(&layer);
    let lattice = switch_to_grid_mode(&mut layer, &uid);
    assert_eq!((lattice.cols, lattice.rows, lattice.interior), (3, 3, false), "«Сетка по прямоугольнику» starts as 3×3 with the interior derived");
    assert_eq!(grid_corners(&SurfaceGrid::Mesh(lattice.clone())), grid_corners(&quad), "the shape is kept");
    assert!(layer.write_surface_edit(0, &uid, SurfaceWrite::MeshSize { cols: 5, rows: 4 }));
    assert!(matches!(grid_of(&layer), SurfaceGrid::Mesh(MeshGrid { cols: 5, rows: 4, interior: false, .. })));
    assert!(layer.write_surface_edit(0, &uid, SurfaceWrite::MeshInterior(true)));
    assert!(matches!(grid_of(&layer), SurfaceGrid::Mesh(MeshGrid { cols: 5, rows: 4, interior: true, .. })));
    assert!(layer.write_surface_edit(0, &uid, SurfaceWrite::Mode(SurfaceMode::Perspective)));
    let back = grid_of(&layer);
    assert!(matches!(back, SurfaceGrid::Quad(_)) && grid_corners(&back).iter().zip(grid_corners(&quad).iter()).all(|(a, b)| close(*a, *b)), "the four corners are kept");
    // Four steps, undone one by one back to the perspective quad.
    for _ in 0..4 {
        assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    }
    assert_eq!(grid_of(&layer), quad);
    remove_fixture_dir(&dir);
}

/// A contour grid over the 40×20 box at (30, 40) mapped 1:1: a rectangle source (`per_side` extra
/// handles per side, so `4 * (per_side + 1)` boundary handles), `rings` inner rings shrunk toward the
/// box centre, and the centre when `rings >= 1`.
fn square_contour(per_side: usize, rings: usize) -> SurfaceGrid {
    let n = per_side + 1;
    let mut flat_uv = Vec::new();
    // Clockwise from the top-left corner, `n` handles per side (the side's start vertex first).
    let corners = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    for side in 0..4 {
        let (a, b): ([f32; 2], [f32; 2]) = (corners[side], corners[(side + 1) % 4]);
        for k in 0..n {
            // Tiny counts: the conversions are exact.
            let f = k as f32 / n as f32;
            flat_uv.push([a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f]);
        }
    }
    let page = |uv: [f32; 2]| [30.0 + uv[0] * 40.0, 40.0 + uv[1] * 20.0];
    let mut points_px = Vec::new();
    for ring in 0..=rings {
        let t = ring as f32 / (rings + 1) as f32;
        points_px.extend(flat_uv.iter().map(|uv| page([uv[0] + (0.5 - uv[0]) * t, uv[1] + (0.5 - uv[1]) * t])));
    }
    if rings >= 1 {
        points_px.push(page([0.5, 0.5]));
    }
    SurfaceGrid::Contour(ContourGrid { density: ContourDensity::PerSide(per_side), rings, flat_uv, centre_uv: [0.5, 0.5], points_px })
}

#[test]
fn contour_handles_are_drawn_by_role_and_only_with_the_grid_shown() {
    let grid = square_contour(1, 1);
    // 8 boundary handles (4 vertices + 4 side middles), one ring of 8, the centre.
    assert_eq!(grid.points().len(), 17);
    assert_eq!(grid_handle_look(&grid, 0), GridHandleLook::Vertex, "a polygon vertex");
    assert_eq!(grid_handle_look(&grid, 1), GridHandleLook::OnSide, "between two vertices");
    assert_eq!(grid_handle_look(&grid, 2), GridHandleLook::Vertex);
    assert_eq!(grid_handle_look(&grid, 8), GridHandleLook::Ring, "the inner ring");
    assert_eq!(grid_handle_look(&grid, 16), GridHandleLook::Centre);
    // A smooth contour has no vertices: every boundary handle is a full one.
    let SurfaceGrid::Contour(mut smooth) = square_contour(1, 0) else { panic!("a contour") };
    smooth.density = ContourDensity::Count(8);
    let smooth = SurfaceGrid::Contour(smooth);
    assert!((0..8).all(|idx| grid_handle_look(&smooth, idx) == GridHandleLook::Vertex));
    assert_eq!(grid_handle_look(&square_lattice(true), 4), GridHandleLook::Vertex, "lattice points keep one look");
    // Every stored handle is a grid handle while the grid is shown; none when it is hidden.
    let source_page = source_on_page(&source::rectangle(40.0, 20.0), [0.0, 0.0]);
    let grid_handles = |grid: &SurfaceGrid, grid_visible: bool, source_visible: bool| {
        handle_kinds(grid, &source_page, &source_page, grid_visible, source_visible).iter().filter(|(kind, _)| matches!(kind, SurfaceDragKind::GridCorner(_))).count()
    };
    assert_eq!(grid_handles(&grid, true, false), 17);
    assert_eq!(grid_handles(&square_contour(1, 0), true, false), 8, "no rings: the boundary only");
    assert_eq!(grid_handles(&grid, false, true), 0, "a hidden grid has no handles");
    // The source's own handles show only with the source (whatever the grid view says).
    let source_handles = |grid_visible: bool, source_visible: bool| handle_kinds(&grid, &source_page, &source_page, grid_visible, source_visible).iter().filter(|(kind, _)| !matches!(kind, SurfaceDragKind::GridCorner(_))).count();
    assert_eq!(source_handles(true, false), 0);
    assert_eq!(source_handles(false, true), 4 + 4 + 4, "vertices, box corners, box side middles");
}

#[test]
fn contour_grid_lines_are_the_contour_its_rings_and_the_spokes_through_the_handles() {
    let SurfaceGrid::Contour(contour) = square_contour(0, 1) else { panic!("a contour") };
    let uv_size = [40.0, 20.0];
    let lines = grid_lines_flat(&SurfaceGrid::Contour(contour.clone()), uv_size);
    // The contour and one inner ring, then one spoke per boundary handle.
    assert_eq!(lines.len(), 2 + 4);
    let flat = contour.flat_handles(uv_size);
    let (contour_line, ring_line) = (&lines[0], &lines[1]);
    assert_eq!(contour_line.len(), 4 * 8 + 1, "closed, eight points per handle step");
    assert!(close(contour_line[0], *contour_line.last().expect("points")), "the ring closes");
    for k in 0..4 {
        assert!(close(contour_line[k * 8], flat[k]), "the contour passes through boundary handle {k}");
        assert!(close(ring_line[k * 8], flat[4 + k]), "the ring passes through its handle {k}");
        let spoke = &lines[2 + k];
        assert!(close(spoke[0], flat[k]) && close(*spoke.last().expect("points"), flat[8]), "spoke {k} runs from its handle to the centre");
    }
}

#[test]
fn a_contour_grid_turns_about_the_centre_of_its_boundary() {
    let grid = square_contour(1, 1);
    assert_eq!(grid_centre(&grid), [50.0, 50.0]);
    // An inner handle dragged outside the contour does not move the rotation centre.
    let SurfaceGrid::Contour(mut moved) = grid else { panic!("a contour") };
    moved.points_px[8] = [0.0, 0.0];
    assert_eq!(grid_centre(&SurfaceGrid::Contour(moved)), [50.0, 50.0]);
}

#[test]
fn the_panel_offers_three_modes_and_clamps_the_contour_counts_by_source_kind() {
    assert_eq!(MODE_CHOICES, [SurfaceMode::Perspective, SurfaceMode::Mesh, SurfaceMode::Contour]);
    assert!(matches!(mode_write(SurfaceMode::Mesh, SurfaceMode::Contour), Some(SurfaceWrite::Mode(SurfaceMode::Contour))));
    assert!(matches!(mode_write(SurfaceMode::Contour, SurfaceMode::Perspective), Some(SurfaceWrite::Mode(SurfaceMode::Perspective))));
    assert!(mode_write(SurfaceMode::Contour, SurfaceMode::Contour).is_none());
    assert_eq!(contour_density_range(ContourDensity::PerSide(1)), 0..=CONTOUR_MAX_PER_SIDE);
    assert_eq!(contour_density_range(ContourDensity::Count(8)), CONTOUR_MIN_COUNT..=CONTOUR_MAX_COUNT);
    let SurfaceGrid::Contour(polygon) = square_contour(1, 0) else { panic!("a contour") };
    assert!(contour_counts_write(&polygon, 1, 0).is_none(), "the current pair writes nothing");
    assert!(matches!(contour_counts_write(&polygon, 3, 2), Some(SurfaceWrite::ContourCounts { density: 3, rings: 2 })));
    assert!(matches!(contour_counts_write(&polygon, 40, 9), Some(SurfaceWrite::ContourCounts { density: CONTOUR_MAX_PER_SIDE, rings: CONTOUR_MAX_RINGS })), "clamped");
    let mut smooth = polygon;
    smooth.density = ContourDensity::Count(8);
    assert!(matches!(contour_counts_write(&smooth, 0, 0), Some(SurfaceWrite::ContourCounts { density: CONTOUR_MIN_COUNT, rings: 0 })), "a smooth source's count has a floor");
}

/// The fixture layer's grid (active).
fn grid_of(layer: &TypingTextOverlayLayer, uid: &str) -> SurfaceGrid {
    layer.transform_layers.surface(0, uid).and_then(ProjectedSurface::editable).map(|(grid, _)| grid).expect("active")
}

#[test]
fn the_contour_mode_switches_counts_and_drags_one_step_each() {
    let dir = std::env::temp_dir().join(format!("typ_tl_contour_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    layer.transform_layers.set_mode_open(true);
    let quad = grid_of(&layer, &uid);
    assert!(layer.write_surface_edit(0, &uid, SurfaceWrite::Mode(SurfaceMode::Contour)));
    let SurfaceGrid::Contour(contour) = grid_of(&layer, &uid) else { panic!("a contour-grid layer") };
    assert_eq!((contour.density, contour.rings), (ContourDensity::PerSide(1), 0), "the rectangle source's defaults");
    assert!(layer.write_surface_edit(0, &uid, SurfaceWrite::ContourCounts { density: 2, rings: 1 }));
    let SurfaceGrid::Contour(counted) = grid_of(&layer, &uid) else { panic!("still a contour") };
    assert_eq!((counted.density, counted.rings, counted.points_px.len()), (ContourDensity::PerSide(2), 1, 12 * 2 + 1));
    // The centre handle (last) dragged a little: one step, the doc holds the dragged handle.
    let centre_idx = counted.points_px.len() - 1;
    let centre = counted.points_px[centre_idx];
    layer.begin_surface_drag(0, &uid, SurfaceDragKind::GridCorner(centre_idx), centre);
    layer.update_surface_drag([centre[0] + 2.0, centre[1] + 1.0]);
    layer.settle_surface_drag();
    let dragged = grid_of(&layer, &uid);
    assert!(close(dragged.points()[centre_idx], [centre[0] + 2.0, centre[1] + 1.0]), "{dragged:?}");
    for _ in 0..3 {
        assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    }
    assert_eq!(grid_of(&layer, &uid), quad, "three steps back to the perspective quad");
    remove_fixture_dir(&dir);
}

#[test]
fn a_source_the_contour_mode_cannot_take_names_the_reason() {
    let dir = std::env::temp_dir().join(format!("typ_tl_contour_star_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    assert!(layer.write_surface_edit(0, &uid, SurfaceWrite::Mode(SurfaceMode::Contour)));
    let before = grid_of(&layer, &uid);
    // A deep «U»: no point sees the whole of it.
    let u_shape = vec![[0.0, 0.0], [30.0, 0.0], [30.0, 40.0], [20.0, 40.0], [20.0, 5.0], [10.0, 5.0], [10.0, 40.0], [0.0, 40.0]];
    assert!(!layer.write_surface_edit(0, &uid, SurfaceWrite::Source(source::SourceShape::polygon(u_shape))));
    assert_eq!(layer.pending_status_error.as_deref(), Some(t!("typing.transform_layer.not_star_shaped_error")));
    assert_eq!(grid_of(&layer, &uid), before, "nothing changed");
    remove_fixture_dir(&dir);
}

fn vector_binding(surface_uid: &str, warp_disabled: bool) -> SurfaceBindingRec {
    SurfaceBindingRec { surface_uid: surface_uid.into(), u: 20.0, v: 10.0, rotation: 0.0, scale: 1.0, warp_disabled }
}

#[test]
fn only_a_warping_text_on_an_active_vector_layer_renders_as_page_vectors() {
    use super::vector::{SurfaceRenderRoute, vector_route};
    let with_kind = |kind: SurfaceTransformKind, active: bool| ProjectedSurface { transform_kind: kind, ..hit_surface("s", 1, true, active) };
    let vector = with_kind(SurfaceTransformKind::Vector, true);
    let bound = vector_binding("s", false);
    assert_eq!(vector_route(true, Some(&bound), Some(&vector)), SurfaceRenderRoute::Vector);
    assert_eq!(vector_route(false, Some(&bound), Some(&vector)), SurfaceRenderRoute::Raster, "an image layer stays on the raster warp");
    assert_eq!(vector_route(true, Some(&vector_binding("s", true)), Some(&vector)), SurfaceRenderRoute::Raster, "the warp is off");
    assert_eq!(vector_route(true, Some(&bound), Some(&with_kind(SurfaceTransformKind::Raster, true))), SurfaceRenderRoute::Raster);
    assert_eq!(vector_route(true, Some(&bound), Some(&with_kind(SurfaceTransformKind::Unknown(serde_json::Value::Null), true))), SurfaceRenderRoute::Raster);
    assert_eq!(vector_route(true, Some(&bound), Some(&with_kind(SurfaceTransformKind::Vector, false))), SurfaceRenderRoute::Raster, "an inert layer");
    assert_eq!(vector_route(true, Some(&vector_binding("other", false)), Some(&vector)), SurfaceRenderRoute::Raster, "bound to another layer");
    assert_eq!(vector_route(true, None, Some(&vector)), SurfaceRenderRoute::Raster, "unbound");
}

#[test]
fn a_refused_page_render_falls_back_by_reason() {
    use super::vector::VectorFallback;
    use crate::render_next::types::PageRenderRefusal;
    assert_eq!(VectorFallback::of_refusal(PageRenderRefusal::ColorGlyphs), VectorFallback::ColorGlyphs);
    assert_eq!(VectorFallback::of_refusal(PageRenderRefusal::UnsupportedEffect { effect: "reflect" }), VectorFallback::Effect);
    assert_eq!(VectorFallback::of_refusal(PageRenderRefusal::OutputTooLarge { width: 1, height: 1 }), VectorFallback::TooLarge);
    assert_eq!(VectorFallback::of_refusal(PageRenderRefusal::DomainMismatch { expected: [1, 1], actual: [2, 2] }), VectorFallback::Stale);
    assert_eq!(VectorFallback::of_refusal(PageRenderRefusal::LayoutNotTrackable), VectorFallback::Other);
}

/// A bent 3×3 lattice over the 40×20 box at (30, 40): its free centre pushed 3 px down.
fn bent_lattice_mapping() -> SurfaceMapping {
    let SurfaceGrid::Mesh(mut lattice) = square_lattice(true) else { panic!("a lattice") };
    lattice.points_px[4][1] += 3.0;
    SurfaceMapping::from_rec(&SurfaceGrid::Mesh(lattice).to_rec([40.0, 20.0])).expect("a usable lattice")
}

#[test]
fn the_page_mesh_samples_the_exact_mapping_within_the_bound() {
    use super::vector::{PAGE_WARP_MAX_ERROR_PX, page_warp_for};
    let mapping = bent_lattice_mapping();
    // A 30×12 text centred on the box centre at scale 1 (flat units = text px).
    let binding = vector_binding("s", false);
    let warp = page_warp_for(&binding, &mapping, [30, 12]).expect("a page mesh");
    let (cols, rows) = (warp.cols(), warp.rows());
    let node = |col: usize, row: usize| warp.points_page()[row * cols + col];
    // Node (i, j) is the image of plain-image point (j/(cols-1)·W, i/(rows-1)·H) placed by the binding.
    let flat = |tu: f32, tv: f32| [5.0 + tu * 30.0, 4.0 + tv * 12.0];
    assert!(close(node(0, 0), mapping.forward(flat(0.0, 0.0)).expect("an image")));
    assert!(close(node(cols - 1, rows - 1), mapping.forward(flat(1.0, 1.0)).expect("an image")));
    // Anywhere inside, the bilinear mesh stays within the bound of the exact mapping.
    let mut worst = 0.0_f32;
    for sy in 0..=40u8 {
        for sx in 0..=40u8 {
            let (tu, tv) = (f32::from(sx) / 40.0, f32::from(sy) / 40.0);
            let (gx, gy) = (tu * (cols - 1) as f32, tv * (rows - 1) as f32);
            let (c0, r0) = ((gx.floor() as usize).min(cols - 2), (gy.floor() as usize).min(rows - 2));
            let (fx, fy) = (gx - c0 as f32, gy - r0 as f32);
            let lerp = |a: [f32; 2], b: [f32; 2], t: f32| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
            let approx = lerp(lerp(node(c0, r0), node(c0 + 1, r0), fx), lerp(node(c0, r0 + 1), node(c0 + 1, r0 + 1), fx), fy);
            let exact = mapping.forward(flat(tu, tv)).expect("an image");
            worst = worst.max((approx[0] - exact[0]).hypot(approx[1] - exact[1]));
        }
    }
    assert!(worst <= PAGE_WARP_MAX_ERROR_PX + 0.05, "worst error {worst}");
    assert_eq!(warp.domain_size(), [30, 12]);
}

#[test]
fn the_effect_scale_is_the_area_scale_of_the_placement() {
    use super::vector::page_warp_for;
    // The 40×20 square quad maps flat units 1:1: the binding scale alone.
    let mut binding = vector_binding("s", false);
    binding.scale = 2.0;
    let warp = page_warp_for(&binding, &square_homography(), [8, 4]).expect("a page mesh");
    assert!((warp.effect_scale() - 2.0).abs() < 1e-4, "{}", warp.effect_scale());
    // A quad twice as wide as its flat size (x2 across, x1 down): sqrt(2) per text px.
    let quad = [[0.0, 0.0], [80.0, 0.0], [80.0, 20.0], [0.0, 20.0]];
    let stretched = SurfaceMapping::Homography(Homography::from_quad(quad, [40.0, 20.0]).expect("a convex quad"));
    let warp = page_warp_for(&vector_binding("s", false), &stretched, [8, 4]).expect("a page mesh");
    assert!((warp.effect_scale() - std::f32::consts::SQRT_2).abs() < 1e-3, "{}", warp.effect_scale());
}

#[test]
fn the_vector_product_key_follows_params_binding_mesh_and_fonts() {
    use super::vector::vector_key;
    let data = serde_json::json!({"text_params": {"text": "a", "size": 12}});
    let binding = vector_binding("s", false);
    let mesh = [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]];
    let key = |data: &serde_json::Value, binding: &SurfaceBindingRec, mesh: &[[f32; 2]], fonts: usize| vector_key(Some(data), [10, 5], Some(binding), Some((2, 2, mesh)), fonts);
    let base = key(&data, &binding, &mesh, 1);
    assert_eq!(base, key(&data, &binding, &mesh, 1), "stable for equal inputs");
    assert_ne!(base, key(&serde_json::json!({"text_params": {"text": "b", "size": 12}}), &binding, &mesh, 1), "a text edit");
    assert_ne!(base, key(&serde_json::json!({"text_params": {"text": "a", "size": 13}}), &binding, &mesh, 1), "a number edit");
    assert_ne!(base, key(&data, &binding, &mesh, 2), "a font reload retries a fallback");
    let mut moved = binding.clone();
    moved.u += 1.0;
    assert_ne!(base, key(&data, &moved, &mesh, 1), "a move in flat space");
    let mut bent = mesh;
    bent[3][1] += 0.5;
    assert_ne!(base, key(&data, &binding, &bent, 1), "a grid edit re-materializes the mesh");
    assert_ne!(base, vector_key(Some(&data), [11, 5], Some(&binding), Some((2, 2, &mesh)), 1), "a new plain size");
}

#[test]
fn a_vector_text_exports_to_psd_as_hidden_text_plus_its_visible_render() {
    use super::vector::{PsdTextCase, psd_text_case};
    assert_eq!(psd_text_case(false, false), PsdTextCase::VisibleText);
    assert_eq!(psd_text_case(true, false), PsdTextCase::HiddenTextAndRaster);
    assert_eq!(psd_text_case(false, true), PsdTextCase::HiddenTextAndRaster, "a vector product without a mesh is still a warped text");
    assert_eq!(psd_text_case(true, true), PsdTextCase::HiddenTextAndRaster);
}

#[test]
fn the_panel_writes_the_vector_kind_as_one_step() {
    let dir = std::env::temp_dir().join(format!("typ_tl_vector_kind_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    let surface = layer.transform_layers.surface(0, &uid).cloned().expect("projected");
    let written = layer.with_surface_doc(0, |doc| {
        let op = doc.set_surface_params(0, &uid, SurfaceParamsValue { name: surface.name.clone(), visible: surface.visible, transform_kind: SurfaceTransformKind::Vector })?;
        doc.record_edit(op);
        Ok::<(), ms_models::layer_model::surface::SurfaceEditError>(())
    });
    assert!(matches!(written, Some(Ok(()))));
    assert!(matches!(layer.transform_layers.surface(0, &uid).map(|surface| surface.transform_kind.clone()), Some(SurfaceTransformKind::Vector)));
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert!(matches!(layer.transform_layers.surface(0, &uid).map(|surface| surface.transform_kind.clone()), Some(SurfaceTransformKind::Raster)));
    remove_fixture_dir(&dir);
}

/// The drag's working mapping as a shared pointer (grid-mode layers hold an `Arc`).
fn mesh_mapping_ptr(layer: &TypingTextOverlayLayer) -> *const mesh::MeshMapping {
    match layer.transform_layers.drag.as_ref().map(|drag| &drag.working_mapping) {
        Some(SurfaceMapping::Mesh(mapping)) => Arc::as_ptr(mapping),
        other => panic!("a grid-mode drag: {other:?}"),
    }
}

#[test]
fn a_drag_builds_its_mapping_once_per_changed_working_copy() {
    let dir = std::env::temp_dir().join(format!("typ_tl_drag_builds_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    layer.transform_layers.set_mode_open(true);
    let base = switch_to_grid_mode(&mut layer, &uid);
    let press = base.points_px[1];
    layer.begin_surface_drag(0, &uid, SurfaceDragKind::GridCorner(1), press);
    let at_press = mesh_mapping_ptr(&layer);
    // A still pointer (egui reports the drag every frame) builds nothing.
    layer.update_surface_drag(press);
    assert_eq!(mesh_mapping_ptr(&layer), at_press, "the projection's mapping is reused");
    layer.update_surface_drag([press[0], press[1] - 2.0]);
    let moved = mesh_mapping_ptr(&layer);
    assert_ne!(moved, at_press, "a changed working copy builds once");
    layer.update_surface_drag([press[0], press[1] - 2.0]);
    assert_eq!(mesh_mapping_ptr(&layer), moved, "the same copy again builds nothing");
    let drag = layer.transform_layers.drag.clone().expect("an open drag");
    assert!(super::editor::drag_needs_rebuild(&drag, &drag.grid.translated([1.0, 0.0]), &drag.source));
    assert!(!super::editor::drag_needs_rebuild(&drag, &drag.grid, &drag.source));
    layer.settle_surface_drag();
    remove_fixture_dir(&dir);
}

/// A polygon contour grid of `vertices` sides with `per_side` extra handles and `rings` rings (the
/// lengths are what the budget rules read; the positions are placeholders).
fn polygon_contour(vertices: usize, per_side: usize, rings: usize) -> ContourGrid {
    let ring_len = vertices * (per_side + 1);
    let count = ms_models::layer_model::surface::contour::handle_count(ring_len, rings).expect("small");
    ContourGrid { density: ContourDensity::PerSide(per_side), rings, flat_uv: vec![[0.0, 0.0]; ring_len], centre_uv: [0.5, 0.5], points_px: vec![[0.0, 0.0]; count] }
}

#[test]
fn the_contour_fields_never_offer_a_count_over_the_handle_budget() {
    // A rectangle fits every density and ring count (36 × 4 + 1 = 145 handles).
    assert_eq!(contour_count_ranges(&polygon_contour(4, 1, 0), 8, 3), (0..=CONTOUR_MAX_PER_SIDE, 0..=CONTOUR_MAX_RINGS));
    // A 24-gon: with 3 rings only per_side 1 fits (48 × 4 + 1 = 193); with none, up to 7 (192).
    let polygon = polygon_contour(24, 1, 0);
    assert_eq!(contour_count_ranges(&polygon, 1, 3).0, 0..=1);
    assert_eq!(contour_count_ranges(&polygon, 1, 0).0, 0..=7);
    // At per_side 2 (72 boundary handles) at most one ring fits (145; two would be 217).
    assert_eq!(contour_count_ranges(&polygon, 2, 0).1, 0..=1);
    // The write clamps an over-budget pair: rings first, then the density under them.
    assert!(matches!(contour_counts_write(&polygon, 8, 3), Some(SurfaceWrite::ContourCounts { density: 1, rings: 3 })));
    assert!(contour_counts_write(&polygon, 1, 0).is_none(), "the current pair writes nothing");
    // A smooth contour's count is bounded by the budget with its rings (32 × 4 + 1 = 129 fits).
    let SurfaceGrid::Contour(mut smooth) = square_contour(1, 0) else { panic!("a contour") };
    smooth.density = ContourDensity::Count(8);
    assert_eq!(contour_count_ranges(&smooth, 8, 3), (CONTOUR_MIN_COUNT..=CONTOUR_MAX_COUNT, 0..=CONTOUR_MAX_RINGS));
}

#[test]
fn a_contour_refusal_over_the_budget_names_the_budget() {
    use super::create::contour_write;
    assert!(contour_write(&SurfaceWrite::ContourCounts { density: 1, rings: 0 }));
    assert!(contour_write(&SurfaceWrite::Mode(SurfaceMode::Contour)));
    assert!(contour_write(&SurfaceWrite::Source(source::SourceShape::polygon(source::rectangle(4.0, 4.0)))));
    assert!(contour_write(&SurfaceWrite::Grid(square_contour(0, 0))));
    assert!(!contour_write(&SurfaceWrite::Grid(square_lattice(false))));
    assert!(!contour_write(&SurfaceWrite::MeshSize { cols: 3, rows: 3 }));
    assert!(!contour_write(&SurfaceWrite::Mode(SurfaceMode::Mesh)));
}

#[test]
fn a_contour_source_drag_previews_what_the_release_writes() {
    let dir = std::env::temp_dir().join(format!("typ_tl_contour_source_drag_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    layer.transform_layers.set_mode_open(true);
    assert!(layer.write_surface_edit(0, &uid, SurfaceWrite::Mode(SurfaceMode::Contour)));
    // Bend the grid first, so the release's reset is visible.
    let SurfaceGrid::Contour(bent) = grid_of(&layer, &uid) else { panic!("a contour") };
    let mut points = bent.points_px.clone();
    points[1][1] -= 4.0;
    assert!(layer.write_surface_edit(0, &uid, SurfaceWrite::Grid(SurfaceGrid::Contour(ContourGrid { points_px: points, ..bent }))));
    let (base, src) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(grid, src)| (grid, src.clone())).expect("active");
    let vertex = source_on_page(&src.points, src.display_px)[2];
    layer.begin_surface_drag(0, &uid, SurfaceDragKind::SourceVertex(2), vertex);
    layer.update_surface_drag([vertex[0] + 6.0, vertex[1] + 3.0]);
    let drag = layer.transform_layers.drag.clone().expect("an open drag");
    assert!(!drag.refused);
    assert_ne!(drag.grid, base, "the preview re-lays the grid out on the new shape");
    // A shape the release refuses is refused by the preview too.
    let u_shape = vec![[0.0, 0.0], [30.0, 0.0], [30.0, 40.0], [20.0, 40.0], [20.0, 5.0], [10.0, 5.0], [10.0, 40.0], [0.0, 40.0]];
    assert_eq!(super::editor::source_edit_preview_grid(&drag, drag.grid.clone(), &u_shape), Err(true));
    layer.settle_surface_drag();
    assert_eq!(grid_of(&layer, &uid), drag.grid, "the release wrote exactly the previewed grid");
    remove_fixture_dir(&dir);
}
