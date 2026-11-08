/*
File: crates/ms-models/src/layer_model/surface/tests.rs

Purpose:
Unit tests of transformation layers: the homography (identity, horizon, refusals, Jacobian), the
adaptive grid bound, the outline / footprint intersection, the binding rule, materialization, the
outline coverage, the `LayerDoc` placement state machine and surface edits with their undo, and the
schema-v5 persistence (frozen JSON shape, unknown kinds kept verbatim, dangling bindings, writers
and merge preserving surfaces). Scratch data lives under `tempfile` directories.
*/

use std::collections::HashMap;
use std::path::Path;

use eframe::egui::{Color32, ColorImage};
use ms_text_render::types::RenderedTextExtraInfo;

use super::binding::{BindingProbe, SurfaceProbe, footprint_intersects_outline, footprint_polygon, resolve};
use super::clip::{ClipError, outline_coverage};
use super::geometry::{OutlineError, validate_outline};
use super::mapping::{Homography, MappingError};
use super::materialize::{MAX_CHORD_ERROR_PX, MAX_GRID, MIN_GRID, footprint_uv, grid_for, materialize};
use super::source;
use super::{PlacementError, PlacementIntent, SurfaceEditError, SurfaceParamsValue, SurfaceSpec};
use crate::layer_model::compat;
use crate::layer_model::geometry::MeshGrid;
use crate::layer_model::history::{LayerEditKind, LayerEditOp, NodeGeometry};
use crate::layer_model::layer_doc::{DecodedPagePayload, LayerDoc, LayerNode, NodeBody, NodeKind};
use crate::layer_model::manifest::{
    HomographyRec, LayerKindRec, LayerRec, LayersManifest, PageLayers, SurfaceBindingRec, SurfaceMappingRec, SurfaceRec,
    SurfaceSourceRec, SurfaceTransformKind, TransformRec,
};
use crate::layer_model::persist::{self, RasterLayerOut};

// ---- fixtures ----

fn tf(cx: f32, cy: f32) -> TransformRec {
    TransformRec { cx, cy, rotation: 0.0, scale: 1.0 }
}

/// A clockwise axis-aligned quad (TL, TR, BR, BL) with top-left `(x, y)` and size `w × h`.
fn rect_quad(x: f32, y: f32, w: f32, h: f32) -> [[f32; 2]; 4] {
    [[x, y], [x + w, y], [x + w, y + h], [x, y + h]]
}

fn homography_rec(quad_px: [[f32; 2]; 4], uv_size: [f32; 2]) -> SurfaceMappingRec {
    SurfaceMappingRec::Homography(HomographyRec { quad_px, uv_size })
}

/// The explorer's three 600×200 perspective cases (scratchpad `homog_err.py`): far edge 1/3, far
/// edge 1/6, oblique wall.
fn explorer_cases() -> [[[f32; 2]; 4]; 3] {
    [
        [[200.0, 0.0], [400.0, 0.0], [600.0, 200.0], [0.0, 200.0]],
        [[250.0, 0.0], [350.0, 0.0], [600.0, 200.0], [0.0, 200.0]],
        [[0.0, 0.0], [600.0, 100.0], [600.0, 200.0], [0.0, 300.0]],
    ]
}

fn raster_node(uid: &str, size: [usize; 2], transform: TransformRec) -> LayerNode {
    let image = ColorImage::filled(size, Color32::RED);
    LayerNode {
        uid: uid.into(),
        name: uid.into(),
        kind: NodeKind::Raster,
        z: 0,
        visible: true,
        opacity: 1.0,
        group_uid: None,
        text_layer_idx: None,
        text_pinned: false,
        text_pinned_by_group: false,
        transform,
        deform: None,
        generation: 0,
        pixels_dirty: false,
        surface_binding: None,
        body: NodeBody::Raster {
            base_image: image.clone(),
            display_image: image,
            effects: Vec::new(),
            base_file: persist::base_file_name(0, uid),
            mask_clip: None,
        },
    }
}

fn text_node(uid: &str, size: [usize; 2], transform: TransformRec) -> LayerNode {
    LayerNode {
        uid: uid.into(),
        name: uid.into(),
        kind: NodeKind::Text,
        z: 0,
        visible: true,
        opacity: 1.0,
        group_uid: None,
        text_layer_idx: Some(0),
        text_pinned: true,
        text_pinned_by_group: false,
        transform,
        deform: None,
        generation: 0,
        pixels_dirty: true,
        surface_binding: None,
        body: NodeBody::Text {
            render_data: serde_json::json!({"text": uid}),
            image: ColorImage::filled(size, Color32::WHITE),
            is_image: false,
            payload_uid: uid.into(),
            mask_clip: None,
            extra_centers: RenderedTextExtraInfo::default(),
            centering_frame: None,
        },
    }
}

/// A surface spec whose flat space equals page px over the rect `(x, y, w, h)` (identity mapping).
fn flat_surface(uid: &str, x: f32, y: f32, w: f32, h: f32) -> SurfaceSpec {
    let quad = rect_quad(x, y, w, h);
    SurfaceSpec {
        uid: uid.into(),
        name: uid.into(),
        quad_px: quad,
        source_points: source::rectangle(w, h),
        display_px: None,
        transform_kind: SurfaceTransformKind::Raster,
    }
}

/// A perspective surface over the explorer's first case, offset by `(100, 100)`.
fn perspective_surface(uid: &str) -> SurfaceSpec {
    let quad = explorer_cases()[0].map(|p| [p[0] + 100.0, p[1] + 100.0]);
    SurfaceSpec {
        uid: uid.into(),
        name: uid.into(),
        quad_px: quad,
        source_points: source::rectangle(600.0, 200.0),
        display_px: None,
        transform_kind: SurfaceTransformKind::Raster,
    }
}

/// A doc with page 0 holding `nodes` (bottom-to-top in the given order; their `z` is reassigned).
fn doc_with(nodes: Vec<LayerNode>) -> LayerDoc {
    let mut doc = LayerDoc::new();
    let nodes = nodes
        .into_iter()
        .enumerate()
        .map(|(z, mut node)| {
            node.z = u32::try_from(z).expect("a test page has few nodes");
            node
        })
        .collect();
    doc.insert_decoded_page(0, DecodedPagePayload { nodes, groups: Vec::new() });
    doc
}

fn node<'a>(doc: &'a LayerDoc, uid: &str) -> &'a LayerNode {
    doc.page(0).and_then(|p| p.nodes.iter().find(|n| n.uid == uid)).expect("node on page 0")
}

fn close(a: [f32; 2], b: [f32; 2], tol: f32) -> bool {
    (a[0] - b[0]).abs() <= tol && (a[1] - b[1]).abs() <= tol
}

// ---- mapping ----

/// forward∘inverse is the identity over a grid that reaches beyond the quad, and the flat corners
/// map exactly onto the quad corners.
#[test]
fn homography_forward_inverse_round_trips_on_a_grid() {
    for quad in explorer_cases() {
        let h = Homography::from_quad(quad, [600.0, 200.0]).expect("a convex quad");
        for (corner, uv) in quad.iter().zip([[0.0, 0.0], [600.0, 0.0], [600.0, 200.0], [0.0, 200.0]]) {
            assert!(close(h.forward(uv).expect("corner image"), *corner, 1e-3), "{uv:?} -> {corner:?}");
        }
        for i in -2..=14 {
            for j in 0..=6 {
                let uv = [i as f32 * 50.0, j as f32 * 30.0];
                let Some(px) = h.forward(uv) else {
                    continue;
                };
                let back = h.inverse(px).expect("a forward image has a preimage");
                assert!(close(back, uv, 0.05), "{uv:?} -> {px:?} -> {back:?}");
            }
        }
    }
}

/// A quad whose top edge is the far one: the flat plane runs off towards the vanishing point above
/// it (every far point still has an image), while on the near side the projective denominator
/// reaches zero (here at `v = 1.2 * 200`): beyond it there is no image, and a page point above the
/// page horizon line (`y = -40`) has no preimage.
#[test]
fn homography_horizon_has_no_image() {
    let h = Homography::from_quad(explorer_cases()[1], [600.0, 200.0]).expect("a convex quad");
    let far = h.forward([300.0, -1.0e6]).expect("the far side converges");
    assert!(close(far, [300.0, -40.0], 0.5), "towards the vanishing point: {far:?}");
    assert!(h.forward([300.0, 239.0]).is_some(), "just in front of the horizon");
    assert!(h.forward([300.0, 241.0]).is_none(), "beyond the horizon");
    assert!(h.forward([300.0, 1.0e6]).is_none());
    assert!(h.forward([f32::NAN, 0.0]).is_none());
    assert!(h.inverse([300.0, -100.0]).is_none(), "above the page horizon line");
    assert!(h.inverse([300.0, -39.0]).is_some_and(|uv| uv[1] < -1000.0), "just below it: far away on the plane");
    assert!(h.inverse([f32::INFINITY, 0.0]).is_none());
}

