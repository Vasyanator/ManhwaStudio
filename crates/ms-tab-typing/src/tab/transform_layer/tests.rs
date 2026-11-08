/*
File: tab/transform_layer/tests.rs

Purpose:
Unit tests of the typing tab's transformation-layer side: the pure editor and preset math, the
placement intent of bound layers, the outline clip sampling and the "fully clipped draws empty" rule
(S-141, page mask included), and the doc round trips — create at a click, a text dropped onto a
transformation layer binds and is warped, a bound text moves in flat space, dragging it off unbinds,
the warp switch and its undo, and the undo gate during an editor drag.
*/

use super::create::{SourcePreset, default_quad, default_quad_side, free_default_name, preset_source, quad_uv_size};
use super::editor::{box_corners, drag_working, handle_kinds, insert_vertex, nearest_edge, remove_vertex, source_on_page, topmost_surface_at, working_body};
use super::*;
use crate::tab::tests::{layer_with_doc_text_nodes, overlay_idx_of, remove_fixture_dir, undo_test_view};
use ms_models::layer_model::manifest::{DeformRec, TransformRec};
use ms_models::layer_model::surface::clip::outline_coverage;
use ms_models::layer_model::surface::source;

/// An axis-aligned 40×20 mapping quad at (30, 40) with its own pixel size as flat size (scale 1).
fn square_homography() -> Homography {
    let quad = [[30.0, 40.0], [70.0, 40.0], [70.0, 60.0], [30.0, 60.0]];
    Homography::from_quad(quad, quad_uv_size(&quad)).expect("a convex quad")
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
    for (preset, vertices) in [(SourcePreset::Rectangle, 4), (SourcePreset::Triangle, 3), (SourcePreset::Ellipse, source::ELLIPSE_SEGMENTS)] {
        let points = preset_source(preset, [80.0, 30.0]);
        assert_eq!(points.len(), vertices, "{preset:?}");
        assert_eq!(source::source_size(&points), [80.0, 30.0], "{preset:?} keeps the box size");
    }
}

#[test]
fn a_drag_rebuilds_its_working_copy_from_the_base() {
    let quad = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]];
    let src = source::rectangle(10.0, 10.0);
    let display = [100.0, 0.0];
    let work = |kind, press: [f32; 2], pointer: [f32; 2]| drag_working(kind, &quad, &src, display, press, pointer).expect("valid");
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
    assert_eq!((q, source::source_size(&p), box_corners(&p).map(|c| c[0])), (quad, [20.0, 15.0], Some([0.0, 0.0])));
    // Back to the press restores the base; a flipped box is refused.
    assert_eq!(work(SurfaceDragKind::Grid, [5.0, 5.0], [5.0, 5.0]), (quad, src.clone(), display));
    assert!(drag_working(SurfaceDragKind::SourceCorner(2), &quad, &src, display, [110.0, 10.0], [90.0, 10.0]).is_none());
    // A folded grid makes no usable body.
    let (q, p, d) = work(SurfaceDragKind::GridCorner(0), [0.0, 0.0], [20.0, 20.0]);
    assert!(working_body(q, &p, d).is_none());
}

#[test]
fn the_views_choose_the_handles_and_the_outline_has_none() {
    let quad = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]];
    let source_page = source_on_page(&source::triangle(8.0, 4.0), [50.0, 0.0]);
    let count = |grid: bool, src: bool, pick: fn(&SurfaceDragKind) -> bool| handle_kinds(&quad, &source_page, grid, src).iter().filter(|(kind, _)| pick(kind)).count();
    let grid_corner = |kind: &SurfaceDragKind| matches!(kind, SurfaceDragKind::GridCorner(_));
    let source_handle = |kind: &SurfaceDragKind| matches!(kind, SurfaceDragKind::SourceVertex(_) | SurfaceDragKind::SourceCorner(_));
    assert_eq!((count(true, true, grid_corner), count(true, true, source_handle)), (4, 3 + 4));
    assert_eq!((count(false, true, grid_corner), count(false, true, source_handle)), (0, 7), "a hidden grid has no handles");
    assert_eq!((count(true, false, grid_corner), count(true, false, source_handle)), (4, 0), "a hidden source has no handles");
    assert!(handle_kinds(&quad, &source_page, false, false).is_empty(), "both hidden: only the outline is drawn, with no handle");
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