#[test]
fn degenerate_and_unknown_mappings_are_refused() {
    let line = [[0.0, 0.0], [10.0, 0.0], [20.0, 0.0], [30.0, 0.0]];
    assert_eq!(Homography::from_quad(line, [1.0, 1.0]), Err(MappingError::NotConvex));
    let bowtie = [[0.0, 0.0], [10.0, 10.0], [10.0, 0.0], [0.0, 10.0]];
    assert_eq!(Homography::from_quad(bowtie, [1.0, 1.0]), Err(MappingError::NotConvex));
    let concave = [[0.0, 0.0], [10.0, 0.0], [3.0, 3.0], [0.0, 10.0]];
    assert_eq!(Homography::from_quad(concave, [1.0, 1.0]), Err(MappingError::NotConvex));
    assert_eq!(Homography::from_quad(rect_quad(0.0, 0.0, 10.0, 10.0), [0.0, 1.0]), Err(MappingError::InvalidUvSize));
    assert_eq!(Homography::from_quad([[f32::NAN, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]], [1.0, 1.0]), Err(MappingError::NonFinite));
    assert_eq!(Homography::from_rec(&SurfaceMappingRec::Unknown(serde_json::json!({"kind": "cylinder"}))), Err(MappingError::UnknownKind));
    // A mirrored (counter-clockwise) quad is still a valid mapping.
    let mirrored = [[10.0, 0.0], [0.0, 0.0], [0.0, 10.0], [10.0, 10.0]];
    assert!(Homography::from_quad(mirrored, [10.0, 10.0]).is_ok());
}

#[test]
fn jacobian_matches_finite_differences() {
    let h = Homography::from_quad(explorer_cases()[2], [600.0, 200.0]).expect("a convex quad");
    for uv in [[300.0, 100.0], [50.0, 20.0], [580.0, 190.0]] {
        let j = h.jacobian(uv).expect("inside the quad");
        let step = 0.01;
        let f = |p: [f32; 2]| h.forward(p).expect("inside");
        let (fx0, fx1) = (f([uv[0] - step, uv[1]]), f([uv[0] + step, uv[1]]));
        let (fy0, fy1) = (f([uv[0], uv[1] - step]), f([uv[0], uv[1] + step]));
        let d_du = [(fx1[0] - fx0[0]) / (2.0 * step), (fx1[1] - fx0[1]) / (2.0 * step)];
        let d_dv = [(fy1[0] - fy0[0]) / (2.0 * step), (fy1[1] - fy0[1]) / (2.0 * step)];
        assert!((j[0][0] - d_du[0]).abs() < 0.02 && (j[1][0] - d_du[1]).abs() < 0.02, "{uv:?}: {j:?} vs {d_du:?}");
        assert!((j[0][1] - d_dv[0]).abs() < 0.02 && (j[1][1] - d_dv[1]).abs() < 0.02, "{uv:?}: {j:?} vs {d_dv:?}");
    }
}

// ---- outline polygon ----

#[test]
fn outline_validation_rules() {
    assert_eq!(validate_outline(&[[0.0, 0.0], [1.0, 0.0]]), Err(OutlineError::TooFewPoints));
    assert_eq!(validate_outline(&[[0.0, 0.0], [1.0, f32::NAN], [0.0, 1.0]]), Err(OutlineError::NonFinite));
    assert_eq!(validate_outline(&[[0.0, 0.0], [1.0, 1.0], [2.0, 2.0]]), Err(OutlineError::Degenerate));
    assert_eq!(validate_outline(&[[0.0, 0.0], [10.0, 10.0], [10.0, 0.0], [0.0, 10.0]]), Err(OutlineError::Degenerate), "a symmetric bowtie has no net area");
    assert_eq!(validate_outline(&[[0.0, 0.0], [10.0, 10.0], [10.0, 0.0], [0.0, 4.0]]), Err(OutlineError::SelfIntersecting));
    assert_eq!(validate_outline(&rect_quad(0.0, 0.0, 10.0, 10.0)), Ok(()));
    // A concave (L-shaped) simple polygon is valid.
    let l_shape = [[0.0, 0.0], [10.0, 0.0], [10.0, 4.0], [4.0, 4.0], [4.0, 10.0], [0.0, 10.0]];
    assert_eq!(validate_outline(&l_shape), Ok(()));
}

// ---- binding rule ----

#[test]
fn footprint_intersection_cases() {
    let outline = rect_quad(0.0, 0.0, 100.0, 100.0);
    let inside = footprint_polygon(&tf(50.0, 50.0), [10, 10]);
    assert!(footprint_intersects_outline(&inside, &outline), "contained");
    let around = footprint_polygon(&tf(50.0, 50.0), [400, 400]);
    assert!(footprint_intersects_outline(&around, &outline), "the outline inside the footprint");
    let crossing = footprint_polygon(&tf(50.0, -5.0), [400, 20]);
    assert!(footprint_intersects_outline(&crossing, &outline), "edges cross, no vertex inside");
    let disjoint = footprint_polygon(&tf(300.0, 300.0), [10, 10]);
    assert!(!footprint_intersects_outline(&disjoint, &outline), "disjoint");
    // Concave L outline: a footprint inside the notch touches nothing.
    let l_shape = [[0.0, 0.0], [100.0, 0.0], [100.0, 40.0], [40.0, 40.0], [40.0, 100.0], [0.0, 100.0]];
    let in_notch = footprint_polygon(&tf(70.0, 70.0), [20, 20]);
    assert!(!footprint_intersects_outline(&in_notch, &l_shape), "in the notch of a concave outline");
    let in_arm = footprint_polygon(&tf(20.0, 70.0), [10, 10]);
    assert!(footprint_intersects_outline(&in_arm, &l_shape));
}

/// Nearest Z wins, on a tie the surface above the layer.
#[test]
fn resolve_picks_nearest_z_then_above() {
    let outline = rect_quad(0.0, 0.0, 100.0, 100.0);
    let far = rect_quad(500.0, 500.0, 10.0, 10.0);
    let layer = BindingProbe { z: 5, footprint: footprint_polygon(&tf(50.0, 50.0), [10, 10]) };
    let probes = [
        SurfaceProbe { uid: "below2", z: 3, outline_px: &outline },
        SurfaceProbe { uid: "above2", z: 7, outline_px: &outline },
        SurfaceProbe { uid: "far", z: 6, outline_px: &far },
    ];
    assert_eq!(resolve(&layer, &probes), Some("above2"), "tie at distance 2 -> above");
    let probes = [SurfaceProbe { uid: "below1", z: 4, outline_px: &outline }, SurfaceProbe { uid: "above3", z: 8, outline_px: &outline }];
    assert_eq!(resolve(&layer, &probes), Some("below1"), "nearer below wins");
    let probes = [SurfaceProbe { uid: "far", z: 6, outline_px: &far }];
    assert_eq!(resolve(&layer, &probes), None, "no intersection, no binding");
}

// ---- materialization ----

/// The densest grid is used only when it is needed; whenever a grid below the cap is chosen, its
/// bilinear mesh stays within the bound everywhere (dense check through the crate's sampler).
#[test]
fn grid_for_bounds_the_chord_error() {
    let footprint = [[0.0, 0.0], [600.0, 0.0], [600.0, 200.0], [0.0, 200.0]];
    let identity = Homography::from_quad(rect_quad(0.0, 0.0, 600.0, 200.0), [600.0, 200.0]).expect("rect");
    assert_eq!(grid_for(&identity, &footprint).expect("in front"), [MIN_GRID, MIN_GRID], "an affine surface needs no density");

    let chosen: Vec<usize> = explorer_cases()
        .into_iter()
        .map(|quad| {
            let h = Homography::from_quad(quad, [600.0, 200.0]).expect("convex");
            let [n, rows] = grid_for(&h, &footprint).expect("in front");
            assert_eq!(n, rows);
            assert!(n % 2 == 1 && (MIN_GRID..=MAX_GRID).contains(&n), "odd density in range: {n}");
            if n < MAX_GRID {
                let binding = SurfaceBindingRec { surface_uid: "s".into(), u: 300.0, v: 100.0, rotation: 0.0, scale: 1.0, warp_disabled: false };
                let (_, mesh) = materialize(&binding, &h, [600, 200]).expect("in front");
                let grid = MeshGrid::of(&mesh).expect("valid mesh");
                let mut worst = 0.0_f32;
                for a in 0..=150 {
                    for b in 0..=150 {
                        let (tu, tv) = (a as f32 / 150.0, b as f32 / 150.0);
                        let exact = h.forward([tu * 600.0, tv * 200.0]).expect("inside");
                        let approx = grid.sample(tu, tv);
                        worst = worst.max((exact[0] - approx[0]).hypot(exact[1] - approx[1]));
                    }
                }
                // Checked at cell centres / edge midpoints; the dense maximum may exceed that by a hair.
                assert!(worst <= MAX_CHORD_ERROR_PX * 1.15, "n={n}: dense error {worst}");
            }
            n
        })
        .collect();
    // Moderate perspective needs about 33 or less; the extreme 1/6 case runs into the cap.
    // (The explorer measured 0.38 px at 33 for the first case, 0.52 px at 65 for the second and
    // 0.81 px at 33 for the third.)
    assert!(chosen[0] <= 33, "{chosen:?}");
    assert_eq!(chosen[1], MAX_GRID, "{chosen:?}");
    assert!(chosen[2] > 33 && chosen[2] < MAX_GRID, "{chosen:?}");
}

/// On an identity (flat) surface the materialization IS the affine placement: centre in the
/// transform, a 9×9 mesh of the affine footprint (exact for these integral values).
#[test]
fn materialize_on_a_flat_surface_is_the_affine_placement() {
    let h = Homography::from_quad(rect_quad(100.0, 50.0, 400.0, 300.0), [400.0, 300.0]).expect("rect");
    let binding = SurfaceBindingRec { surface_uid: "s".into(), u: 200.0, v: 150.0, rotation: 0.0, scale: 2.0, warp_disabled: false };
    let (transform, mesh) = materialize(&binding, &h, [40, 20]).expect("in front");
    assert_eq!([transform.cx, transform.cy, transform.rotation, transform.scale], [300.0, 200.0, 0.0, 2.0]);
    assert_eq!([mesh.cols, mesh.rows], [MIN_GRID, MIN_GRID]);
    let last = mesh.points_px.len() - 1;
    assert!(close(mesh.points_px[0], [260.0, 180.0], 1e-3), "{:?}", mesh.points_px[0]);
    assert!(close(mesh.points_px[MIN_GRID - 1], [340.0, 180.0], 1e-3), "{:?}", mesh.points_px[MIN_GRID - 1]);
    assert!(close(mesh.points_px[last], [340.0, 220.0], 1e-3), "{:?}", mesh.points_px[last]);
    assert!(close(mesh.points_px[last / 2], [300.0, 200.0], 1e-3), "centre node at the centre");
}

/// On a perspective surface every mesh node is the exact image of its flat point, cross-checked
/// against an independent f64 solution of the homography (8×8 linear system).
#[test]
fn materialize_matches_an_independent_homography() {
    let quad = explorer_cases()[0];
    let h = Homography::from_quad(quad, [600.0, 200.0]).expect("convex");
    let binding = SurfaceBindingRec { surface_uid: "s".into(), u: 250.0, v: 120.0, rotation: 0.3, scale: 1.5, warp_disabled: false };
    let (transform, mesh) = materialize(&binding, &h, [100, 40]).expect("in front");
    let reference = reference_homography(quad, [600.0, 200.0]);
    let at = |uv: [f32; 2]| {
        let (u, v) = (f64::from(uv[0]), f64::from(uv[1]));
        let w = reference[6] * u + reference[7] * v + 1.0;
        [(reference[0] * u + reference[1] * v + reference[2]) / w, (reference[3] * u + reference[4] * v + reference[5]) / w]
    };
    let centre = at([250.0, 120.0]);
    assert!((f64::from(transform.cx) - centre[0]).abs() < 1e-2 && (f64::from(transform.cy) - centre[1]).abs() < 1e-2);
    let footprint = footprint_uv(&binding, [100, 40]);
    let n = mesh.cols;
    for (row, col) in [(0, 0), (0, n - 1), (n - 1, n - 1), (n - 1, 0), (n / 2, n / 2), (1, n - 2)] {
        let (tu, tv) = (col as f32 / (n - 1) as f32, row as f32 / (n - 1) as f32);
        let lerp = |a: [f32; 2], b: [f32; 2], t: f32| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
        let uv = lerp(lerp(footprint[0], footprint[1], tu), lerp(footprint[3], footprint[2], tu), tv);
        let want = at(uv);
        let got = mesh.points_px[row * n + col];
        assert!((f64::from(got[0]) - want[0]).abs() < 1e-2 && (f64::from(got[1]) - want[1]).abs() < 1e-2, "({row},{col}): {got:?} vs {want:?}");
    }
}

/// Solves the homography of the flat rectangle `uv_size` onto `quad` directly (DLT with h33 = 1) in
/// f64, independently of `QuadHomography`: `[a, b, c, d, e, f, g, h]`.
fn reference_homography(quad: [[f32; 2]; 4], uv_size: [f32; 2]) -> [f64; 8] {
    let (w, h) = (f64::from(uv_size[0]), f64::from(uv_size[1]));
    let src = [[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]];
    let mut m = [[0.0_f64; 9]; 8];
    for i in 0..4 {
        let ([x, y], [px, py]) = (src[i], [f64::from(quad[i][0]), f64::from(quad[i][1])]);
        m[2 * i] = [x, y, 1.0, 0.0, 0.0, 0.0, -px * x, -px * y, px];
        m[2 * i + 1] = [0.0, 0.0, 0.0, x, y, 1.0, -py * x, -py * y, py];
    }
    // Gauss-Jordan with partial pivoting on the augmented 8×9 matrix.
    for col in 0..8 {
        let pivot = (col..8).max_by(|&a, &b| m[a][col].abs().total_cmp(&m[b][col].abs())).expect("rows");
        m.swap(col, pivot);
        let p = m[col][col];
        for value in &mut m[col][col..] {
            *value /= p;
        }
        let pivot_row = m[col];
        for (row_idx, row) in m.iter_mut().enumerate() {
            if row_idx != col {
                let factor = row[col];
                for (value, pivot_value) in row[col..].iter_mut().zip(&pivot_row[col..]) {
                    *value -= factor * pivot_value;
                }
            }
        }
    }
    std::array::from_fn(|i| m[i][8])
}

// ---- clip ----

#[test]
fn outline_coverage_is_antialiased_and_cropped() {
    let outline = [[10.5, 10.0], [20.5, 10.0], [20.5, 20.0], [10.5, 20.0]];
    let cov = outline_coverage(&outline, [64, 64], 4).expect("valid");
    assert_eq!(cov.origin, [10, 10]);
    assert_eq!(cov.size, [11, 10]);
    assert_eq!(cov.at(15, 15), 255, "interior");
    assert_eq!(cov.at(10, 15), 128, "half-covered left column");
    assert_eq!(cov.at(20, 15), 128, "half-covered right column");
    assert_eq!(cov.at(5, 5), 0, "outside the box");
    assert_eq!(cov.at(40, 40), 0);
    // A tall outline spans several stripes; a page-clipped outline is cropped to the page.
    let tall = [[0.0, 0.0], [8.0, 0.0], [8.0, 300.0], [0.0, 300.0]];
    let cov = outline_coverage(&tall, [8, 200], 2).expect("valid");
    assert_eq!(cov.size, [8, 200]);
    assert!(cov.alpha.iter().all(|a| *a == 255), "fully covered across stripe boundaries");
    let off_page = [[-50.0, -50.0], [-10.0, -50.0], [-10.0, -10.0]];
    assert!(outline_coverage(&off_page, [8, 8], 2).expect("valid").alpha.is_empty());
    assert!(matches!(outline_coverage(&outline, [64, 64], 0), Err(ClipError::InvalidSupersample(0))));
}

// ---- doc: placement state machine ----

#[test]
fn placement_binds_keeps_rebinds_and_unbinds() {
    let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(1000.0, 1000.0))]);
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 200.0, 200.0)).expect("add");

    // Bind: an affine drop inside the outline.
    let before = doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(50.0, 60.0), deform: None }).expect("placed");
    assert!(before.surface_binding.is_none());
    let r = node(&doc, "r");
    let binding = r.surface_binding.clone().expect("bound");
    assert_eq!(binding.surface_uid, "s");
    assert!(close([binding.u, binding.v], [50.0, 60.0], 1e-3));
    let mesh = r.deform.as_ref().expect("materialized mesh");
    assert_eq!([mesh.cols, mesh.rows], [MIN_GRID, MIN_GRID]);
    assert!(close([r.transform.cx, r.transform.cy], [50.0, 60.0], 1e-3), "centre in the transform");

    // Keep: a flat-space drag stays on the surface and updates (u, v).
    doc.set_layer_placement(0, "r", PlacementIntent::Uv { u: 80.0, v: 90.0, rotation: 0.0, scale: 1.0 }).expect("uv");
    let r = node(&doc, "r");
    assert_eq!(r.surface_binding.as_ref().map(|b| [b.u, b.v]), Some([80.0, 90.0]));

    // Own mesh: never bound.
    let own = crate::layer_model::manifest::DeformRec { cols: 2, rows: 2, points_px: vec![[0.0, 0.0], [20.0, 0.0], [0.0, 10.0], [20.0, 10.0]] };
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(10.0, 5.0), deform: Some(own.clone()) }).expect("own mesh");
    let r = node(&doc, "r");
    assert!(r.surface_binding.is_none());
    assert_eq!(r.deform.as_ref().map(|d| d.points_px.clone()), Some(own.points_px));

    // A second surface on top, overlapping the first. The layer is below both (r z0, s z1, s2 z2): in
    // the overlap the nearer in Z wins; where only the second one reaches, the layer rebinds to it.
    doc.add_surface(0, flat_surface("s2", 150.0, 0.0, 200.0, 200.0)).expect("add s2");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(175.0, 50.0), deform: None }).expect("overlap");
    assert_eq!(node(&doc, "r").surface_binding.as_ref().map(|b| b.surface_uid.clone()), Some("s".into()), "nearest in Z");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(300.0, 50.0), deform: None }).expect("only s2");
    assert_eq!(node(&doc, "r").surface_binding.as_ref().map(|b| b.surface_uid.clone()), Some("s2".into()), "rebound");

    // Unbind: dropped off every outline -> flat, no mesh.
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(900.0, 900.0), deform: None }).expect("off");
    let r = node(&doc, "r");
    assert!(r.surface_binding.is_none() && r.deform.is_none());
    assert!(close([r.transform.cx, r.transform.cy], [900.0, 900.0], 0.0));

    // Refusals change nothing.
    let version = doc.version();
    assert!(matches!(doc.set_layer_placement(0, "r", PlacementIntent::Uv { u: 1.0, v: 1.0, rotation: 0.0, scale: 1.0 }), Err(PlacementError::NotBound { .. })));
    assert!(matches!(doc.set_layer_placement(0, "s", PlacementIntent::Affine { transform: tf(1.0, 1.0), deform: None }), Err(PlacementError::NotPlaceable { .. })));
    assert!(matches!(doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(f32::NAN, 1.0), deform: None }), Err(PlacementError::NonFinite { .. })));
    assert!(matches!(doc.set_layer_placement(0, "gone", PlacementIntent::Affine { transform: tf(1.0, 1.0), deform: None }), Err(PlacementError::TargetGone { .. })));
    assert!(matches!(doc.set_layer_placement(3, "r", PlacementIntent::Affine { transform: tf(1.0, 1.0), deform: None }), Err(PlacementError::NotResident { page: 3 })));
    assert_eq!(doc.version(), version);
}