#[test]
fn the_topmost_transformation_layer_under_the_pointer_wins() {
    let surface = |uid: &str, z: u32| ProjectedSurface {
        uid: uid.into(),
        name: uid.into(),
        z,
        visible: true,
        outline_px: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]],
        mapping: SurfaceMappingRec::Unknown(serde_json::Value::Null),
        source: None,
        transform_kind: SurfaceTransformKind::Raster,
        homography: None,
    };
    let surfaces = [surface("low", 1), surface("high", 4), surface("mid", 2)];
    assert_eq!(topmost_surface_at(&surfaces, [5.0, 5.0]), Some(1));
    assert_eq!(topmost_surface_at(&surfaces, [50.0, 5.0]), None);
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
    let (before, _) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(quad, src)| (quad, src.clone())).expect("active");
    layer.begin_surface_drag(0, &uid, SurfaceDragKind::GridCorner(0), before[0]);
    layer.update_surface_drag([before[0][0] - 5.0, before[0][1] - 5.0]);
    assert!(layer.undo_blocker().is_some(), "an open editor drag blocks undo");
    layer.settle_surface_drag();
    assert!(layer.undo_blocker().is_none());
    let (after, _) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(quad, src)| (quad, src.clone())).expect("active");
    assert_eq!(after[0], [before[0][0] - 5.0, before[0][1] - 5.0], "the doc holds the dragged corner");
    assert!(doc.lock().expect("doc lock").can_undo());
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert_eq!(layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(quad, _)| quad), Some(before), "one undo step restores the grid");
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
    let size = source::source_size(&src.points);
    // The bottom-right box corner (page px of the drawn source) dragged out to double the width.
    let corner = [src.display_px[0] + size[0], src.display_px[1] + size[1]];
    layer.begin_surface_drag(0, &uid, SurfaceDragKind::SourceCorner(2), corner);
    layer.update_surface_drag([corner[0] + size[0], corner[1]]);
    layer.settle_surface_drag();
    let (quad_after, src_after) = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(quad, src)| (quad, src.clone())).expect("active");
    assert_eq!(quad_after, quad, "the grid does not move");
    assert_eq!(source::source_size(&src_after.points), [size[0] * 2.0, size[1]]);
    let binding_after = doc_binding(&doc, "ta").expect("still bound");
    assert_eq!((binding_after.scale, binding_after.rotation), (binding_before.scale, binding_before.rotation), "the flat size of the text is kept");
    let idx = overlay_idx_of(&layer, "ta");
    let width_after = mesh_width(&layer, idx);
    assert!((width_after - width_before * 0.5).abs() < 0.5, "the text shows half as wide: {width_before} -> {width_after}");
    assert!(layer.undo_layer_edit(undo::UndoDirection::Undo));
    assert_eq!(layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(_, src)| source::source_size(&src.points)), Some(size), "one undo step");
    remove_fixture_dir(&dir);
}

#[test]
fn a_preset_sets_the_source_shape_at_its_size() {
    let dir = std::env::temp_dir().join(format!("typ_tl_preset_{}", std::process::id()));
    let (mut layer, _doc, uid) = layer_with_text_and_surface(&dir);
    let size = layer.transform_layers.surface(0, &uid).and_then(ProjectedSurface::editable).map(|(_, src)| source::source_size(&src.points)).expect("active");
    layer.apply_source_preset(0, &uid, SourcePreset::Triangle);
    let surface = layer.transform_layers.surface(0, &uid).expect("projected").clone();
    let src = surface.editable().map(|(_, src)| src.clone()).expect("active");
    assert_eq!((src.points.len(), source::source_size(&src.points)), (3, size));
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