#[test]
fn equal_z_distance_binds_to_the_surface_above() {
    // Stack: s_below (z0), r (z1), s_above (z2): both at distance 1.
    let mut doc = doc_with(vec![raster_node("r", [10, 10], tf(1000.0, 1000.0))]);
    doc.add_surface(0, flat_surface("s_below", 0.0, 0.0, 100.0, 100.0)).expect("add");
    doc.add_surface(0, flat_surface("s_above", 0.0, 0.0, 100.0, 100.0)).expect("add");
    let order: Vec<String> = ["s_below", "r", "s_above"].iter().map(|s| (*s).to_owned()).collect();
    doc.set_z_order(0, &order);
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("placed");
    assert_eq!(node(&doc, "r").surface_binding.as_ref().map(|b| b.surface_uid.clone()), Some("s_above".into()));
}

#[test]
fn warp_disabled_places_flat_and_survives_a_move() {
    let mut doc = doc_with(vec![text_node("t", [40, 20], tf(1000.0, 1000.0))]);
    doc.add_surface(0, perspective_surface("s")).expect("add");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(400.0, 220.0), deform: None }).expect("bind");
    assert!(node(&doc, "t").deform.is_some());

    doc.set_layer_warp_disabled(0, "t", true).expect("disable");
    let t = node(&doc, "t");
    assert!(t.deform.is_none(), "no warp");
    assert_eq!(t.surface_binding.as_ref().map(|b| b.warp_disabled), Some(true), "binding kept");

    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(420.0, 230.0), deform: None }).expect("move");
    let t = node(&doc, "t");
    assert_eq!(t.surface_binding.as_ref().map(|b| b.warp_disabled), Some(true), "kept on the same surface");
    assert!(t.deform.is_none() && close([t.transform.cx, t.transform.cy], [420.0, 230.0], 0.05));

    doc.set_layer_warp_disabled(0, "t", false).expect("enable");
    assert!(node(&doc, "t").deform.is_some(), "warped again");
    assert!(matches!(doc.set_layer_warp_disabled(0, "missing", true), Err(PlacementError::TargetGone { .. })));
}

/// The tab records ONE `Geometry` op around a placement; its undo restores the binding with the
/// materialized result, and redo re-applies both.
#[test]
fn geometry_op_undo_restores_binding_and_materialized_result() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, perspective_surface("s")).expect("add");
    let before = doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(400.0, 220.0), deform: None }).expect("bind");
    let after = doc.node_geometry(0, "r").expect("node");
    assert!(after.surface_binding.is_some());
    doc.record_edit(LayerEditOp::Geometry { page: 0, uid: "r".into(), before, after: after.clone() });

    let outcome = doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(outcome.applied, LayerEditKind::Geometry);
    let r = node(&doc, "r");
    assert!(r.surface_binding.is_none() && r.deform.is_none());
    assert!(close([r.transform.cx, r.transform.cy], [900.0, 900.0], 0.0));

    doc.redo(dir.path(), None).expect("redo").expect("a step");
    let r = node(&doc, "r");
    assert_eq!(r.surface_binding, after.surface_binding);
    assert_eq!(r.deform.as_ref().map(|d| d.points_px.clone()), after.deform.map(|d| d.points_px));
}

// ---- doc: surface edits ----

#[test]
fn remove_surface_unbinds_and_its_undo_rebinds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(900.0, 900.0)), text_node("t", [30, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, perspective_surface("s")).expect("add");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(400.0, 220.0), deform: None }).expect("bind r");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(380.0, 200.0), deform: None }).expect("bind t");
    let bound_r = doc.node_geometry(0, "r").expect("r");
    let surface_z = node(&doc, "s").z;

    let op = doc.remove_surface(0, "s").expect("remove");
    assert!(matches!(op, LayerEditOp::SurfaceLifecycle { .. }));
    assert_eq!(op.kind(), LayerEditKind::DeleteLayer);
    assert!(doc.page(0).is_some_and(|p| p.nodes.iter().all(|n| n.uid != "s")));
    for uid in ["r", "t"] {
        let n = node(&doc, uid);
        assert!(n.surface_binding.is_none() && n.deform.is_none(), "{uid} unbound, flat");
    }
    assert!(close([node(&doc, "r").transform.cx, node(&doc, "r").transform.cy], [bound_r.transform.cx, bound_r.transform.cy], 0.0), "keeps its placement");
    doc.record_edit(op);

    doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(node(&doc, "s").z, surface_z, "back at its Z");
    let r = node(&doc, "r");
    assert_eq!(r.surface_binding, bound_r.surface_binding, "rebound exactly");
    assert_eq!(r.deform.as_ref().map(|d| d.points_px.clone()), bound_r.deform.clone().map(|d| d.points_px));
    assert!(node(&doc, "t").surface_binding.is_some());

    doc.redo(dir.path(), None).expect("redo").expect("a step");
    assert!(node(&doc, "r").surface_binding.is_none());

    // `remove_node` of a surface unbinds too.
    doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert!(doc.remove_node(0, "s"));
    assert!(node(&doc, "r").surface_binding.is_none() && node(&doc, "t").surface_binding.is_none());
    assert!(matches!(doc.remove_surface(0, "r"), Err(SurfaceEditError::NotASurface { .. })));
}

#[test]
fn surface_geometry_edit_rematerializes_and_undoes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 200.0, 200.0)).expect("add");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
    let before_mesh = node(&doc, "r").deform.clone().expect("mesh");

    // The same flat space mapped onto a shifted, foreshortened grid.
    let quad = [[100.0, 0.0], [260.0, 20.0], [260.0, 180.0], [100.0, 200.0]];
    let op = doc.set_surface_quad(0, "s", quad).expect("edit");
    let outline = node(&doc, "s").surface_body().map(|b| b.outline_px.clone()).expect("surface");
    assert!(outline.iter().zip(quad.iter()).all(|(a, b)| close(*a, *b, 1e-3)), "a rectangle source's outline is the grid: {outline:?}");
    let r = node(&doc, "r");
    let binding = r.surface_binding.clone().expect("still bound");
    assert!(close([binding.u, binding.v], [50.0, 50.0], 1e-3), "(u, v) unchanged");
    let h = Homography::from_quad(quad, [200.0, 200.0]).expect("convex");
    assert!(close([r.transform.cx, r.transform.cy], h.forward([50.0, 50.0]).expect("in front"), 1e-3), "follows the surface");
    doc.record_edit(op);

    doc.undo(dir.path(), None).expect("undo").expect("a step");
    let r = node(&doc, "r");
    assert_eq!(r.deform.as_ref().map(|d| d.points_px.clone()), Some(before_mesh.points_px), "re-materialized on the old shape");
    let outline = node(&doc, "s").surface_body().map(|b| b.outline_px.clone()).expect("surface");
    assert!(outline.iter().zip(rect_quad(0.0, 0.0, 200.0, 200.0).iter()).all(|(a, b)| close(*a, *b, 1e-3)));

    // A source change that pushes the bound layer beyond the horizon is refused, nothing changed:
    // a far top edge (1/4 of the near one) puts the near-side horizon at t ≈ 1.33 of the box; the
    // layer (at t = 0.25 relative) grows past it when the box is only 4 units tall.
    let steep = [[75.0, 0.0], [125.0, 0.0], [200.0, 60.0], [0.0, 60.0]];
    doc.set_surface_quad(0, "s", steep).expect("the layer still fits the tall box");
    let version = doc.version();
    let refused = doc.set_surface_source(0, "s", &source::rectangle(200.0, 4.0));
    assert!(matches!(refused, Err(SurfaceEditError::BoundLayerBeyondHorizon { .. })), "{refused:?}");
    assert_eq!(doc.version(), version);
    assert!(matches!(doc.set_surface_source(0, "s", &[[0.0, 0.0], [1.0, 1.0]]), Err(SurfaceEditError::Outline(OutlineError::TooFewPoints))));
}

#[test]
fn surface_params_edit_and_kind() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut doc = doc_with(Vec::new());
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 10.0, 10.0)).expect("add");
    let op = doc
        .set_surface_params(0, "s", SurfaceParamsValue { name: "Wall".into(), visible: true, transform_kind: SurfaceTransformKind::Vector })
        .expect("params");
    assert_eq!(op.kind(), LayerEditKind::SurfaceParams);
    assert_eq!(LayerEditKind::from_label_id(LayerEditKind::SurfaceParams.label_id()), Some(LayerEditKind::SurfaceParams));
    doc.record_edit(op);
    assert_eq!(node(&doc, "s").name, "Wall");
    doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(node(&doc, "s").name, "s");
    assert_eq!(node(&doc, "s").surface_body().map(|b| b.transform_kind.clone()), Some(SurfaceTransformKind::Raster));
    let eye = doc.set_surface_params(0, "s", SurfaceParamsValue { name: "s".into(), visible: false, transform_kind: SurfaceTransformKind::Raster }).expect("eye");
    assert_eq!(eye.kind(), LayerEditKind::Visibility);
    assert!(matches!(doc.add_surface(0, flat_surface("s", 0.0, 0.0, 10.0, 10.0)), Err(SurfaceEditError::Conflict { .. })));
}

/// The plain node mutators refuse to edit a surface's derived geometry.
#[test]
fn surface_nodes_refuse_plain_geometry_edits() {
    let mut doc = doc_with(Vec::new());
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 10.0, 10.0)).expect("add");
    let version = doc.version();
    doc.set_transform(0, "s", tf(99.0, 99.0));
    doc.set_deform(0, "s", None);
    assert_eq!(doc.version(), version);
    assert!(doc.set_node_geometry(0, "s", NodeGeometry::new(tf(1.0, 1.0), None)).is_err());
    assert!(close([node(&doc, "s").transform.cx, node(&doc, "s").transform.cy], [5.0, 5.0], 0.0), "derived outline centre");
    assert!(node(&doc, "s").display_image().is_none() && node(&doc, "s").drawn_size().is_none());
}

/// A bound text re-rendered at another size gets a mesh for its new image in the same mutation.
#[test]
fn a_resized_render_rematerializes_its_mesh() {
    let mut doc = doc_with(vec![text_node("t", [20, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 200.0, 200.0)).expect("add");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
    doc.set_text_render(0, "t", serde_json::json!({"text": "longer"}), ColorImage::filled([60, 10], Color32::WHITE), RenderedTextExtraInfo::default());
    let mesh = node(&doc, "t").deform.clone().expect("mesh");
    assert!(close(mesh.points_px[0], [20.0, 45.0], 1e-3), "the new 60 px width: {:?}", mesh.points_px[0]);
}

// ---- persistence ----

/// The frozen on-disk shape of a surface and a binding (schema v5), byte for byte.
#[test]
fn v5_page_json_is_the_frozen_shape() {
    let page = PageLayers {
        img_idx: 0,
        groups: Vec::new(),
        text_groups: Vec::new(),
        tree: vec![LayerRec {
            uid: "r".into(),
            name: "R".into(),
            kind: LayerKindRec::Raster,
            z: 0,
            layer_idx: None,
            pinned: false,
            pinned_by_group: false,
            group_uid: None,
            visible: true,
            opacity: 1.0,
            transform: Some(tf(1.0, 2.0)),
            deform: None,
            base_file: None,
            rendered_file: None,
            image_size: None,
            effects: Vec::new(),
            payload_ref: None,
            render_data: None,
            overlay_is_image: None,
            mask_clip: None,
            text_centers: None,
            centering_frame: None,
            surface_binding: Some(SurfaceBindingRec { surface_uid: "s".into(), u: 0.5, v: 0.5, rotation: 0.0, scale: 1.0, warp_disabled: false }),
        }],
        surfaces: vec![SurfaceRec {
            uid: "s".into(),
            name: "Слой трансформации 1".into(),
            z: 3,
            visible: true,
            outline_px: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 5.0]],
            mapping: homography_rec(rect_quad(0.0, 0.0, 10.0, 5.0), [10.0, 5.0]),
            transform_kind: SurfaceTransformKind::Raster,
            source: Some(SurfaceSourceRec { points: source::rectangle(10.0, 5.0), display_px: [20.0, 0.0] }),
        }],
    };
    let compact = serde_json::to_string(&page).expect("serialize");
    assert_eq!(
        compact,
        r#"{"img_idx":0,"tree":[{"uid":"r","name":"R","kind":"raster","z":0,"visible":true,"opacity":1.0,"transform":{"cx":1.0,"cy":2.0,"rotation":0.0,"scale":1.0},"surface_binding":{"surface_uid":"s","u":0.5,"v":0.5,"rotation":0.0,"scale":1.0,"warp_disabled":false}}],"surfaces":[{"uid":"s","name":"Слой трансформации 1","z":3,"visible":true,"outline_px":[[0.0,0.0],[10.0,0.0],[10.0,5.0]],"mapping":{"kind":"homography","quad_px":[[0.0,0.0],[10.0,0.0],[10.0,5.0],[0.0,5.0]],"uv_size":[10.0,5.0]},"transform_kind":"raster","source":{"points":[[0.0,0.0],[10.0,0.0],[10.0,5.0],[0.0,5.0]],"display_px":[20.0,0.0]}}]}"#
    );
    let back: PageLayers = serde_json::from_str(&compact).expect("parse");
    assert_eq!(back.surfaces, page.surfaces);
    assert_eq!(back.tree[0].surface_binding, page.tree[0].surface_binding);
    // A page without surfaces / bindings serializes exactly as in v4 (the keys are omitted).
    let plain = PageLayers { img_idx: 1, groups: Vec::new(), text_groups: Vec::new(), tree: Vec::new(), surfaces: Vec::new() };
    assert_eq!(serde_json::to_string(&plain).expect("serialize"), r#"{"img_idx":1,"tree":[]}"#);
}

/// Unknown kinds round-trip verbatim; a homography record that does not parse is kept as unknown.
#[test]
fn unknown_mapping_and_transform_kinds_round_trip_verbatim() {
    let raw = serde_json::json!({"kind": "cylinder", "axis": [1.0, 0.0], "radius": 40.0});
    let mapping: SurfaceMappingRec = serde_json::from_value(raw.clone()).expect("parse");
    assert_eq!(mapping, SurfaceMappingRec::Unknown(raw.clone()));
    assert_eq!(serde_json::to_value(&mapping).expect("serialize"), raw);
    let broken = serde_json::json!({"kind": "homography", "quad_px": [[0.0, 0.0]]});
    assert_eq!(serde_json::from_value::<SurfaceMappingRec>(broken.clone()).expect("parse"), SurfaceMappingRec::Unknown(broken));
    let kind: SurfaceTransformKind = serde_json::from_value(serde_json::json!("mesh3d")).expect("parse");
    assert_eq!(kind, SurfaceTransformKind::Unknown(serde_json::json!("mesh3d")));
    assert_eq!(serde_json::to_value(&kind).expect("serialize"), serde_json::json!("mesh3d"));
    assert_eq!(serde_json::to_value(SurfaceTransformKind::Vector).expect("serialize"), serde_json::json!("vector"));
}

/// Writes `manifest` as the layers manifest of `dir` (test fixture; production writes go through
/// `persist`).
fn write_fixture_manifest(dir: &Path, manifest: &serde_json::Value) {
    std::fs::create_dir_all(dir).expect("dir");
    std::fs::write(dir.join("layers.json"), serde_json::to_string_pretty(manifest).expect("json")).expect("write");
}

fn raster_rec_json(uid: &str, binding: Option<serde_json::Value>) -> serde_json::Value {
    let mut rec = serde_json::json!({
        "uid": uid, "name": uid, "kind": "raster", "z": 0, "visible": true, "opacity": 1.0,
        "transform": { "cx": 50.0, "cy": 50.0, "rotation": 0.0, "scale": 1.0 },
        "base_file": persist::base_file_name(0, uid), "image_size": [4, 4]
    });
    if let (Some(binding), Some(obj)) = (binding, rec.as_object_mut()) {
        obj.insert("surface_binding".into(), binding);
    }
    rec
}

fn decode(dir: &Path) -> LayerDoc {
    let payload = LayerDoc::decode_page_payload(0, dir, None, None, &HashMap::from([(0, [400, 400])])).expect("decode");
    let mut doc = LayerDoc::new();
    doc.insert_decoded_page(0, payload);
    doc
}

/// A v5 file: an unknown mapping kind makes its surface inert (kept, binds nothing) and bindings to
/// it read as unbound; a binding to a missing surface reads as unbound; a valid binding is kept. A
/// doc rewrite keeps the unknown mapping verbatim.
#[test]
fn decode_inert_surfaces_and_dangling_bindings_read_unbound() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    for uid in ["a", "b", "c"] {
        persist::add_page_raster(
            dir,
            None,
            &persist::PageRasterSpec { page_idx: 0, uid, name: uid, visible: true, opacity: 1.0, transform: tf(50.0, 50.0), image: &ColorImage::filled([4, 4], Color32::RED) },
        )
        .expect("seed raster");
    }
    let unknown = serde_json::json!({"kind": "cylinder", "radius": 3.0});
    let binding = |surface: &str| serde_json::json!({"surface_uid": surface, "u": 50.0, "v": 50.0, "rotation": 0.0, "scale": 1.0, "warp_disabled": false});
    write_fixture_manifest(
        dir,
        &serde_json::json!({
            "schema_version": 5,
            "pages": [{
                "img_idx": 0,
                "tree": [raster_rec_json("a", Some(binding("good"))), raster_rec_json("b", Some(binding("weird"))), raster_rec_json("c", Some(binding("gone")))],
                "surfaces": [
                    { "uid": "good", "name": "G", "z": 3, "visible": true, "outline_px": [[0.0,0.0],[100.0,0.0],[100.0,100.0],[0.0,100.0]],
                      "mapping": { "kind": "homography", "quad_px": [[0.0,0.0],[100.0,0.0],[100.0,100.0],[0.0,100.0]], "uv_size": [100.0,100.0] },
                      "transform_kind": "raster" },
                    { "uid": "weird", "name": "W", "z": 4, "visible": true, "outline_px": [[0.0,0.0],[100.0,0.0],[100.0,100.0]],
                      "mapping": unknown, "transform_kind": "raster" }
                ]
            }]
        }),
    );
    let mut doc = decode(dir);
    assert_eq!(node(&doc, "a").surface_binding.as_ref().map(|b| b.surface_uid.clone()), Some("good".into()));
    assert!(node(&doc, "b").surface_binding.is_none(), "bound to an inert surface");
    assert!(node(&doc, "c").surface_binding.is_none(), "dangling");
    assert!(matches!(node(&doc, "weird").kind, NodeKind::Surface), "the inert surface stays a node");
    let zs: Vec<(String, u32)> = doc.page(0).expect("page").nodes.iter().map(|n| (n.uid.clone(), n.z)).collect();
    assert_eq!(zs.iter().map(|(_, z)| *z).collect::<Vec<_>>(), vec![0, 1, 2, 3, 4], "unique contiguous Z: {zs:?}");

    // An inert surface binds nothing and cannot be reshaped.
    doc.set_layer_placement(0, "b", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("placed");
    assert_eq!(node(&doc, "b").surface_binding.as_ref().map(|b| b.surface_uid.clone()), Some("good".into()), "only the active surface binds");
    assert!(matches!(doc.set_surface_quad(0, "weird", rect_quad(0.0, 0.0, 9.0, 9.0)), Err(SurfaceEditError::Inert { .. })));

    doc.flush_page(0, dir, None).expect("flush");
    let manifest = compat::read_manifest(&dir.join("layers.json")).expect("read").expect("present");
    let page = manifest.page(0).expect("page");
    let weird = page.surfaces.iter().find(|s| s.uid == "weird").expect("kept");
    assert_eq!(weird.mapping, SurfaceMappingRec::Unknown(unknown), "written back verbatim");
    assert!(page.tree.iter().find(|r| r.uid == "c").is_some_and(|r| r.surface_binding.is_none()), "the dangling binding is cleaned by the doc write");
}

/// Sync flush and the background saver both persist surfaces and bindings; deleting the last
/// surface reaches disk too.
#[test]
fn surfaces_and_bindings_persist_through_flush_and_saver() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let mut doc = doc_with(vec![raster_node("r", [4, 4], tf(900.0, 900.0)), text_node("t", [8, 4], tf(900.0, 900.0))]);
    doc.add_surface(0, perspective_surface("s")).expect("add");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(400.0, 220.0), deform: None }).expect("bind r");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(380.0, 200.0), deform: None }).expect("bind t");
    if let Some(r) = doc.node_mut(0, "r") {
        r.pixels_dirty = true;
    }
    doc.flush_page(0, dir, None).expect("flush");

    let reloaded = decode(dir);
    for uid in ["r", "t"] {
        assert_eq!(node(&reloaded, uid).surface_binding, node(&doc, uid).surface_binding, "{uid} binding round-trips");
        assert_eq!(node(&reloaded, uid).deform.as_ref().map(|d| d.points_px.clone()), node(&doc, uid).deform.as_ref().map(|d| d.points_px.clone()));
    }
    assert_eq!(node(&reloaded, "s").surface_body(), node(&doc, "s").surface_body());
    assert_eq!(node(&reloaded, "s").z, node(&doc, "s").z);

    // Through the saver: a text-only save of a moved bound text carries the binding.
    doc.enable_background_saver(None);
    doc.set_layer_placement(0, "t", PlacementIntent::Uv { u: 120.0, v: 80.0, rotation: 0.0, scale: 1.0 }).expect("uv");
    doc.enqueue_page_text_save(0, dir, None).expect("enqueue");
    assert!(doc.saver_handle().expect("saver").barrier_blocking().is_empty(), "no failed text write");
    let disk = compat::read_manifest(&dir.join("layers.json")).expect("read").expect("present");
    let t_rec = disk.page(0).and_then(|p| p.tree.iter().find(|r| r.uid == "t")).expect("t");
    assert_eq!(t_rec.surface_binding.as_ref().map(|b| [b.u, b.v]), Some([120.0, 80.0]));

    // Deleting the last surface unbinds and empties the side table on disk.
    doc.remove_surface(0, "s").expect("remove");
    doc.enqueue_page_save(0, dir, None).expect("enqueue");
    assert!(doc.saver_handle().expect("saver").barrier_blocking().is_empty(), "no failed text write");
    let disk = compat::read_manifest(&dir.join("layers.json")).expect("read").expect("present");
    let page = disk.page(0).expect("page");
    assert!(page.surfaces.is_empty());
    assert!(page.tree.iter().all(|r| r.surface_binding.is_none()));
    doc.shutdown_saver();
}

/// The page writers that do not own surfaces (a PS raster save, the text writer) keep the side
/// table and every binding verbatim.
#[test]
fn page_writers_preserve_surfaces_and_bindings() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let mut doc = doc_with(vec![raster_node("r", [4, 4], tf(900.0, 900.0)), text_node("t", [8, 4], tf(900.0, 900.0))]);
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 200.0, 200.0)).expect("add");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind r");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(60.0, 60.0), deform: None }).expect("bind t");
    if let Some(r) = doc.node_mut(0, "r") {
        r.pixels_dirty = true;
    }
    doc.flush_page(0, dir, None).expect("flush");
    let snapshot = compat::read_manifest(&dir.join("layers.json")).expect("read").expect("present");

    // A PS-style raster save (no binding knowledge), then a text write of the same page.
    let image = ColorImage::filled([4, 4], Color32::RED);
    let out = RasterLayerOut {
        uid: "r".into(),
        name: "r".into(),
        visible: true,
        opacity: 0.5,
        transform: tf(50.0, 50.0),
        deform: None,
        group_uid: None,
        image: Some(&image),
        image_size: image.size,
        pixels_dirty: false,
        mask_clip: None,
    };
    persist::save_page_rasters(dir, 0, &[out], &[], &[]).expect("raster save");
    doc.flush_page_text(0, dir, None).expect("text flush");
    let after = compat::read_manifest(&dir.join("layers.json")).expect("read").expect("present");
    let (before_page, after_page) = (snapshot.page(0).expect("page"), after.page(0).expect("page"));
    assert_eq!(after_page.surfaces, before_page.surfaces, "side table kept");
    for uid in ["r", "t"] {
        let binding = |page: &PageLayers| page.tree.iter().find(|r| r.uid == uid).and_then(|r| r.surface_binding.clone());
        assert_eq!(binding(after_page), binding(before_page), "{uid} binding kept");
        assert!(binding(after_page).is_some());
    }
    // A band order names the surface and moves it.
    persist::save_page_band_order(dir, 0, &[persist::BandRef::Surface("s".into()), persist::BandRef::Raster("r".into()), persist::BandRef::PinnedText("t".into())])
        .expect("band order");
    let moved = compat::read_manifest(&dir.join("layers.json")).expect("read").expect("present");
    assert_eq!(moved.page(0).and_then(|p| p.surfaces.first()).map(|s| s.z), Some(0));
}

/// Save to project: for a page in both trees the staging page's surfaces win (the `groups`
/// precedent); a committed text whose page text was not owned keeps its committed binding, which
/// reads as unbound when its surface is gone.
#[test]
fn merge_takes_staging_surfaces_and_keeps_unowned_committed_text_bindings() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (committed, unsaved) = (tmp.path().join("committed"), tmp.path().join("unsaved"));
    let surface = |uid: &str| {
        serde_json::json!({ "uid": uid, "name": uid, "z": 1, "visible": true, "outline_px": [[0.0,0.0],[100.0,0.0],[100.0,100.0]],
          "mapping": { "kind": "homography", "quad_px": [[0.0,0.0],[100.0,0.0],[100.0,100.0],[0.0,100.0]], "uv_size": [100.0,100.0] },
          "transform_kind": "raster" })
    };
    let text = serde_json::json!({ "uid": "t", "name": "t", "kind": "text", "z": 0, "layer_idx": 0, "pinned": true, "visible": true, "opacity": 1.0,
        "render_data": { "text": "t" }, "rendered_file": "ps_p0000_t_text.png",
        "transform": { "cx": 5.0, "cy": 5.0, "rotation": 0.0, "scale": 1.0 },
        "surface_binding": { "surface_uid": "old", "u": 5.0, "v": 5.0, "rotation": 0.0, "scale": 1.0, "warp_disabled": false } });
    write_fixture_manifest(&committed, &serde_json::json!({ "schema_version": 5, "pages": [{ "img_idx": 0, "tree": [text], "surfaces": [surface("old")] }] }));
    write_fixture_manifest(&unsaved, &serde_json::json!({ "schema_version": 5, "pages": [{ "img_idx": 0, "tree": [], "surfaces": [surface("new")] }] }));
    persist::merge_unsaved_layers_into_committed(&committed, &unsaved, &std::collections::HashSet::new()).expect("merge");
    let merged: LayersManifest = compat::read_manifest(&committed.join("layers.json")).expect("read").expect("present");
    let page = merged.page(0).expect("page");
    assert_eq!(page.surfaces.iter().map(|s| s.uid.as_str()).collect::<Vec<_>>(), vec!["new"], "staging surfaces win");
    let t = page.tree.iter().find(|r| r.uid == "t").expect("committed text kept");
    assert_eq!(t.surface_binding.as_ref().map(|b| b.surface_uid.as_str()), Some("old"), "kept verbatim on disk");
}

// ---- fix round: refit, refused surface undo, re-add after surface delete, inert bindings ----

/// A re-render refit keeps the binding exactly — even when the outline no longer covers the layer
/// or another surface is now nearer in Z — and only re-materializes for the new size.
#[test]
fn refit_keeps_the_binding_and_never_rebinds() {
    let mut doc = doc_with(vec![text_node("t", [20, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 200.0, 200.0)).expect("add");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
    let binding = node(&doc, "t").surface_binding.clone().expect("bound");
    // An L-shaped source with the same box: the outline no longer covers the layer (a placement
    // would unbind it), while (u, v) and the warp are unchanged.
    let l_shape = [[0.0, 0.0], [200.0, 0.0], [200.0, 20.0], [20.0, 20.0], [20.0, 200.0], [0.0, 200.0]];
    doc.set_surface_source(0, "s", &l_shape).expect("reshape");
    // Another surface right next to it in Z covering the layer.
    doc.add_surface(0, flat_surface("other", 0.0, 0.0, 200.0, 200.0)).expect("add other");
    // An unrecorded re-render at another size, then the refit.
    if let Some(n) = doc.node_mut(0, "t")
        && let NodeBody::Text { image, .. } = &mut n.body
    {
        *image = ColorImage::filled([60, 10], Color32::WHITE);
    }
    let before = doc.refit_bound_layer(0, "t").expect("refit");
    assert_eq!(before.surface_binding.as_ref(), Some(&binding));
    let t = node(&doc, "t");
    assert_eq!(t.surface_binding.as_ref(), Some(&binding), "binding untouched");
    assert!(close(t.deform.as_ref().expect("mesh").points_px[0], [20.0, 45.0], 1e-3), "fitted to the 60 px width");

    // Unbound -> NotBound; a refit past the horizon is refused with nothing changed.
    let mut doc = doc_with(vec![text_node("u", [20, 4], tf(900.0, 900.0)), text_node("t", [20, 4], tf(900.0, 900.0))]);
    assert!(matches!(doc.refit_bound_layer(0, "u"), Err(PlacementError::NotBound { .. })));
    let steep = [[75.0, 0.0], [125.0, 0.0], [200.0, 60.0], [0.0, 60.0]];
    let spec = SurfaceSpec { uid: "s".into(), name: "s".into(), quad_px: steep, source_points: source::rectangle(200.0, 20.0), display_px: None, transform_kind: SurfaceTransformKind::Raster };
    doc.add_surface(0, spec).expect("add");
    let h = Homography::from_quad(steep, [200.0, 20.0]).expect("convex");
    let [cx, cy] = h.forward([100.0, 10.0]).expect("in front");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(cx, cy), deform: None }).expect("bind");
    if let Some(n) = doc.node_mut(0, "t")
        && let NodeBody::Text { image, .. } = &mut n.body
    {
        *image = ColorImage::filled([20, 40], Color32::WHITE);
    }
    let (version, mesh) = (doc.version(), node(&doc, "t").deform.clone());
    assert!(matches!(doc.refit_bound_layer(0, "t"), Err(PlacementError::BeyondHorizon { .. })));
    assert_eq!(doc.version(), version);
    assert_eq!(node(&doc, "t").deform.as_ref().map(|d| d.points_px.clone()), mesh.map(|d| d.points_px));
}

/// A slider edit of a bound layer sets the binding's rotation / scale and nothing else: the surface,
/// `(u, v)` and `warp_disabled` stay, the geometry follows; a refusal changes nothing.
#[test]
fn refit_with_sets_rotation_and_scale_and_keeps_the_rest_of_the_binding() {
    let mut doc = doc_with(vec![text_node("t", [20, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 200.0, 200.0)).expect("add");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
    let binding = node(&doc, "t").surface_binding.clone().expect("bound");
    doc.refit_bound_layer_with(0, "t", Some(0.5), Some(2.0)).expect("refit");
    let t = node(&doc, "t");
    let after = t.surface_binding.clone().expect("still bound");
    assert_eq!((after.surface_uid.as_str(), after.u, after.v, after.warp_disabled), (binding.surface_uid.as_str(), binding.u, binding.v, binding.warp_disabled));
    assert_eq!((after.rotation, after.scale), (0.5, 2.0));
    assert_eq!((t.transform.rotation, t.transform.scale), (0.5, 2.0), "the geometry follows");
    // Only the given value changes.
    doc.refit_bound_layer_with(0, "t", None, Some(1.0)).expect("refit");
    let only_scale = node(&doc, "t").surface_binding.clone().expect("bound");
    assert_eq!((only_scale.rotation, only_scale.scale), (0.5, 1.0));
    // A non-finite value is refused with nothing changed.
    let version = doc.version();
    assert!(matches!(doc.refit_bound_layer_with(0, "t", Some(f32::NAN), None), Err(PlacementError::NonFinite { .. })));
    assert_eq!(doc.version(), version);
}

/// The undo of a grid that a bound layer no longer fits (it grew, unrecorded) is not refused: the
/// grid comes back and the layer keeps its recorded geometry; the older history survives.
#[test]
fn a_surface_undo_a_grown_layer_no_longer_fits_keeps_its_recorded_geometry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut doc = doc_with(vec![text_node("t", [20, 4], tf(900.0, 900.0))]);
    let steep = [[75.0, 0.0], [125.0, 0.0], [200.0, 60.0], [0.0, 60.0]];
    let spec = SurfaceSpec { uid: "s".into(), name: "s".into(), quad_px: steep, source_points: source::rectangle(200.0, 20.0), display_px: None, transform_kind: SurfaceTransformKind::Raster };
    doc.add_surface(0, spec).expect("add");
    let [cx, cy] = Homography::from_quad(steep, [200.0, 20.0]).expect("convex").forward([100.0, 10.0]).expect("in front");
    let before = doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(cx, cy), deform: None }).expect("bind");
    let after = doc.node_geometry(0, "t").expect("t");
    doc.record_edit(LayerEditOp::Geometry { page: 0, uid: "t".into(), before, after });
    // Move the grid to an affine quad (no horizon), recorded.
    let flat = rect_quad(0.0, 0.0, 200.0, 60.0);
    let op = doc.set_surface_quad(0, "s", flat).expect("reshape");
    let LayerEditOp::SurfaceGeometry { bound_before, .. } = &op else {
        panic!("a grid edit is a SurfaceGeometry op");
    };
    let recorded = bound_before.first().map(|b| b.geometry.clone()).expect("the bound text is listed");
    doc.record_edit(op);
    // An unrecorded re-render makes the text too tall for the steep shape.
    doc.set_text_render(0, "t", serde_json::json!({"text": "tall"}), ColorImage::filled([20, 40], Color32::WHITE), RenderedTextExtraInfo::default());
    assert!(node(&doc, "t").surface_binding.is_some());

    let outcome = doc.undo(dir.path(), None).expect("no error").expect("a step");
    assert_eq!(outcome.skipped, 0);
    assert_eq!(outcome.applied, LayerEditKind::Geometry);
    assert_eq!(node(&doc, "s").surface_body().and_then(super::SurfaceBody::shape).map(|s| s.quad_px), Some(steep), "the grid is back");
    let t = node(&doc, "t");
    assert_eq!(t.surface_binding, recorded.surface_binding, "still bound as recorded");
    assert_eq!(t.deform.as_ref().map(|d| d.points_px.clone()), recorded.deform.map(|d| d.points_px), "recorded geometry kept");
    // The older placement step is still there.
    doc.undo(dir.path(), None).expect("no error").expect("a step");
    assert!(node(&doc, "t").surface_binding.is_none(), "back to the unbound start");
}

/// Undoing a layer delete after its surface went away (unrecorded here) restores the layer unbound
/// and flat, never bound to nothing.
#[test]
fn re_adding_a_layer_whose_surface_is_gone_restores_it_unbound() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, perspective_surface("s")).expect("add");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(400.0, 220.0), deform: None }).expect("bind");
    let flat_centre = [node(&doc, "r").transform.cx, node(&doc, "r").transform.cy];
    let snapshot = doc.node_snapshot(0, "r").expect("r");
    assert!(doc.remove_node(0, "r"));
    doc.record_edit(LayerEditOp::node_lifecycle(0, snapshot, crate::layer_model::history::LifecycleDir::Removed));
    assert!(doc.remove_node(0, "s"), "the surface leaves outside the history");

    doc.undo(dir.path(), None).expect("undo").expect("a step");
    let r = node(&doc, "r");
    assert!(r.surface_binding.is_none() && r.deform.is_none(), "unbound and flat");
    assert!(close([r.transform.cx, r.transform.cy], flat_centre, 0.0));
}

/// A binding to a surface of an unknown mapping kind (a newer build's) is read as unbound but written
/// back verbatim with its surface.
#[test]
fn bindings_to_an_inert_surface_survive_a_rewrite() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    persist::add_page_raster(
        dir,
        None,
        &persist::PageRasterSpec { page_idx: 0, uid: "a", name: "a", visible: true, opacity: 1.0, transform: tf(50.0, 50.0), image: &ColorImage::filled([4, 4], Color32::RED) },
    )
    .expect("seed raster");
    let binding = serde_json::json!({"surface_uid": "weird", "u": 7.0, "v": 8.0, "rotation": 0.25, "scale": 2.0, "warp_disabled": true});
    write_fixture_manifest(
        dir,
        &serde_json::json!({
            "schema_version": 5,
            "pages": [{
                "img_idx": 0,
                "tree": [raster_rec_json("a", Some(binding.clone()))],
                "surfaces": [{ "uid": "weird", "name": "W", "z": 1, "visible": true, "outline_px": [[0.0,0.0],[100.0,0.0],[100.0,100.0]],
                               "mapping": {"kind": "cylinder", "radius": 3.0}, "transform_kind": "raster" }]
            }]
        }),
    );
    let mut doc = decode(dir);
    assert!(node(&doc, "a").surface_binding.is_none(), "read as unbound");
    doc.flush_page(0, dir, None).expect("flush");
    let manifest = compat::read_manifest(&dir.join("layers.json")).expect("read").expect("present");
    let rec = manifest.page(0).and_then(|p| p.tree.iter().find(|r| r.uid == "a")).expect("a");
    assert_eq!(serde_json::to_value(&rec.surface_binding).expect("json"), binding, "kept verbatim");
}

// ---- source redesign: the flat source polygon drives the warp scale ----

/// A bound 40×10 text at page (100, 50) on a flat grid `[0, 200] × [0, 100]` with a matching
/// 200×100 rectangle source (flat units = page px).
fn doc_with_text_on_flat_source() -> LayerDoc {
    let mut doc = doc_with(vec![text_node("t", [40, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 200.0, 100.0)).expect("add");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(100.0, 50.0), deform: None }).expect("bind");
    doc
}

fn mesh_corners(doc: &LayerDoc, uid: &str) -> ([f32; 2], [f32; 2]) {
    let mesh = node(doc, uid).deform.clone().expect("materialized");
    (mesh.points_px[0], mesh.points_px[mesh.points_px.len() - 1])
}

#[test]
fn presets_have_their_exact_box_and_are_valid() {
    for points in [source::rectangle(30.0, 12.0), source::triangle(30.0, 12.0), source::ellipse(30.0, 12.0)] {
        assert_eq!(source::source_size(&points), [30.0, 12.0]);
        assert_eq!(validate_outline(&points), Ok(()));
    }
    assert_eq!(source::ellipse(30.0, 12.0).len(), source::ELLIPSE_SEGMENTS);
    let (points, min, size) = source::normalize(&[[5.0, 7.0], [15.0, 7.0], [15.0, 9.0]]).expect("valid");
    assert_eq!((points[0], min, size), ([0.0, 0.0], [5.0, 7.0], [10.0, 2.0]));
}

/// A wider source keeps the grid and compresses the text horizontally; a bigger one shows it
/// smaller in both directions; its relative position in the box is kept (pinned page numbers).
#[test]
fn source_size_drives_the_warp_scale_and_keeps_relative_position() {
    let mut doc = doc_with_text_on_flat_source();
    let (first, last) = mesh_corners(&doc, "t");
    assert!(close(first, [80.0, 45.0], 1e-3) && close(last, [120.0, 55.0], 1e-3), "1:1 to start: {first:?} {last:?}");
    let quad = rect_quad(0.0, 0.0, 200.0, 100.0);

    doc.set_surface_source(0, "s", &source::rectangle(400.0, 100.0)).expect("wider");
    let body = node(&doc, "s").surface_body().cloned().expect("surface");
    assert_eq!(body.shape().map(|s| s.quad_px), Some(quad), "the grid is unchanged");
    assert!(matches!(body.mapping, SurfaceMappingRec::Homography(HomographyRec { uv_size: [400.0, 100.0], .. })), "uv_size = the source box");
    let (first, last) = mesh_corners(&doc, "t");
    assert!(close(first, [90.0, 45.0], 1e-3) && close(last, [110.0, 55.0], 1e-3), "compressed horizontally: {first:?} {last:?}");
    let binding = node(&doc, "t").surface_binding.clone().expect("bound");
    assert_eq!([binding.u, binding.v, binding.scale], [200.0, 50.0, 1.0], "relative position, scale unchanged");

    doc.set_surface_source(0, "s", &source::rectangle(400.0, 200.0)).expect("bigger");
    let (first, last) = mesh_corners(&doc, "t");
    assert!(close(first, [90.0, 47.5], 1e-3) && close(last, [110.0, 52.5], 1e-3), "smaller in both: {first:?} {last:?}");
    let t = node(&doc, "t");
    assert!(close([t.transform.cx, t.transform.cy], [100.0, 50.0], 1e-3), "same page position");
    // A triangle source with the same box: the outline is the page image of the triangle.
    doc.set_surface_source(0, "s", &source::triangle(400.0, 200.0)).expect("triangle");
    let outline = node(&doc, "s").surface_body().map(|b| b.outline_px.clone()).expect("surface");
    assert!(close(outline[0], [100.0, 0.0], 1e-3) && close(outline[1], [200.0, 100.0], 1e-3) && close(outline[2], [0.0, 100.0], 1e-3), "{outline:?}");
}

/// Undo of a source change restores the box, the outline and the bound layer's binding and mesh
/// bit for bit; a moved source vertex beyond the box keeps the drawn polygon in place.
#[test]
fn source_change_undo_restores_everything() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut doc = doc_with_text_on_flat_source();
    let surface_before = node(&doc, "s").surface_body().cloned().expect("surface");
    let text_before = doc.node_geometry(0, "t").expect("t");
    // A vertex dragged left of the box: re-normalized, the display moves by the old box offset.
    let op = doc.set_surface_source(0, "s", &[[-50.0, 0.0], [200.0, 0.0], [200.0, 100.0], [0.0, 100.0]]).expect("reshape");
    let body = node(&doc, "s").surface_body().cloned().expect("surface");
    let src = body.source.clone().expect("source");
    assert_eq!(src.points[0], [0.0, 0.0], "normalized");
    let display_before = surface_before.source.as_ref().expect("source").display_px;
    assert_eq!(src.display_px, [display_before[0] - 50.0, display_before[1]], "the drawn polygon stays in place");
    doc.record_edit(op);
    doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(node(&doc, "s").surface_body(), Some(&surface_before));
    let text = doc.node_geometry(0, "t").expect("t");
    assert_eq!(text.surface_binding, text_before.surface_binding);
    assert_eq!(text.deform.map(|d| d.points_px), text_before.deform.map(|d| d.points_px));
}

/// Moving the drawn source changes only `display_px` (an undo step of its own).
#[test]
fn source_display_move_changes_nothing_else() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut doc = doc_with_text_on_flat_source();
    let surface_before = node(&doc, "s").surface_body().cloned().expect("surface");
    let text_before = doc.node_geometry(0, "t").expect("t");
    let op = doc.set_surface_source_display(0, "s", [500.0, 40.0]).expect("move");
    assert!(matches!(&op, LayerEditOp::SurfaceGeometry { bound_after, .. } if bound_after.is_empty()), "cheap: no bound layer listed");
    let body = node(&doc, "s").surface_body().cloned().expect("surface");
    assert_eq!(body.source.as_ref().map(|s| s.display_px), Some([500.0, 40.0]));
    assert_eq!((body.outline_px.clone(), body.mapping.clone()), (surface_before.outline_px.clone(), surface_before.mapping.clone()));
    assert_eq!(doc.node_geometry(0, "t").map(|g| g.deform.map(|d| d.points_px)), Some(text_before.deform.map(|d| d.points_px)));
    doc.record_edit(op);
    doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(node(&doc, "s").surface_body(), Some(&surface_before));
    assert!(matches!(doc.set_surface_source_display(0, "s", [f32::NAN, 0.0]), Err(SurfaceEditError::Mapping(_))));
}

/// Undo of a grid move restores the grid and the bound layer's mesh.
#[test]
fn grid_move_undo_restores_the_layer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut doc = doc_with_text_on_flat_source();
    let before = doc.node_geometry(0, "t").expect("t");
    let op = doc.set_surface_quad(0, "s", [[20.0, 0.0], [180.0, 10.0], [200.0, 100.0], [0.0, 90.0]]).expect("move");
    assert_ne!(doc.node_geometry(0, "t").and_then(|g| g.deform).map(|d| d.points_px), before.deform.clone().map(|d| d.points_px));
    doc.record_edit(op);
    doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(doc.node_geometry(0, "t").and_then(|g| g.deform).map(|d| d.points_px), before.deform.map(|d| d.points_px));
    assert_eq!(node(&doc, "s").surface_body().and_then(super::SurfaceBody::shape).map(|s| s.quad_px), Some(rect_quad(0.0, 0.0, 200.0, 100.0)));
}

/// A record without `source` (an earlier writer): an outline equal to the grid becomes a rectangle
/// of `uv_size`; another outline becomes its inverse-mapped, normalized polygon, `uv_size` follows
/// its box and the bound layer keeps its page position.
#[test]
fn a_surface_without_source_gets_one_on_read() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    persist::add_page_raster(
        dir,
        None,
        &persist::PageRasterSpec { page_idx: 0, uid: "a", name: "a", visible: true, opacity: 1.0, transform: tf(50.0, 10.0), image: &ColorImage::filled([4, 4], Color32::RED) },
    )
    .expect("seed raster");
    let binding = serde_json::json!({"surface_uid": "tri", "u": 50.0, "v": 10.0, "rotation": 0.0, "scale": 1.0, "warp_disabled": false});
    let quad = serde_json::json!([[0.0,0.0],[100.0,0.0],[100.0,100.0],[0.0,100.0]]);
    write_fixture_manifest(
        dir,
        &serde_json::json!({
            "schema_version": 5,
            "pages": [{
                "img_idx": 0,
                "tree": [raster_rec_json("a", Some(binding))],
                "surfaces": [
                    { "uid": "rect", "name": "R", "z": 1, "visible": true, "outline_px": quad.clone(),
                      "mapping": { "kind": "homography", "quad_px": quad.clone(), "uv_size": [100.0, 100.0] }, "transform_kind": "raster" },
                    { "uid": "tri", "name": "T", "z": 2, "visible": true, "outline_px": [[0.0,0.0],[100.0,0.0],[0.0,50.0]],
                      "mapping": { "kind": "homography", "quad_px": quad, "uv_size": [100.0, 100.0] }, "transform_kind": "raster" }
                ]
            }]
        }),
    );
    let doc = decode(dir);
    let rect = node(&doc, "rect").surface_body().cloned().expect("rect");
    let src = rect.source.clone().expect("derived");
    assert_eq!(src.points, source::rectangle(100.0, 100.0));
    assert_eq!(src.display_px, source::default_display_px(&rect_quad(0.0, 0.0, 100.0, 100.0)));
    let tri = node(&doc, "tri").surface_body().cloned().expect("tri");
    let tri_src = tri.source.clone().expect("derived");
    assert_eq!(tri_src.points.len(), 3);
    assert!(close(source::source_size(&tri_src.points), [100.0, 50.0], 1e-3));
    assert!(matches!(tri.mapping, SurfaceMappingRec::Homography(HomographyRec { uv_size, .. }) if close(uv_size, [100.0, 50.0], 1e-3)));
    let a = node(&doc, "a");
    let binding = a.surface_binding.clone().expect("still bound");
    assert!(close([binding.u, binding.v], [50.0, 5.0], 1e-3), "relative position kept: {binding:?}");
    assert!(close([a.transform.cx, a.transform.cy], [50.0, 10.0], 1e-3), "same page position");
}
