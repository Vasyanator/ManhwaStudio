/*
File: crates/ms-models/src/layer_model/surface/tests.rs

Purpose:
Unit tests of transformation layers: the homography (identity, horizon, refusals, Jacobian), the
grid (mesh) mapping (bilinear 2 × 2, homography reproduction, inverse, Jacobian, fold rule, Coons
interior, record shape) and its doc edits (mode switch, lattice writes, count change, interior
toggle, rotation, undo / redo), the contour grid's doc edits (mode switches both ways, handle writes,
counts, source reset vs box scale, star-shape refusal, record shape, undo / redo; its math is tested
in `contour.rs`), the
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
use super::mapping::{Homography, MappingError, SurfaceMapping};
use super::mesh::{MeshMapping, coons_interior};
use super::{ContourDensity, ContourGrid, ContourHandle};
use super::materialize::{MAX_CHORD_ERROR_PX, MAX_GRID, MIN_GRID, footprint_uv, grid_for, materialize};
use super::source;
use super::{PlacementError, PlacementIntent, SurfaceEditError, SurfaceGrid, SurfaceMode, SurfaceParamsValue, SurfaceSpec};
use crate::layer_model::compat;
use crate::layer_model::geometry::MeshGrid;
use crate::layer_model::history::{LayerEditKind, LayerEditOp, NodeGeometry};
use crate::layer_model::layer_doc::{DecodedPagePayload, LayerDoc, LayerNode, NodeBody, NodeKind};
use crate::layer_model::manifest::{
    ContourRec, HomographyRec, LayerKindRec, LayerRec, LayersManifest, MeshRec, PageLayers, SurfaceBindingRec, SurfaceMappingRec, SurfaceRec,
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
        source: source::SourceShape::polygon(source::rectangle(w, h)),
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
        source: source::SourceShape::polygon(source::rectangle(600.0, 200.0)),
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
    assert_eq!(SurfaceMapping::from_rec(&SurfaceMappingRec::Unknown(serde_json::json!({"kind": "cylinder"}))).err(), Some(MappingError::UnknownKind));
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
    let layer = BindingProbe { z: 5, footprint: footprint_polygon(&tf(50.0, 50.0), [10, 10]).to_vec() };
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
    assert_eq!(grid_for(&SurfaceMapping::Homography(identity), &footprint).expect("in front"), [MIN_GRID, MIN_GRID], "an affine surface needs no density");

    let chosen: Vec<usize> = explorer_cases()
        .into_iter()
        .map(|quad| {
            let h = Homography::from_quad(quad, [600.0, 200.0]).expect("convex");
            let [n, rows] = grid_for(&SurfaceMapping::Homography(h), &footprint).expect("in front");
            assert_eq!(n, rows);
            assert!(n % 2 == 1 && (MIN_GRID..=MAX_GRID).contains(&n), "odd density in range: {n}");
            if n < MAX_GRID {
                let binding = SurfaceBindingRec { surface_uid: "s".into(), u: 300.0, v: 100.0, rotation: 0.0, scale: 1.0, warp_disabled: false };
                let (_, mesh) = materialize(&binding, &SurfaceMapping::Homography(h), [600, 200]).expect("in front");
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
    let (transform, mesh) = materialize(&binding, &SurfaceMapping::Homography(h), [40, 20]).expect("in front");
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
    let (transform, mesh) = materialize(&binding, &SurfaceMapping::Homography(h), [100, 40]).expect("in front");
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
    let refused = doc.set_surface_source(0, "s", &source::SourceShape::polygon(source::rectangle(200.0, 4.0)));
    assert!(matches!(refused, Err(SurfaceEditError::BoundLayerBeyondHorizon { .. })), "{refused:?}");
    assert_eq!(doc.version(), version);
    assert!(matches!(doc.set_surface_source(0, "s", &source::SourceShape::polygon(vec![[0.0, 0.0], [1.0, 1.0]])), Err(SurfaceEditError::Outline(OutlineError::TooFewPoints))));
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
            source: Some(SurfaceSourceRec { points: source::rectangle(10.0, 5.0), display_px: [20.0, 0.0], smooth: false }),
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
    doc.set_surface_source(0, "s", &source::SourceShape::polygon(l_shape.to_vec())).expect("reshape");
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
    let spec = SurfaceSpec { uid: "s".into(), name: "s".into(), quad_px: steep, source: source::SourceShape::polygon(source::rectangle(200.0, 20.0)), display_px: None, transform_kind: SurfaceTransformKind::Raster };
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
    let spec = SurfaceSpec { uid: "s".into(), name: "s".into(), quad_px: steep, source: source::SourceShape::polygon(source::rectangle(200.0, 20.0)), display_px: None, transform_kind: SurfaceTransformKind::Raster };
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
    assert_eq!(node(&doc, "s").surface_body().and_then(super::SurfaceBody::shape).map(|s| s.grid), Some(SurfaceGrid::Quad(steep)), "the grid is back");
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
    for points in [source::rectangle(30.0, 12.0), source::triangle(30.0, 12.0)] {
        assert_eq!(source::source_size(&points, false), [30.0, 12.0]);
        assert_eq!(validate_outline(&points), Ok(()));
    }
    for n in [3, 4, 5, 8, 32] {
        let controls = source::smooth_ellipse(30.0, 12.0, n, 0.0);
        assert_eq!(controls.len(), n);
        assert!(close(source::source_size(&controls, true), [30.0, 12.0], 1e-3), "{n} handles keep the box");
        assert_eq!(source::validate_shape(&controls, true), Ok(()), "{n} handles make a valid shape");
    }
    let (points, min, size) = source::normalize(&[[5.0, 7.0], [15.0, 7.0], [15.0, 9.0]], false).expect("valid");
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

    doc.set_surface_source(0, "s", &source::SourceShape::polygon(source::rectangle(400.0, 100.0))).expect("wider");
    let body = node(&doc, "s").surface_body().cloned().expect("surface");
    assert_eq!(body.shape().map(|s| s.grid), Some(SurfaceGrid::Quad(quad)), "the grid is unchanged");
    assert!(matches!(body.mapping, SurfaceMappingRec::Homography(HomographyRec { uv_size: [400.0, 100.0], .. })), "uv_size = the source box");
    let (first, last) = mesh_corners(&doc, "t");
    assert!(close(first, [90.0, 45.0], 1e-3) && close(last, [110.0, 55.0], 1e-3), "compressed horizontally: {first:?} {last:?}");
    let binding = node(&doc, "t").surface_binding.clone().expect("bound");
    assert_eq!([binding.u, binding.v, binding.scale], [200.0, 50.0, 1.0], "relative position, scale unchanged");

    doc.set_surface_source(0, "s", &source::SourceShape::polygon(source::rectangle(400.0, 200.0))).expect("bigger");
    let (first, last) = mesh_corners(&doc, "t");
    assert!(close(first, [90.0, 47.5], 1e-3) && close(last, [110.0, 52.5], 1e-3), "smaller in both: {first:?} {last:?}");
    let t = node(&doc, "t");
    assert!(close([t.transform.cx, t.transform.cy], [100.0, 50.0], 1e-3), "same page position");
    // A triangle source with the same box: the outline is the page image of the triangle.
    doc.set_surface_source(0, "s", &source::SourceShape::polygon(source::triangle(400.0, 200.0))).expect("triangle");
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
    let op = doc.set_surface_source(0, "s", &source::SourceShape::polygon(vec![[-50.0, 0.0], [200.0, 0.0], [200.0, 100.0], [0.0, 100.0]])).expect("reshape");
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
    assert_eq!(node(&doc, "s").surface_body().and_then(super::SurfaceBody::shape).map(|s| s.grid), Some(SurfaceGrid::Quad(rect_quad(0.0, 0.0, 200.0, 100.0))));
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
    assert!(close(source::source_size(&tri_src.points, tri_src.smooth), [100.0, 50.0], 1e-3));
    assert!(matches!(tri.mapping, SurfaceMappingRec::Homography(HomographyRec { uv_size, .. }) if close(uv_size, [100.0, 50.0], 1e-3)));
    let a = node(&doc, "a");
    let binding = a.surface_binding.clone().expect("still bound");
    assert!(close([binding.u, binding.v], [50.0, 5.0], 1e-3), "relative position kept: {binding:?}");
    assert!(close([a.transform.cx, a.transform.cy], [50.0, 10.0], 1e-3), "same page position");
}

// ---- smooth sources ----

/// Four control points evenly on a circle reproduce it closely through `k(4)` (the standard
/// 4-arc approximation stays well within 0.1 % of the radius), and every control point is on the
/// flattened curve (the first sample of its segment).
#[test]
fn a_four_point_smooth_circle_stays_on_its_circle() {
    let controls = source::smooth_ellipse(200.0, 200.0, 4, 0.0);
    for (got, want) in controls.iter().zip([[100.0, 0.0], [200.0, 100.0], [100.0, 200.0], [0.0, 100.0]]) {
        assert!(close(*got, want, 1e-3), "top first, clockwise on the page: {controls:?}");
    }
    let polygon = source::shape_polygon(&controls, true);
    assert_eq!(polygon.len(), 4 * source::SMOOTH_SAMPLES_PER_SEGMENT);
    for p in polygon.iter() {
        let radius = (p[0] - 100.0).hypot(p[1] - 100.0);
        assert!((radius - 100.0).abs() <= 0.1, "sample {p:?} at radius {radius}");
    }
    for (i, control) in controls.iter().enumerate() {
        assert_eq!(polygon[i * source::SMOOTH_SAMPLES_PER_SEGMENT], *control);
    }
    assert_eq!(source::control_segment_of_edge(2 * source::SMOOTH_SAMPLES_PER_SEGMENT + 5, true), 2);
    assert_eq!(source::control_segment_of_edge(7, false), 7);
}

/// A smooth source is normalized and sized by its CURVE's box (a 3-point curve bulges past its
/// control triangle), and the control points move with it.
#[test]
fn a_smooth_source_is_normalized_by_its_curve_box() {
    let controls = [[10.0, 10.0], [30.0, 10.0], [20.0, 30.0]];
    let (curve_min, curve_max) = super::geometry::polygon_bounds(&source::shape_polygon(&controls, true)).expect("a curve");
    assert!(curve_min[1] < 10.0 && curve_max[0] > 30.0, "the curve bulges past its control points: {curve_min:?} {curve_max:?}");
    let (points, min, size) = source::normalize(&controls, true).expect("valid");
    assert_eq!(min, curve_min);
    assert!(close(size, [curve_max[0] - curve_min[0], curve_max[1] - curve_min[1]], 1e-4));
    assert_eq!(points[0], [10.0 - curve_min[0], 10.0 - curve_min[1]]);
    let (normalized_min, _) = super::geometry::polygon_bounds(&source::shape_polygon(&points, true)).expect("a curve");
    assert!(close(normalized_min, [0.0, 0.0], 1e-4), "the curve's box starts at the origin: {normalized_min:?}");
    assert!(close(source::source_size(&points, true), size, 1e-4));
    // As a polygon the same points have the control box.
    assert_eq!(source::source_size(&controls, false), [20.0, 20.0]);
    // Two control points are refused.
    assert_eq!(source::validate_shape(&controls[..2], true), Err(OutlineError::TooFewPoints));
}

/// Scaling the control points scales the curve identically (the stitch's affine scale of
/// `source.points` needs no curve math).
#[test]
fn a_scaled_smooth_source_scales_its_curve() {
    let controls = source::smooth_ellipse(40.0, 20.0, 5, 0.0);
    let scaled: Vec<[f32; 2]> = controls.iter().map(|p| [p[0] * 2.0, p[1] * 3.0]).collect();
    let curve = source::shape_polygon(&controls, true);
    let scaled_curve = source::shape_polygon(&scaled, true);
    assert_eq!(curve.len(), scaled_curve.len());
    for (a, b) in curve.iter().zip(scaled_curve.iter()) {
        assert!(close([a[0] * 2.0, a[1] * 3.0], *b, 1e-3), "{a:?} scaled is not {b:?}");
    }
    assert!(close(source::source_size(&scaled, true), [80.0, 60.0], 1e-3));
}

/// A polygon source serializes exactly as before (no `smooth` key); a smooth one round-trips.
#[test]
fn source_serialization_keeps_polygons_unchanged_and_round_trips_smooth() {
    let polygon = SurfaceSourceRec { points: source::rectangle(10.0, 5.0), display_px: [1.0, 2.0], smooth: false };
    let json = serde_json::to_value(&polygon).expect("serializes");
    assert_eq!(json, serde_json::json!({ "points": [[0.0, 0.0], [10.0, 0.0], [10.0, 5.0], [0.0, 5.0]], "display_px": [1.0, 2.0] }));
    let read: SurfaceSourceRec = serde_json::from_value(json).expect("reads");
    assert_eq!(read, polygon);
    let smooth = SurfaceSourceRec { points: source::smooth_ellipse(10.0, 5.0, 4, 0.0), display_px: [1.0, 2.0], smooth: true };
    let json = serde_json::to_value(&smooth).expect("serializes");
    assert_eq!(json["smooth"], serde_json::json!(true));
    let read: SurfaceSourceRec = serde_json::from_value(json).expect("reads");
    assert_eq!(read, smooth);
}

/// A smooth source edit keeps the record smooth, sizes `uv_size` and the outline by the curve, and
/// reading the stored record back re-places no binding.
#[test]
fn a_smooth_source_edit_drives_the_outline_and_reads_back_unchanged() {
    let mut doc = doc_with(Vec::new());
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 100.0, 100.0)).expect("add");
    let shape = source::SourceShape::smooth(source::smooth_ellipse(100.0, 50.0, 6, 0.0));
    doc.set_surface_source(0, "s", &shape).expect("smooth source");
    let body = node(&doc, "s").surface_body().cloned().expect("surface");
    let stored = body.source.clone().expect("active");
    assert!(stored.smooth);
    assert_eq!(stored.points.len(), 6);
    assert_eq!(body.outline_px.len(), 6 * source::SMOOTH_SAMPLES_PER_SEGMENT, "the outline is the image of the curve");
    let SurfaceMappingRec::Homography(rec) = body.mapping.clone() else {
        panic!("a homography surface");
    };
    assert!(close(rec.uv_size, [100.0, 50.0], 1e-3), "uv_size is the curve's box: {:?}", rec.uv_size);
    let read = source::body_from_record(body.outline_px.clone(), body.mapping.clone(), Some(stored.clone()), body.transform_kind.clone());
    assert!(read.inert.is_none());
    assert!(read.uv_rescale.is_none(), "a re-read smooth source does not re-place its bindings");
    assert!(read.body.source.as_ref().is_some_and(|src| src.smooth && src.points.len() == 6));
    // A display move keeps the source smooth.
    doc.set_surface_source_display(0, "s", [300.0, 10.0]).expect("display");
    assert!(node(&doc, "s").surface_body().and_then(|b| b.source.as_ref()).is_some_and(|src| src.smooth));
}

/// The rotation range is one handle step; half a step puts the points halfway between the
/// phase-0 ones; an off-axis phase still fills the same box after normalization.
#[test]
fn a_rotated_smooth_ellipse_keeps_its_box() {
    assert_eq!(source::ellipse_phase_step_deg(4), 90.0);
    assert_eq!(source::ellipse_phase_step_deg(5), 72.0);
    // A circle: phase 0 starts at the top, half a step (45°) between the top and the right point.
    let at_zero = source::smooth_ellipse(200.0, 200.0, 4, 0.0);
    let at_half = source::smooth_ellipse(200.0, 200.0, 4, 45.0);
    assert!(close(at_zero[0], [100.0, 0.0], 1e-3));
    let (dx, dy) = (at_half[0][0] - 100.0, at_half[0][1] - 100.0);
    assert!(dx > 0.0 && dy < 0.0 && (dx + dy).abs() < 1.0, "half a step lies on the diagonal: {:?}", at_half[0]);
    for (n, phase) in [(4, 30.0), (5, 13.0), (7, 40.0), (32, 5.0)] {
        let controls = source::smooth_ellipse(120.0, 40.0, n, phase);
        let (points, _, size) = source::normalize(&controls, true).expect("valid");
        assert!(close(size, [120.0, 40.0], 1e-3), "{n} handles at {phase}°: {size:?}");
        assert!(close(source::source_size(&points, true), [120.0, 40.0], 1e-3));
    }
}

// ---- grid (mesh) mode ----

/// A uniform row-major `cols × rows` lattice over the page rect `(x, y, w, h)`.
fn uniform_lattice(cols: usize, rows: usize, x: f32, y: f32, w: f32, h: f32) -> Vec<[f32; 2]> {
    (0..rows)
        .flat_map(|j| (0..cols).map(move |i| [x + w * i as f32 / (cols - 1) as f32, y + h * j as f32 / (rows - 1) as f32]))
        .collect()
}

fn lerp2(a: [f32; 2], b: [f32; 2], t: f32) -> [f32; 2] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
}

/// A bent 3 × 3 lattice over the page rect (100, 100, 300, 200): top middle up, bottom middle down,
/// centre pushed right (fold-free).
fn bent_lattice() -> Vec<[f32; 2]> {
    let mut points = uniform_lattice(3, 3, 100.0, 100.0, 300.0, 200.0);
    points[1][1] -= 30.0;
    points[7][1] += 30.0;
    points[4][0] += 20.0;
    points
}

/// The mesh grid of surface `uid` (panics on a perspective one: a test helper).
fn mesh_grid_of(doc: &LayerDoc, uid: &str) -> super::MeshGrid {
    match node(doc, uid).surface_body().and_then(super::SurfaceBody::shape).map(|s| s.grid) {
        Some(SurfaceGrid::Mesh(grid)) => grid,
        other => panic!("not a grid-mode surface: {other:?}"),
    }
}

#[test]
fn a_two_by_two_mesh_is_bilinear() {
    // Row-major: TL, TR, BL, BR.
    let corners = [[10.0, 20.0], [110.0, 30.0], [0.0, 140.0], [120.0, 120.0]];
    let mesh = MeshMapping::new(2, 2, &corners, [50.0, 40.0]).expect("usable");
    for a in 0..=10 {
        for b in 0..=10 {
            let (s, t) = (a as f32 / 10.0, b as f32 / 10.0);
            let expected = lerp2(lerp2(corners[0], corners[1], s), lerp2(corners[2], corners[3], s), t);
            let got = mesh.forward([s * 50.0, t * 40.0]).expect("inside");
            assert!(close(got, expected, 1e-3), "({s}, {t}): {got:?} vs {expected:?}");
        }
    }
}

/// A 9 × 9 lattice sampled from a moderate perspective reproduces the homography closely, and the
/// lattice handles exactly.
#[test]
fn a_mesh_sampled_from_a_homography_reproduces_it() {
    let quad = [[0.0, 0.0], [600.0, 30.0], [600.0, 170.0], [0.0, 200.0]];
    let h = SurfaceMapping::Homography(Homography::from_quad(quad, [600.0, 200.0]).expect("convex"));
    let lattice = h.lattice(9, 9).expect("in front");
    assert_eq!((lattice[0], lattice[8], lattice[80], lattice[72]), (quad[0], quad[1], quad[2], quad[3]), "the corners are exact");
    let mesh = MeshMapping::new(9, 9, &lattice, [600.0, 200.0]).expect("usable");
    let mut worst = 0.0_f32;
    for a in 0..=60 {
        for b in 0..=60 {
            let uv = [a as f32 * 10.0, b as f32 * 200.0 / 60.0];
            let (exact, got) = (h.forward(uv).expect("in front"), mesh.forward(uv).expect("inside"));
            worst = worst.max((exact[0] - got[0]).hypot(exact[1] - got[1]));
        }
    }
    // Measured 0.099 px (second-order end tangents; the first-order reflected end gave 0.81 px).
    assert!(worst < 0.15, "max deviation {worst} px");
}

#[test]
fn a_bent_mesh_round_trips_forward_and_inverse() {
    let mesh = MeshMapping::new(3, 3, &bent_lattice(), [150.0, 100.0]).expect("fold-free");
    // Inside the rectangle and a little beyond it (the linear extension).
    for a in -2..=12 {
        for b in -2..=12 {
            let uv = [a as f32 * 15.0, b as f32 * 10.0];
            let px = mesh.forward(uv).expect("inside the horizon");
            let back = mesh.inverse(px).expect("a preimage");
            assert!(close(back, uv, 1e-2), "{uv:?} -> {px:?} -> {back:?}");
        }
    }
    // Every handle is interpolated exactly.
    assert!(close(mesh.forward([75.0, 0.0]).expect("inside"), [250.0, 70.0], 1e-3));
    assert!(close(mesh.forward([75.0, 50.0]).expect("inside"), [270.0, 200.0], 1e-3));
    // Beyond the horizon there is no image, and a far point has no preimage.
    assert!(mesh.forward([150.0 * 2.0, 50.0]).is_none());
    assert!(mesh.inverse([1.0e5, 1.0e5]).is_none());
    let generic = SurfaceMapping::Mesh(std::sync::Arc::new(mesh.clone()));
    assert_eq!(generic.uv_size(), [150.0, 100.0]);
    assert!(!generic.keeps_lines_straight());
}

#[test]
fn mesh_jacobian_matches_finite_differences() {
    let mesh = MeshMapping::new(3, 3, &bent_lattice(), [150.0, 100.0]).expect("fold-free");
    let eps = 0.01_f32;
    for uv in [[20.0, 30.0], [75.0, 50.0], [140.0, 90.0], [100.0, 10.0]] {
        let j = mesh.jacobian(uv).expect("inside");
        let f = |p: [f32; 2]| mesh.forward(p).expect("inside");
        let (u0, u1) = (f([uv[0] - eps, uv[1]]), f([uv[0] + eps, uv[1]]));
        let (v0, v1) = (f([uv[0], uv[1] - eps]), f([uv[0], uv[1] + eps]));
        let fd = [[(u1[0] - u0[0]) / (2.0 * eps), (v1[0] - v0[0]) / (2.0 * eps)], [(u1[1] - u0[1]) / (2.0 * eps), (v1[1] - v0[1]) / (2.0 * eps)]];
        for (row, fd_row) in j.iter().zip(fd.iter()) {
            for (a, b) in row.iter().zip(fd_row.iter()) {
                assert!((a - b).abs() < 2e-2, "{uv:?}: {j:?} vs {fd:?}");
            }
        }
    }
}

#[test]
fn folded_or_mis_sized_meshes_are_refused() {
    let mut folded = bent_lattice();
    // The centre dragged past the right edge: the cells between fold over.
    folded[4] = [480.0, 200.0];
    assert_eq!(MeshMapping::new(3, 3, &folded, [1.0, 1.0]), Err(MappingError::Folded));
    // A boundary that crosses itself (a twisted top edge) folds too.
    let mut twisted = uniform_lattice(3, 2, 0.0, 0.0, 100.0, 100.0);
    twisted.swap(0, 2);
    assert_eq!(MeshMapping::new(3, 2, &twisted, [1.0, 1.0]), Err(MappingError::Folded));
    let flat = uniform_lattice(3, 3, 0.0, 0.0, 100.0, 100.0);
    assert_eq!(MeshMapping::new(1, 9, &flat, [1.0, 1.0]), Err(MappingError::LatticeSize));
    assert_eq!(MeshMapping::new(3, 2, &flat, [1.0, 1.0]), Err(MappingError::LatticeSize));
    let big = uniform_lattice(10, 2, 0.0, 0.0, 100.0, 100.0);
    assert_eq!(MeshMapping::new(10, 2, &big, [1.0, 1.0]), Err(MappingError::LatticeSize));
    assert_eq!(MeshMapping::new(3, 3, &flat, [0.0, 1.0]), Err(MappingError::InvalidUvSize));
    let mut nan = flat.clone();
    nan[4][0] = f32::NAN;
    assert_eq!(MeshMapping::new(3, 3, &nan, [1.0, 1.0]), Err(MappingError::NonFinite));
    // A mirrored lattice (one consistent negative sign) is usable, as a mirrored quad is.
    let mirrored: Vec<[f32; 2]> = flat.iter().map(|p| [100.0 - p[0], p[1]]).collect();
    assert!(MeshMapping::new(3, 3, &mirrored, [1.0, 1.0]).is_ok());
}

/// The Coons interior of a boundary that is an affine image of a uniform lattice is the affine
/// image of the interior, whatever the interior held.
#[test]
fn the_coons_interior_of_an_affine_boundary_is_affine() {
    let affine = |p: [f32; 2]| [2.0 * p[0] + 0.5 * p[1] + 10.0, -0.3 * p[0] + 1.5 * p[1] + 5.0];
    let expected: Vec<[f32; 2]> = uniform_lattice(4, 5, 0.0, 0.0, 30.0, 40.0).into_iter().map(affine).collect();
    let mut garbage = expected.clone();
    for (idx, p) in garbage.iter_mut().enumerate() {
        let (i, j) = (idx % 4, idx / 4);
        if i > 0 && i < 3 && j > 0 && j < 4 {
            *p = [0.0, 0.0];
        }
    }
    let derived = coons_interior(4, 5, &garbage);
    for (got, want) in derived.iter().zip(expected.iter()) {
        assert!(close(*got, *want, 1e-3), "{got:?} vs {want:?}");
    }
    // No interior (a side of 2): unchanged.
    assert_eq!(coons_interior(2, 5, &garbage[..10]), garbage[..10].to_vec());
}

#[test]
fn mesh_records_round_trip_and_tag_their_kind() {
    let rec = SurfaceMappingRec::Mesh(MeshRec { cols: 2, rows: 2, points_px: vec![[0.0, 0.0], [10.0, 0.0], [0.0, 5.0], [10.0, 5.0]], uv_size: [10.0, 5.0], interior: true });
    let json = serde_json::to_string(&rec).expect("serialize");
    assert_eq!(json, r#"{"kind":"mesh","cols":2,"rows":2,"points_px":[[0.0,0.0],[10.0,0.0],[0.0,5.0],[10.0,5.0]],"uv_size":[10.0,5.0],"interior":true}"#);
    assert_eq!(serde_json::from_str::<SurfaceMappingRec>(&json).expect("parse"), rec);
    // `interior` defaults to off; a mesh record that does not parse is kept verbatim.
    let no_flag = serde_json::json!({"kind": "mesh", "cols": 2, "rows": 2, "points_px": [[0.0, 0.0], [10.0, 0.0], [0.0, 5.0], [10.0, 5.0]], "uv_size": [10.0, 5.0]});
    assert!(matches!(serde_json::from_value::<SurfaceMappingRec>(no_flag).expect("parse"), SurfaceMappingRec::Mesh(MeshRec { interior: false, .. })));
    let broken = serde_json::json!({"kind": "mesh", "cols": "three"});
    assert_eq!(serde_json::from_value::<SurfaceMappingRec>(broken.clone()).expect("parse"), SurfaceMappingRec::Unknown(broken));
    // A stored mesh body reads back active, its outline densified along the curved edges.
    let grid = SurfaceGrid::Mesh(super::MeshGrid { cols: 3, rows: 3, points_px: bent_lattice(), interior: true });
    let source = SurfaceSourceRec { points: source::rectangle(150.0, 100.0), display_px: [0.0, 0.0], smooth: false };
    let (body, _) = source::active_body(grid, source, SurfaceTransformKind::Raster).expect("active");
    assert!(body.outline_px.len() > 4, "densified: {}", body.outline_px.len());
    assert!(body.outline_px.iter().any(|p| close(*p, [250.0, 70.0], 1e-3)), "the bent top passes its handle");
    let read = source::body_from_record(body.outline_px.clone(), body.mapping.clone(), body.source.clone(), SurfaceTransformKind::Raster);
    assert!(read.inert.is_none() && read.uv_rescale.is_none(), "{:?}", read.inert);
    assert_eq!(read.body, body);
}

/// The grid-mode doc fixture: raster `r` bound at (50, 50) to the flat 200 × 200 surface `s` switched
/// to the grid mode (recorded). Returns the doc.
fn doc_with_mesh_surface() -> LayerDoc {
    let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 200.0, 200.0)).expect("add");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
    let op = doc.set_surface_mode(0, "s", SurfaceMode::Mesh).expect("to the grid mode");
    doc.record_edit(op);
    doc
}

#[test]
fn switching_modes_samples_the_mapping_and_keeps_the_corners() {
    let doc = doc_with_mesh_surface();
    let grid = mesh_grid_of(&doc, "s");
    assert_eq!((grid.cols, grid.rows, grid.interior), (super::DEFAULT_MESH_COLS, super::DEFAULT_MESH_ROWS, super::DEFAULT_MESH_INTERIOR));
    assert_eq!(grid.points_px, uniform_lattice(3, 3, 0.0, 0.0, 200.0, 200.0), "a flat homography sampled exactly");
    let r = node(&doc, "r");
    assert!(close([r.transform.cx, r.transform.cy], [50.0, 50.0], 1e-3), "the layer did not move");
    assert!(r.surface_binding.is_some());

    let mut doc = doc;
    let mut bent = uniform_lattice(3, 3, 0.0, 0.0, 200.0, 200.0);
    bent[0] = [-10.0, -20.0];
    doc.set_surface_mesh_points(0, "s", bent).expect("bend a corner");
    doc.set_surface_mode(0, "s", SurfaceMode::Perspective).expect("back to the perspective");
    let shape = node(&doc, "s").surface_body().and_then(super::SurfaceBody::shape).expect("active");
    assert_eq!(shape.grid, SurfaceGrid::Quad([[-10.0, -20.0], [200.0, 0.0], [200.0, 200.0], [0.0, 200.0]]), "the lattice corners become the quad");
}

#[test]
fn a_mesh_edit_rematerializes_bound_layers_and_derives_the_interior() {
    let mut doc = doc_with_mesh_surface();
    let before = doc.node_geometry(0, "r").expect("r");
    let mut points = uniform_lattice(3, 3, 0.0, 0.0, 200.0, 200.0);
    points[1] = [100.0, -30.0];
    // Interior off: whatever the centre holds is replaced by the Coons patch of the boundary.
    points[4] = [0.0, 0.0];
    let op = doc.set_surface_mesh_points(0, "s", points).expect("bend the top");
    let grid = mesh_grid_of(&doc, "s");
    assert!(close(grid.points_px[4], [100.0, 85.0], 1e-3), "derived centre {:?}", grid.points_px[4]);
    let r = node(&doc, "r");
    let mapping = node(&doc, "s").surface_body().and_then(super::SurfaceBody::active_mapping).expect("active");
    let binding = r.surface_binding.clone().expect("still bound");
    assert!(close([binding.u, binding.v], [50.0, 50.0], 1e-3), "(u, v) unchanged");
    assert!(close([r.transform.cx, r.transform.cy], mapping.forward([50.0, 50.0]).expect("inside"), 1e-3), "follows the mesh");
    assert_ne!(r.deform.as_ref().map(|d| d.points_px.clone()), before.deform.map(|d| d.points_px), "re-materialized");
    let LayerEditOp::SurfaceGeometry { after, .. } = &op else {
        panic!("a grid edit is a SurfaceGeometry op");
    };
    assert_eq!(after.grid, SurfaceGrid::Mesh(grid.clone()), "the op records the stored (derived) lattice");
}

#[test]
fn mesh_count_and_interior_edits() {
    let mut doc = doc_with_mesh_surface();
    let mut points = uniform_lattice(3, 3, 0.0, 0.0, 200.0, 200.0);
    points[1] = [100.0, -30.0];
    points[8] = [230.0, 210.0];
    doc.set_surface_mesh_points(0, "s", points).expect("bend");
    let old = mesh_grid_of(&doc, "s");
    doc.set_surface_mesh_size(0, "s", 5, 4).expect("resample");
    let grid = mesh_grid_of(&doc, "s");
    assert_eq!((grid.cols, grid.rows, grid.points_px.len(), grid.interior), (5, 4, 20, false));
    assert_eq!([grid.points_px[0], grid.points_px[4], grid.points_px[15], grid.points_px[19]], [old.points_px[0], old.points_px[2], old.points_px[6], old.points_px[8]], "the corners stay");
    assert!(close(grid.points_px[2], [100.0, -30.0], 1e-3), "the top middle is resampled on the old curve");

    let version = doc.version();
    assert!(matches!(doc.set_surface_mesh_size(0, "s", 10, 3), Err(SurfaceEditError::Mapping(MappingError::LatticeSize))));
    assert!(matches!(doc.set_surface_mesh_size(0, "s", 1, 3), Err(SurfaceEditError::Mapping(MappingError::LatticeSize))));
    assert!(matches!(doc.set_surface_mesh_points(0, "s", vec![[0.0, 0.0]; 4]), Err(SurfaceEditError::Mapping(MappingError::LatticeSize))));
    assert!(matches!(doc.set_surface_quad(0, "s", rect_quad(0.0, 0.0, 10.0, 10.0)), Err(SurfaceEditError::WrongMode { .. })));
    assert_eq!(doc.version(), version, "refusals change nothing");

    // Interior on keeps the derived interior; a free interior handle then stays where it is put;
    // interior off derives it again.
    doc.set_surface_mesh_interior(0, "s", true).expect("free interior");
    let free = mesh_grid_of(&doc, "s");
    assert!(free.interior);
    assert_eq!(free.points_px, grid.points_px);
    let mut moved = free.points_px.clone();
    moved[6] = [moved[6][0] + 15.0, moved[6][1] + 10.0];
    doc.set_surface_mesh_points(0, "s", moved.clone()).expect("move an interior handle");
    assert_eq!(mesh_grid_of(&doc, "s").points_px, moved);
    doc.set_surface_mesh_interior(0, "s", false).expect("derived interior");
    assert_eq!(mesh_grid_of(&doc, "s").points_px, grid.points_px, "re-derived from the same boundary");
    // A folding interior handle is refused.
    doc.set_surface_mesh_interior(0, "s", true).expect("free interior");
    let mut folding = grid.points_px.clone();
    folding[6] = [400.0, 60.0];
    let version = doc.version();
    assert!(matches!(doc.set_surface_mesh_points(0, "s", folding), Err(SurfaceEditError::Mapping(MappingError::Folded))));
    assert_eq!(doc.version(), version);

    // A perspective surface refuses the lattice writes.
    doc.add_surface(0, flat_surface("p", 300.0, 0.0, 50.0, 50.0)).expect("add");
    assert!(matches!(doc.set_surface_mesh_points(0, "p", Vec::new()), Err(SurfaceEditError::WrongMode { .. })));
    assert!(matches!(doc.set_surface_mesh_size(0, "p", 3, 3), Err(SurfaceEditError::WrongMode { .. })));
    assert!(matches!(doc.set_surface_mesh_interior(0, "p", true), Err(SurfaceEditError::WrongMode { .. })));
}

/// A rotated grid (the rotation handle's geometry) is an ordinary grid write in both modes.
#[test]
fn rotated_grids_are_accepted_in_both_modes() {
    let mut doc = doc_with_mesh_surface();
    let centre = [100.0, 100.0];
    let grid = SurfaceGrid::Mesh(mesh_grid_of(&doc, "s")).rotated_about(centre, 0.7);
    doc.set_surface_grid(0, "s", grid.clone()).expect("a rotated lattice");
    let stored = mesh_grid_of(&doc, "s");
    assert!(stored.points_px.iter().zip(grid.points().iter()).all(|(a, b)| close(*a, *b, 1e-3)));
    let r = node(&doc, "r");
    let expected = SurfaceGrid::Quad([[50.0, 50.0]; 4]).rotated_about(centre, 0.7);
    assert!(close([r.transform.cx, r.transform.cy], expected.points()[0], 1e-2), "the bound layer turns with the grid");

    doc.add_surface(0, flat_surface("p", 300.0, 0.0, 50.0, 50.0)).expect("add");
    let quarter = SurfaceGrid::Quad(rect_quad(300.0, 0.0, 50.0, 50.0)).rotated_about([325.0, 25.0], std::f32::consts::FRAC_PI_2);
    let SurfaceGrid::Quad(quad) = quarter else {
        panic!("a quad stays a quad");
    };
    doc.set_surface_quad(0, "p", quad).expect("a quarter-turned quad");
}

/// Every grid-mode edit is ONE undo step restoring the mapping and the bound layer together, and
/// its redo re-applies both.
#[test]
fn every_mesh_edit_undoes_and_redoes_mapping_and_bindings() {
    type Edit = fn(&mut LayerDoc) -> Result<LayerEditOp, SurfaceEditError>;
    let edits: [(&str, Edit); 6] = [
        ("points", |doc| {
            let mut points = uniform_lattice(3, 3, 0.0, 0.0, 200.0, 200.0);
            points[1] = [100.0, -30.0];
            doc.set_surface_mesh_points(0, "s", points)
        }),
        ("size", |doc| doc.set_surface_mesh_size(0, "s", 4, 5)),
        ("interior", |doc| doc.set_surface_mesh_interior(0, "s", true)),
        ("rotate", |doc| {
            let grid = node(doc, "s").surface_body().and_then(super::SurfaceBody::shape).map(|s| s.grid).expect("active");
            doc.set_surface_grid(0, "s", grid.rotated_about([100.0, 100.0], 0.3))
        }),
        ("to perspective", |doc| doc.set_surface_mode(0, "s", SurfaceMode::Perspective)),
        ("source", |doc| doc.set_surface_source(0, "s", &source::SourceShape::polygon(source::rectangle(300.0, 200.0)))),
    ];
    for (name, edit) in edits {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut doc = doc_with_mesh_surface();
        let state = |doc: &LayerDoc| {
            let r = doc.node_geometry(0, "r").map(|g| ([g.transform.cx, g.transform.cy, g.transform.rotation, g.transform.scale], g.deform.map(|d| (d.cols, d.rows, d.points_px)), g.surface_binding));
            (node(doc, "s").surface_body().map(|b| (b.mapping.clone(), b.outline_px.clone())), r)
        };
        let before = state(&doc);
        let op = edit(&mut doc).unwrap_or_else(|err| panic!("{name}: {err}"));
        doc.record_edit(op);
        let after = state(&doc);
        assert_ne!(before, after, "{name}: the edit changed something");
        doc.undo(dir.path(), None).expect("undo").expect("a step");
        assert_eq!(state(&doc), before, "{name}: undo restores mapping, outline and the bound layer");
        doc.redo(dir.path(), None).expect("redo").expect("a step");
        assert_eq!(state(&doc), after, "{name}: redo re-applies them");
        // The mode switch itself is one step too.
        doc.undo(dir.path(), None).expect("undo").expect("a step");
        doc.undo(dir.path(), None).expect("undo").expect("the mode switch");
        assert!(matches!(node(&doc, "s").surface_body().map(|b| &b.mapping), Some(SurfaceMappingRec::Homography(_))), "{name}: back to the perspective");
    }
}

// ---- contour grid («Сетка по контуру») ----

/// The contour grid of surface `uid` (panics outside the contour mode: a test helper).
fn contour_grid_of(doc: &LayerDoc, uid: &str) -> ContourGrid {
    match node(doc, uid).surface_body().and_then(super::SurfaceBody::shape).map(|s| s.grid) {
        Some(SurfaceGrid::Contour(grid)) => grid,
        other => panic!("not a contour-mode surface: {other:?}"),
    }
}

fn active_mapping_of(doc: &LayerDoc, uid: &str) -> SurfaceMapping {
    node(doc, uid).surface_body().and_then(super::SurfaceBody::active_mapping).expect("an active surface")
}

/// The contour-mode doc fixture: raster `r` bound at (50, 50) to the flat 200 × 200 rectangle
/// surface `s` switched to the contour mode (recorded): 8 boundary handles (per side 1), no rings.
fn doc_with_contour_surface() -> LayerDoc {
    let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, flat_surface("s", 0.0, 0.0, 200.0, 200.0)).expect("add");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
    let op = doc.set_surface_mode(0, "s", SurfaceMode::Contour).expect("to the contour mode");
    doc.record_edit(op);
    doc
}

/// The fixture's boundary handles with the top-middle one raised to (100, -30).
fn bent_contour_points(doc: &LayerDoc) -> Vec<[f32; 2]> {
    let mut points = contour_grid_of(doc, "s").points_px;
    points[1] = [100.0, -30.0];
    points
}

#[test]
fn switching_into_and_out_of_the_contour_mode_keeps_the_bend() {
    let doc = doc_with_contour_surface();
    let grid = contour_grid_of(&doc, "s");
    assert_eq!((grid.density, grid.rings), (ContourDensity::PerSide(super::DEFAULT_CONTOUR_PER_SIDE), super::DEFAULT_CONTOUR_RINGS));
    let expected = [[0.0, 0.0], [100.0, 0.0], [200.0, 0.0], [200.0, 100.0], [200.0, 200.0], [100.0, 200.0], [0.0, 200.0], [0.0, 100.0]];
    assert!(grid.points_px.iter().zip(expected.iter()).all(|(a, b)| close(*a, *b, 1e-3)), "the flat homography sampled on the contour: {:?}", grid.points_px);
    assert_eq!(grid.side_starts(), vec![0, 2, 4, 6]);
    let r = node(&doc, "r");
    assert!(r.surface_binding.is_some() && close([r.transform.cx, r.transform.cy], [50.0, 50.0], 1e-2), "the layer stays bound and in place");

    // A bent mesh switched to the contour keeps its bend at the handles.
    let mut doc = doc_with_mesh_surface();
    let mut lattice = uniform_lattice(3, 3, 0.0, 0.0, 200.0, 200.0);
    lattice[1] = [100.0, -30.0];
    doc.set_surface_mesh_points(0, "s", lattice).expect("bend the mesh");
    doc.set_surface_mode(0, "s", SurfaceMode::Contour).expect("mesh -> contour");
    assert!(close(contour_grid_of(&doc, "s").points_px[1], [100.0, -30.0], 1e-3), "the bend is sampled");

    // Contour -> mesh samples the contour mapping at the 3 × 3 lattice; contour -> perspective takes
    // the images of the box corners.
    doc.set_surface_mode(0, "s", SurfaceMode::Mesh).expect("contour -> mesh");
    let mesh = mesh_grid_of(&doc, "s");
    assert!(close(mesh.points_px[1], [100.0, -30.0], 1e-3) && close(mesh.points_px[8], [200.0, 200.0], 1e-3), "{:?}", mesh.points_px);
    doc.set_surface_mode(0, "s", SurfaceMode::Contour).expect("mesh -> contour");
    doc.set_surface_mode(0, "s", SurfaceMode::Perspective).expect("contour -> perspective");
    let shape = node(&doc, "s").surface_body().and_then(super::SurfaceBody::shape).expect("active");
    let SurfaceGrid::Quad(quad) = shape.grid else { panic!("a quad") };
    assert!(quad.iter().zip(rect_quad(0.0, 0.0, 200.0, 200.0).iter()).all(|(a, b)| close(*a, *b, 1e-3)), "{quad:?}");

    // A triangle's box corners lie outside its contour: contour -> mesh extrapolates them.
    let mut doc = doc_with(Vec::new());
    doc.add_surface(0, SurfaceSpec { source: source::SourceShape::polygon(source::triangle(200.0, 100.0)), ..flat_surface("t", 0.0, 0.0, 200.0, 100.0) }).expect("add");
    doc.set_surface_mode(0, "t", SurfaceMode::Contour).expect("triangle -> contour");
    assert_eq!(contour_grid_of(&doc, "t").points_px.len(), 6);
    doc.set_surface_mode(0, "t", SurfaceMode::Mesh).expect("contour -> mesh beyond the triangle");
    assert!(close(mesh_grid_of(&doc, "t").points_px[0], [0.0, 0.0], 1e-2), "the flat map extrapolates exactly");
}

#[test]
fn contour_writes_rematerialize_and_refuse_bad_grids() {
    let mut doc = doc_with_contour_surface();
    let before = doc.node_geometry(0, "r").expect("r");
    let op = doc.set_surface_contour_points(0, "s", bent_contour_points(&doc)).expect("bend the top");
    assert!(matches!(op, LayerEditOp::SurfaceGeometry { .. }));
    let mapping = active_mapping_of(&doc, "s");
    assert!(!mapping.keeps_lines_straight());
    assert!(close(mapping.forward([100.0, 0.0]).expect("inside"), [100.0, -30.0], 1e-3), "exact at the handle");
    let r = node(&doc, "r");
    let binding = r.surface_binding.clone().expect("still bound");
    assert!(close([r.transform.cx, r.transform.cy], mapping.forward([binding.u, binding.v]).expect("inside"), 1e-3), "follows the contour grid");
    assert_ne!(r.deform.as_ref().map(|d| d.points_px.clone()), before.deform.map(|d| d.points_px), "re-materialized");
    // The derived outline follows the curved top through the raised handle.
    let outline = &node(&doc, "s").surface_body().expect("a surface").outline_px;
    assert!(outline.len() > 8 && outline.iter().any(|p| close(*p, [100.0, -30.0], 1e-2)), "densified outline: {}", outline.len());

    let version = doc.version();
    let mut folding = bent_contour_points(&doc);
    folding[1] = [100.0, 320.0];
    assert!(matches!(doc.set_surface_contour_points(0, "s", folding), Err(SurfaceEditError::Mapping(MappingError::Folded))));
    assert!(matches!(doc.set_surface_contour_points(0, "s", vec![[0.0, 0.0]; 3]), Err(SurfaceEditError::Mapping(MappingError::LatticeSize))));
    assert!(matches!(doc.set_surface_quad(0, "s", rect_quad(0.0, 0.0, 10.0, 10.0)), Err(SurfaceEditError::WrongMode { .. })));
    assert!(matches!(doc.set_surface_mesh_points(0, "s", Vec::new()), Err(SurfaceEditError::WrongMode { .. })));
    assert!(matches!(doc.set_surface_mesh_size(0, "s", 3, 3), Err(SurfaceEditError::WrongMode { .. })));
    assert!(matches!(doc.set_surface_mesh_interior(0, "s", true), Err(SurfaceEditError::WrongMode { .. })));
    assert_eq!(doc.version(), version, "refusals change nothing");

    doc.add_surface(0, flat_surface("p", 300.0, 0.0, 50.0, 50.0)).expect("add");
    assert!(matches!(doc.set_surface_contour_points(0, "p", Vec::new()), Err(SurfaceEditError::WrongMode { .. })));
    assert!(matches!(doc.set_surface_contour_counts(0, "p", 1, 0), Err(SurfaceEditError::WrongMode { .. })));
}

#[test]
fn contour_counts_resample_the_current_mapping() {
    let mut doc = doc_with_contour_surface();
    doc.set_surface_contour_points(0, "s", bent_contour_points(&doc)).expect("bend");
    doc.set_surface_contour_counts(0, "s", 3, 1).expect("three per side, one ring");
    let grid = contour_grid_of(&doc, "s");
    assert_eq!((grid.density, grid.rings, grid.ring_len(), grid.points_px.len()), (ContourDensity::PerSide(3), 1, 16, 33));
    assert!(close(grid.points_px[2], [100.0, -30.0], 1e-3), "the handle at the old handle's flat position keeps its page point");
    assert_eq!(grid.handle(16), Some(ContourHandle::Inner { ring: 1, index: 0 }));
    assert_eq!(grid.handle(32), Some(ContourHandle::Centre));
    // The centre handle is free: moving it bends the interior only.
    let mut points = grid.points_px.clone();
    points[32] = [points[32][0] + 10.0, points[32][1] - 5.0];
    doc.set_surface_contour_points(0, "s", points.clone()).expect("move the centre");
    let mapping = active_mapping_of(&doc, "s");
    let centre = grid.layout([200.0, 200.0]).centre();
    assert!(close(mapping.forward(centre).expect("inside"), points[32], 1e-3));

    let version = doc.version();
    assert!(matches!(doc.set_surface_contour_counts(0, "s", 9, 0), Err(SurfaceEditError::Mapping(MappingError::LatticeSize))));
    assert!(matches!(doc.set_surface_contour_counts(0, "s", 1, 4), Err(SurfaceEditError::Mapping(MappingError::LatticeSize))));
    assert_eq!(doc.version(), version);
}

#[test]
fn contour_source_edits_reset_the_bend_unless_only_the_box_scales() {
    let mut doc = doc_with_contour_surface();
    doc.set_surface_contour_points(0, "s", bent_contour_points(&doc)).expect("bend");
    let bent = contour_grid_of(&doc, "s");

    // A pure box scale keeps the normalized layout and the page handles.
    doc.set_surface_source(0, "s", &source::SourceShape::polygon(source::rectangle(300.0, 200.0))).expect("scale the box");
    let scaled = contour_grid_of(&doc, "s");
    assert_eq!(scaled, bent, "the grid is kept");
    assert_eq!(active_mapping_of(&doc, "s").uv_size(), [300.0, 200.0]);

    // Another shape rebuilds the layout and resets the bend to the straight image of the box.
    doc.set_surface_source(0, "s", &source::SourceShape::polygon(source::triangle(300.0, 200.0))).expect("a triangle");
    let reset = contour_grid_of(&doc, "s");
    assert_eq!((reset.density, reset.ring_len()), (ContourDensity::PerSide(1), 6));
    let expected = [[100.0, 0.0], [150.0, 100.0], [200.0, 200.0], [100.0, 200.0], [0.0, 200.0], [50.0, 100.0]];
    assert!(reset.points_px.iter().zip(expected.iter()).all(|(a, b)| close(*a, *b, 1e-2)), "{:?}", reset.points_px);
    assert!(node(&doc, "r").surface_binding.is_some(), "the layer stays bound");

    // A smooth source takes the smooth density; a source that is not star-shaped is refused.
    doc.set_surface_source(0, "s", &source::SourceShape::smooth(source::smooth_ellipse(200.0, 120.0, 6, 0.0))).expect("an ellipse");
    assert_eq!(contour_grid_of(&doc, "s").density, ContourDensity::Count(super::DEFAULT_CONTOUR_COUNT));
    let version = doc.version();
    let comb = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 90.0], [20.0, 90.0], [20.0, 0.0], [30.0, 0.0], [30.0, 90.0], [40.0, 90.0], [40.0, 0.0], [50.0, 0.0], [50.0, 100.0], [0.0, 100.0]];
    assert!(matches!(doc.set_surface_source(0, "s", &source::SourceShape::polygon(comb.clone())), Err(SurfaceEditError::Mapping(MappingError::NotStarShaped))));
    assert_eq!(doc.version(), version);
    // ... and cannot enter the contour mode either.
    doc.add_surface(0, SurfaceSpec { source: source::SourceShape::polygon(comb), ..flat_surface("c", 400.0, 0.0, 50.0, 100.0) }).expect("a comb in perspective");
    assert!(matches!(doc.set_surface_mode(0, "c", SurfaceMode::Contour), Err(SurfaceEditError::Mapping(MappingError::NotStarShaped))));
}

#[test]
fn contour_records_round_trip_and_older_kinds_keep_their_bytes() {
    let rec = SurfaceMappingRec::Contour(ContourRec {
        per_side: Some(0),
        count: None,
        rings: 0,
        flat_uv: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
        centre_uv: [0.5, 0.5],
        points_px: vec![[0.0, 0.0], [10.0, 0.0], [10.0, 5.0], [0.0, 5.0]],
        uv_size: [10.0, 5.0],
    });
    let json = serde_json::to_string(&rec).expect("serialize");
    assert_eq!(json, r#"{"kind":"contour","per_side":0,"rings":0,"flat_uv":[[0.0,0.0],[1.0,0.0],[1.0,1.0],[0.0,1.0]],"centre_uv":[0.5,0.5],"points_px":[[0.0,0.0],[10.0,0.0],[10.0,5.0],[0.0,5.0]],"uv_size":[10.0,5.0]}"#);
    assert_eq!(serde_json::from_str::<SurfaceMappingRec>(&json).expect("parse"), rec);
    assert!(SurfaceMapping::from_rec(&rec).is_ok());
    let broken = serde_json::json!({"kind": "contour", "rings": "none"});
    assert_eq!(serde_json::from_value::<SurfaceMappingRec>(broken.clone()).expect("parse"), SurfaceMappingRec::Unknown(broken));
    // Both densities named: parses, but is no usable grid (the surface reads inert).
    let SurfaceMappingRec::Contour(mut both) = rec.clone() else { panic!("a contour record") };
    both.count = Some(8);
    assert_eq!(SurfaceMapping::from_rec(&SurfaceMappingRec::Contour(both)), Err(MappingError::LatticeSize));
    // The older kinds keep their exact bytes.
    assert_eq!(serde_json::to_string(&homography_rec(rect_quad(0.0, 0.0, 10.0, 5.0), [10.0, 5.0])).expect("serialize"), r#"{"kind":"homography","quad_px":[[0.0,0.0],[10.0,0.0],[10.0,5.0],[0.0,5.0]],"uv_size":[10.0,5.0]}"#);

    // A stored contour body reads back active and unchanged.
    let doc = {
        let mut doc = doc_with_contour_surface();
        doc.set_surface_contour_points(0, "s", bent_contour_points(&doc)).expect("bend");
        doc
    };
    let body = node(&doc, "s").surface_body().expect("a surface").clone();
    let read = source::body_from_record(body.outline_px.clone(), body.mapping.clone(), body.source.clone(), SurfaceTransformKind::Raster);
    assert!(read.inert.is_none() && read.uv_rescale.is_none(), "{:?}", read.inert);
    assert_eq!(read.body, body);
}

/// Every contour-mode edit is ONE undo step restoring the mapping and the bound layer together, and
/// its redo re-applies both.
#[test]
fn every_contour_edit_undoes_and_redoes_mapping_and_bindings() {
    type Edit = fn(&mut LayerDoc) -> Result<LayerEditOp, SurfaceEditError>;
    let edits: [(&str, Edit); 8] = [
        ("points", |doc| doc.set_surface_contour_points(0, "s", bent_contour_points(doc))),
        ("counts", |doc| doc.set_surface_contour_counts(0, "s", 2, 2)),
        ("rotate", |doc| doc.set_surface_grid(0, "s", SurfaceGrid::Contour(contour_grid_of(doc, "s")).rotated_about([100.0, 100.0], 0.3))),
        ("to mesh", |doc| doc.set_surface_mode(0, "s", SurfaceMode::Mesh)),
        ("to perspective", |doc| doc.set_surface_mode(0, "s", SurfaceMode::Perspective)),
        ("source reset", |doc| doc.set_surface_source(0, "s", &source::SourceShape::polygon(source::triangle(200.0, 200.0)))),
        ("source scale", |doc| doc.set_surface_source(0, "s", &source::SourceShape::polygon(source::rectangle(300.0, 200.0)))),
        ("ellipse", |doc| doc.set_surface_source(0, "s", &source::SourceShape::smooth(source::smooth_ellipse(200.0, 200.0, 4, 0.0)))),
    ];
    for (name, edit) in edits {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut doc = doc_with_contour_surface();
        let state = |doc: &LayerDoc| {
            let r = doc.node_geometry(0, "r").map(|g| ([g.transform.cx, g.transform.cy, g.transform.rotation, g.transform.scale], g.deform.map(|d| (d.cols, d.rows, d.points_px)), g.surface_binding));
            (node(doc, "s").surface_body().map(|b| (b.mapping.clone(), b.outline_px.clone(), b.source.clone())), r)
        };
        let before = state(&doc);
        let op = edit(&mut doc).unwrap_or_else(|err| panic!("{name}: {err}"));
        doc.record_edit(op);
        let after = state(&doc);
        assert_ne!(before, after, "{name}: the edit changed something");
        doc.undo(dir.path(), None).expect("undo").expect("a step");
        assert_eq!(state(&doc), before, "{name}: undo restores mapping, outline and the bound layer");
        doc.redo(dir.path(), None).expect("redo").expect("a step");
        assert_eq!(state(&doc), after, "{name}: redo re-applies them");
        doc.undo(dir.path(), None).expect("undo").expect("a step");
        doc.undo(dir.path(), None).expect("undo").expect("the mode switch");
        assert!(matches!(node(&doc, "s").surface_body().map(|b| &b.mapping), Some(SurfaceMappingRec::Homography(_))), "{name}: back to the perspective");
    }
}

// ---- overlap and save (audit regression coverage) ----

/// A node's geometry as one comparable value: transform, mesh and binding.
type GeometryKey = ([f32; 4], Option<(usize, usize, Vec<[f32; 2]>)>, Option<SurfaceBindingRec>);

fn geometry_key(doc: &LayerDoc, uid: &str) -> GeometryKey {
    let g = doc.node_geometry(0, uid).expect("node on page 0");
    ([g.transform.cx, g.transform.cy, g.transform.rotation, g.transform.scale], g.deform.map(|d| (d.cols, d.rows, d.points_px)), g.surface_binding)
}

/// An effects change that grows a BOUND raster re-materializes its mesh (`set_effects`), and the
/// effects save the tabs issue (`enqueue_raster_effects`) carries that geometry to disk: through the
/// background saver and through the synchronous fallback. A reload draws the grown `_fx` image
/// through a mesh of the grown size.
#[test]
fn an_effects_resize_of_a_bound_raster_reaches_disk() {
    for with_saver in [true, false] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let mut doc = doc_with(vec![raster_node("r", [4, 4], tf(900.0, 900.0))]);
        doc.add_surface(0, flat_surface("s", 0.0, 0.0, 200.0, 200.0)).expect("add");
        doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
        if let Some(r) = doc.node_mut(0, "r") {
            r.pixels_dirty = true;
        }
        doc.flush_page(0, dir, None).expect("flush");
        if with_saver {
            doc.enable_background_saver(None);
        }
        let effects = vec![serde_json::json!({"kind": "stroke", "width": 2})];
        let display = ColorImage::filled([8, 8], Color32::BLUE);
        doc.set_effects(0, "r", effects.clone(), display.clone());
        let grown = geometry_key(&doc, "r");
        let mesh = grown.1.clone().expect("materialized mesh");
        assert!(close(mesh.2[0], [46.0, 46.0], 1e-3), "the mesh spans the 8 px display: {:?}", mesh.2[0]);

        doc.enqueue_raster_effects(0, dir, None, "r", &effects, Some(&display)).expect("enqueue");
        if with_saver {
            assert!(doc.saver_handle().expect("saver").barrier_blocking().is_empty(), "no failed write");
            doc.shutdown_saver();
        }
        let reloaded = decode(dir);
        assert_eq!(node(&reloaded, "r").drawn_size(), Some([8, 8]), "saver={with_saver}");
        assert_eq!(geometry_key(&reloaded, "r"), grown, "saver={with_saver}: disk geometry is the re-materialized one");
    }
}

/// Two overlapping transformation layers (a flat one and a perspective one), a layer bound to each
/// (one warp-disabled), survive a page flush, a reload and the save-to-project merge unchanged.
#[test]
fn two_overlapping_surfaces_round_trip_with_both_bindings() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (unsaved, committed) = (tmp.path().join("unsaved"), tmp.path().join("committed"));
    std::fs::create_dir_all(&committed).expect("committed dir");
    let mut doc = doc_with(vec![raster_node("r", [10, 10], tf(900.0, 900.0)), text_node("t", [30, 10], tf(900.0, 900.0))]);
    // `a` covers (0, 0)-(250, 250); `b` (the perspective case at +100) overlaps its corner.
    doc.add_surface(0, flat_surface("a", 0.0, 0.0, 250.0, 250.0)).expect("add a");
    doc.add_surface(0, perspective_surface("b")).expect("add b");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind r");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(400.0, 220.0), deform: None }).expect("bind t");
    doc.set_layer_warp_disabled(0, "t", true).expect("flat t");
    assert_eq!(node(&doc, "r").surface_binding.as_ref().map(|b| b.surface_uid.clone()), Some("a".into()));
    assert_eq!(node(&doc, "t").surface_binding.as_ref().map(|b| b.surface_uid.clone()), Some("b".into()));
    if let Some(r) = doc.node_mut(0, "r") {
        r.pixels_dirty = true;
    }
    doc.flush_page(0, &unsaved, None).expect("flush");

    let check = |reloaded: &LayerDoc, tree: &str| {
        for uid in ["r", "t"] {
            assert_eq!(geometry_key(reloaded, uid), geometry_key(&doc, uid), "{tree}: {uid}");
        }
        for uid in ["a", "b"] {
            assert_eq!(node(reloaded, uid).surface_body(), node(&doc, uid).surface_body(), "{tree}: {uid}");
            assert_eq!(node(reloaded, uid).z, node(&doc, uid).z, "{tree}: {uid} z");
        }
    };
    check(&decode(&unsaved), "unsaved");
    // The merge moves manifest records only (the PNG moves belong to the project save), so the
    // committed side is compared at the record level: the staging page is taken as written.
    persist::merge_unsaved_layers_into_committed(&committed, &unsaved, &std::collections::HashSet::from([0])).expect("merge");
    let read = |dir: &Path| compat::read_manifest(&dir.join("layers.json")).expect("read").expect("present");
    let (staged, merged) = (read(&unsaved), read(&committed));
    let (staged, merged) = (staged.page(0).expect("staged page"), merged.page(0).expect("merged page"));
    assert_eq!(merged.surfaces, staged.surfaces, "both surfaces merged");
    for uid in ["r", "t"] {
        let rec = |page: &PageLayers| page.tree.iter().find(|r| r.uid == uid).map(|r| serde_json::to_value(r).expect("record json"));
        assert_eq!(rec(merged), rec(staged), "{uid} merged");
        assert!(rec(merged).is_some_and(|r| r["surface_binding"].is_object()), "{uid} still bound");
    }
}

/// Moving (reshaping) one surface over another's bound layer changes nothing of that layer, and
/// the undo puts the moved surface back.
#[test]
fn moving_one_surface_over_anothers_layers_changes_nothing_of_theirs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut doc = doc_with(vec![raster_node("r", [10, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, flat_surface("a", 0.0, 0.0, 200.0, 200.0)).expect("add a");
    doc.add_surface(0, flat_surface("b", 300.0, 0.0, 200.0, 200.0)).expect("add b");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(400.0, 100.0), deform: None }).expect("bind");
    let bound = geometry_key(&doc, "r");
    assert_eq!(bound.2.as_ref().map(|b| b.surface_uid.clone()), Some("b".into()));
    let a_before = node(&doc, "a").surface_body().cloned();

    let op = doc.set_surface_quad(0, "a", rect_quad(300.0, 0.0, 200.0, 200.0)).expect("move a over b");
    doc.record_edit(op);
    assert_eq!(geometry_key(&doc, "r"), bound, "b's layer is untouched");
    doc.undo(dir.path(), None).expect("undo").expect("a step");
    assert_eq!(node(&doc, "a").surface_body().cloned(), a_before, "a is back");
    assert_eq!(geometry_key(&doc, "r"), bound);
}

/// Removing one of two overlapping surfaces unbinds only its own layers (flat, no mesh); the other
/// surface's layer is untouched; the undo rebinds exactly. Every step survives a flush and reload.
#[test]
fn removing_one_of_two_overlapping_surfaces_leaves_the_other_and_undo_rebinds() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let mut doc = doc_with(vec![raster_node("ra", [10, 10], tf(900.0, 900.0)), raster_node("rb", [10, 10], tf(900.0, 900.0))]);
    doc.add_surface(0, flat_surface("a", 0.0, 0.0, 200.0, 200.0)).expect("add a");
    doc.add_surface(0, flat_surface("b", 100.0, 0.0, 200.0, 200.0)).expect("add b");
    doc.set_layer_placement(0, "ra", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind ra");
    doc.set_layer_placement(0, "rb", PlacementIntent::Affine { transform: tf(250.0, 50.0), deform: None }).expect("bind rb");
    for (uid, surface) in [("ra", "a"), ("rb", "b")] {
        assert_eq!(node(&doc, uid).surface_binding.as_ref().map(|b| b.surface_uid.clone()), Some(surface.into()));
        if let Some(n) = doc.node_mut(0, uid) {
            n.pixels_dirty = true;
        }
    }
    let (ra, rb) = (geometry_key(&doc, "ra"), geometry_key(&doc, "rb"));
    let persisted = |doc: &mut LayerDoc| {
        doc.flush_page(0, dir, None).expect("flush");
        let reloaded = decode(dir);
        for uid in ["ra", "rb"] {
            assert_eq!(geometry_key(&reloaded, uid), geometry_key(doc, uid), "{uid} on disk");
        }
    };

    let op = doc.remove_surface(0, "a").expect("remove a");
    doc.record_edit(op);
    let unbound = geometry_key(&doc, "ra");
    assert!(unbound.1.is_none() && unbound.2.is_none(), "a's layer is flat and unbound");
    assert_eq!(unbound.0, ra.0, "and keeps its placement");
    assert_eq!(geometry_key(&doc, "rb"), rb, "b's layer is untouched");
    persisted(&mut doc);

    doc.undo(dir, None).expect("undo").expect("a step");
    assert_eq!(geometry_key(&doc, "ra"), ra, "rebound exactly");
    assert_eq!(geometry_key(&doc, "rb"), rb);
    persisted(&mut doc);
}

/// A Z reorder keeps every binding as it is; the next placement then resolves by the new order.
#[test]
fn a_z_reorder_keeps_bindings_and_the_next_placement_follows_the_new_order() {
    let mut doc = doc_with(vec![raster_node("r", [10, 10], tf(1000.0, 1000.0))]);
    doc.add_surface(0, flat_surface("a", 0.0, 0.0, 100.0, 100.0)).expect("add a");
    doc.add_surface(0, flat_surface("b", 0.0, 0.0, 100.0, 100.0)).expect("add b");
    let order = |uids: [&str; 3]| uids.map(str::to_owned).to_vec();
    // a z0, r z1, b z2: a tie, resolved to the surface above.
    doc.set_z_order(0, &order(["a", "r", "b"]));
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
    let bound = geometry_key(&doc, "r");
    assert_eq!(bound.2.as_ref().map(|b| b.surface_uid.clone()), Some("b".into()));

    // b z0, a z1, r z2: the reorder alone rebinds nothing.
    doc.set_z_order(0, &order(["b", "a", "r"]));
    assert_eq!(geometry_key(&doc, "r"), bound, "a reorder keeps the binding");
    // A one-pixel nudge resolves again: a is now the nearest in Z.
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(51.0, 50.0), deform: None }).expect("nudge");
    assert_eq!(node(&doc, "r").surface_binding.as_ref().map(|b| b.surface_uid.clone()), Some("a".into()));
}

// ---- the binding rule probes the VISIBLE footprint ----

/// A surface over the page rect `(x, y, w, h)` whose square source has side `source_side`: one flat
/// unit is `w / source_side` page px (a bigger source shows bound layers smaller).
fn sized_source_surface(uid: &str, x: f32, y: f32, w: f32, h: f32, source_side: f32) -> SurfaceSpec {
    SurfaceSpec {
        uid: uid.into(),
        name: uid.into(),
        quad_px: rect_quad(x, y, w, h),
        source: source::SourceShape::polygon(source::rectangle(source_side, source_side)),
        display_px: None,
        transform_kind: SurfaceTransformKind::Raster,
    }
}

fn bound_to(doc: &LayerDoc, uid: &str) -> Option<String> {
    node(doc, uid).surface_binding.as_ref().map(|b| b.surface_uid.clone())
}

/// Source BIGGER than the grid (400 flat units over 100 px): a 200 px text bound to `a` shows 50 px
/// wide. A nudge does not bind it to `b` (above, so it would win a tie), which only its plain
/// 200 px footprint would reach; dragged visibly off `a` it unbinds instead of staying bound and
/// being clipped away.
#[test]
fn the_binding_probe_follows_the_visible_footprint_on_a_bigger_source() {
    let mut doc = doc_with(vec![text_node("t", [200, 200], tf(1000.0, 1000.0))]);
    doc.add_surface(0, sized_source_surface("a", 0.0, 0.0, 100.0, 100.0, 400.0)).expect("add a");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
    assert_eq!(bound_to(&doc, "t").as_deref(), Some("a"));
    // A flat-space edit sets the flat scale to 1: 200 flat units, seen 50 px wide.
    doc.set_layer_placement(0, "t", PlacementIntent::Uv { u: 200.0, v: 200.0, rotation: 0.0, scale: 1.0 }).expect("flat scale 1");
    let mesh = node(&doc, "t").deform.clone().expect("warped");
    assert!(close(mesh.points_px[0], [25.0, 25.0], 1e-3), "seen 50 px wide: {:?}", mesh.points_px[0]);

    doc.add_surface(0, flat_surface("b", 110.0, 0.0, 90.0, 100.0)).expect("add b");
    doc.set_z_order(0, &["a", "t", "b"].map(str::to_owned));
    doc.set_layer_placement(0, "t", PlacementIntent::Uv { u: 204.0, v: 200.0, rotation: 0.0, scale: 1.0 }).expect("nudge");
    assert_eq!(bound_to(&doc, "t").as_deref(), Some("a"), "b is not visibly touched");

    doc.set_layer_placement(0, "t", PlacementIntent::Uv { u: 200.0, v: 600.0, rotation: 0.0, scale: 1.0 }).expect("drag off");
    let t = node(&doc, "t");
    assert!(t.surface_binding.is_none() && t.deform.is_none(), "visibly off every surface: unbound and flat");
}

/// Source SMALLER than the grid (50 flat units over 100 px): a 20 px raster bound to `a` shows 40 px
/// wide. Visibly still touching `a`, it stays bound although its plain footprint left the outline;
/// visibly touching `b` (above), it rebinds there; visibly off every surface, it unbinds.
#[test]
fn the_binding_probe_follows_the_visible_footprint_on_a_smaller_source() {
    let mut doc = doc_with(vec![raster_node("r", [20, 20], tf(1000.0, 1000.0))]);
    doc.add_surface(0, sized_source_surface("a", 0.0, 0.0, 100.0, 100.0, 50.0)).expect("add a");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
    assert_eq!(bound_to(&doc, "r").as_deref(), Some("a"));

    // Centre at page y 116: seen over y 96..136 (touches a), plain 106..126 (misses it).
    doc.set_layer_placement(0, "r", PlacementIntent::Uv { u: 25.0, v: 58.0, rotation: 0.0, scale: 1.0 }).expect("near the edge");
    assert_eq!(bound_to(&doc, "r").as_deref(), Some("a"), "still visibly on a");
    assert!(node(&doc, "r").deform.is_some());

    // `b` above the layer over y 110..200: at page y 96 the layer is seen over 76..116 (touches b),
    // plain 86..106 (misses it).
    doc.add_surface(0, flat_surface("b", 0.0, 110.0, 100.0, 90.0)).expect("add b");
    doc.set_z_order(0, &["a", "r", "b"].map(str::to_owned));
    doc.set_layer_placement(0, "r", PlacementIntent::Uv { u: 25.0, v: 48.0, rotation: 0.0, scale: 1.0 }).expect("towards b");
    assert_eq!(bound_to(&doc, "r").as_deref(), Some("b"), "visibly touches b, which wins the tie");

    let mut doc = doc_with(vec![raster_node("r", [20, 20], tf(1000.0, 1000.0))]);
    doc.add_surface(0, sized_source_surface("a", 0.0, 0.0, 100.0, 100.0, 50.0)).expect("add a");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
    doc.set_layer_placement(0, "r", PlacementIntent::Uv { u: 25.0, v: 80.0, rotation: 0.0, scale: 1.0 }).expect("drag off");
    let r = node(&doc, "r");
    assert!(r.surface_binding.is_none() && r.deform.is_none(), "visibly off: unbound and flat");
}

/// A warp-disabled bound layer is seen flat, so its plain footprint is what the rule probes.
#[test]
fn a_warp_disabled_layer_is_probed_by_its_plain_footprint() {
    let mut doc = doc_with(vec![text_node("t", [200, 200], tf(1000.0, 1000.0))]);
    doc.add_surface(0, sized_source_surface("a", 0.0, 0.0, 100.0, 100.0, 400.0)).expect("add a");
    doc.set_layer_placement(0, "t", PlacementIntent::Affine { transform: tf(50.0, 50.0), deform: None }).expect("bind");
    doc.set_layer_warp_disabled(0, "t", true).expect("flat");
    // Centre at page y 150: the flat 200 px layer still covers y 50..250, so it stays on a.
    doc.set_layer_placement(0, "t", PlacementIntent::Uv { u: 200.0, v: 600.0, rotation: 0.0, scale: 1.0 }).expect("move");
    assert_eq!(bound_to(&doc, "t").as_deref(), Some("a"));
    assert!(node(&doc, "t").deform.is_none());
}

// ---- the dangling-binding and inert-surface rules ----

/// One rule on every path: a binding whose surface is GONE leaves the layer unbound and flat at its
/// place (no materialized mesh) on load, on the re-add of a deleted layer (undo) and on the removal
/// of its surface; all three yield the same geometry.
#[test]
fn a_dangling_binding_is_flat_and_unbound_on_every_path() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    let bound_doc = || {
        let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(900.0, 900.0))]);
        doc.add_surface(0, perspective_surface("s")).expect("add");
        doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(400.0, 220.0), deform: None }).expect("bind");
        doc
    };
    let mut doc = bound_doc();
    let bound = geometry_key(&doc, "r");
    assert!(bound.1.is_some() && bound.2.is_some());
    let expected: GeometryKey = (bound.0, None, None);
    if let Some(r) = doc.node_mut(0, "r") {
        r.pixels_dirty = true;
    }
    doc.flush_page(0, dir, None).expect("flush");

    // Load: the stored record (binding + materialized mesh) names a surface the page no longer has.
    let mut manifest: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("layers.json")).expect("read")).expect("json");
    manifest["pages"][0].as_object_mut().expect("page").remove("surfaces");
    assert!(manifest["pages"][0]["tree"][0]["deform"].is_object(), "the fixture stores the mesh");
    write_fixture_manifest(dir, &manifest);
    assert_eq!(geometry_key(&decode(dir), "r"), expected, "load");

    // Removal of the surface.
    let mut removed = bound_doc();
    removed.remove_surface(0, "s").expect("remove");
    assert_eq!(geometry_key(&removed, "r"), expected, "removal");

    // Re-add (undo of a delete) after the surface left.
    let snapshot = doc.node_snapshot(0, "r").expect("r");
    assert!(doc.remove_node(0, "r"));
    doc.record_edit(LayerEditOp::node_lifecycle(0, snapshot, crate::layer_model::history::LifecycleDir::Removed));
    assert!(doc.remove_node(0, "s"));
    doc.undo(tmp.path(), None).expect("undo").expect("a step");
    assert_eq!(geometry_key(&doc, "r"), expected, "re-add");
}

/// The edge record of the inert rule: a valid outline and a valid grid but a SELF-INTERSECTING
/// source. The doc reads it inert (binds nothing, its binding reads as unbound, the materialized
/// mesh is kept), and every save writes the disk binding back verbatim.
#[test]
fn a_binding_to_a_surface_with_an_unusable_source_is_kept_verbatim() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path();
    persist::add_page_raster(
        dir,
        None,
        &persist::PageRasterSpec { page_idx: 0, uid: "a", name: "a", visible: true, opacity: 1.0, transform: tf(50.0, 50.0), image: &ColorImage::filled([4, 4], Color32::RED) },
    )
    .expect("seed raster");
    let binding = serde_json::json!({"surface_uid": "bow", "u": 50.0, "v": 50.0, "rotation": 0.0, "scale": 1.0, "warp_disabled": false});
    let mut rec = raster_rec_json("a", Some(binding.clone()));
    rec["deform"] = serde_json::json!({"cols": 2, "rows": 2, "points_px": [[48.0, 48.0], [52.0, 48.0], [48.0, 52.0], [52.0, 52.0]]});
    let square = serde_json::json!([[0.0, 0.0], [100.0, 0.0], [100.0, 100.0], [0.0, 100.0]]);
    write_fixture_manifest(
        dir,
        &serde_json::json!({
            "schema_version": 5,
            "pages": [{
                "img_idx": 0,
                "tree": [rec],
                "surfaces": [{ "uid": "bow", "name": "B", "z": 1, "visible": true, "outline_px": square.clone(),
                               "mapping": { "kind": "homography", "quad_px": square, "uv_size": [100.0, 100.0] },
                               "source": { "points": [[0.0, 0.0], [100.0, 100.0], [100.0, 0.0], [0.0, 100.0]], "display_px": [0.0, 0.0] },
                               "transform_kind": "raster" }]
            }]
        }),
    );
    let mut doc = decode(dir);
    let surface = node(&doc, "bow").surface_body().expect("a surface node");
    assert!(surface.inert_reason().is_some() && surface.active_mapping().is_none(), "one inert verdict");
    let a = node(&doc, "a");
    assert!(a.surface_binding.is_none(), "an inert surface binds nothing");
    assert!(a.deform.is_some(), "the materialized geometry is kept");
    let disk_binding = |dir: &Path| {
        let manifest = compat::read_manifest(&dir.join("layers.json")).expect("read").expect("present");
        let rec = manifest.page(0).and_then(|p| p.tree.iter().find(|r| r.uid == "a")).map(|r| serde_json::to_value(&r.surface_binding).expect("json"));
        rec.expect("a")
    };

    doc.flush_page(0, dir, None).expect("flush");
    assert_eq!(disk_binding(dir), binding, "sync flush keeps it");
    doc.enable_background_saver(None);
    doc.set_transform(0, "a", tf(60.0, 60.0));
    doc.enqueue_page_save(0, dir, None).expect("enqueue");
    assert!(doc.saver_handle().expect("saver").barrier_blocking().is_empty(), "no failed write");
    doc.shutdown_saver();
    assert_eq!(disk_binding(dir), binding, "the queued page save keeps it");
}

// ---- bind / unbind keep what the layer shows ----

/// A surface over the square of side `side` centred on `centre`, turned by `angle` radians, with a
/// square source of side `source_side` (one flat unit = `side / source_side` px, local rotation
/// `angle`).
fn turned_surface(uid: &str, centre: [f32; 2], side: f32, angle: f32, source_side: f32) -> SurfaceSpec {
    let (sin, cos) = angle.sin_cos();
    let h = side * 0.5;
    let corner = |dx: f32, dy: f32| [centre[0] + dx * cos - dy * sin, centre[1] + dx * sin + dy * cos];
    SurfaceSpec {
        uid: uid.into(),
        name: uid.into(),
        quad_px: [corner(-h, -h), corner(h, -h), corner(h, h), corner(-h, h)],
        source: source::SourceShape::polygon(source::rectangle(source_side, source_side)),
        display_px: None,
        transform_kind: SurfaceTransformKind::Raster,
    }
}

/// The visible width of a bound layer: the distance between its mesh's first and last top-row
/// points (exact for an affine surface).
fn mesh_top_width(doc: &LayerDoc, uid: &str) -> f32 {
    let mesh = node(doc, uid).deform.clone().expect("warped");
    let (a, b) = (mesh.points_px[0], mesh.points_px[mesh.cols - 1]);
    (b[0] - a[0]).hypot(b[1] - a[1])
}

/// Binding an unbound layer keeps its visible size and rotation (the flat values absorb the
/// surface's local scale and turn), and unbinding it (dragged off) restores the page placement it
/// showed — a round trip within float tolerance, for a source bigger and smaller than the grid and
/// on a turned grid.
#[test]
fn bind_and_unbind_keep_the_visible_size_and_rotation() {
    let cases: [(&str, f32, f32); 4] = [("bigger source", 0.0, 400.0), ("smaller source", 0.0, 50.0), ("turned grid", 0.5, 100.0), ("turned, smaller", -0.7, 25.0)];
    for (name, angle, source_side) in cases {
        let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(1000.0, 1000.0))]);
        doc.add_surface(0, turned_surface("a", [200.0, 200.0], 100.0, angle, source_side)).expect("add");
        let page = TransformRec { cx: 205.0, cy: 195.0, rotation: 0.2, scale: 1.5 };
        doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: page, deform: None }).expect("bind");
        let binding = node(&doc, "r").surface_binding.clone().unwrap_or_else(|| panic!("{name}: bound"));
        let local = 100.0 / source_side;
        assert!((binding.scale * local - 1.5).abs() < 1e-3, "{name}: flat scale {} x local {local}", binding.scale);
        assert!((binding.rotation + angle - 0.2).abs() < 1e-4, "{name}: flat rotation {}", binding.rotation);
        assert!((mesh_top_width(&doc, "r") - 30.0).abs() < 1e-2, "{name}: seen 30 px wide, got {}", mesh_top_width(&doc, "r"));

        // Dragged far off the surface in flat space: unbound at what it showed there.
        let far = PlacementIntent::Uv { u: binding.u + 10.0 * source_side, v: binding.v, rotation: binding.rotation, scale: binding.scale };
        doc.set_layer_placement(0, "r", far).expect("drag off");
        let r = node(&doc, "r");
        assert!(r.surface_binding.is_none() && r.deform.is_none(), "{name}: unbound");
        assert!((r.transform.scale - 1.5).abs() < 1e-3, "{name}: page scale {}", r.transform.scale);
        assert!((r.transform.rotation - 0.2).abs() < 1e-4, "{name}: page rotation {}", r.transform.rotation);

        // Back onto the surface: bound again with the same flat values (round trip).
        let back = TransformRec { cx: 205.0, cy: 195.0, ..r.transform };
        doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: back, deform: None }).expect("rebind");
        let again = node(&doc, "r").surface_binding.clone().unwrap_or_else(|| panic!("{name}: bound again"));
        assert!((again.scale - binding.scale).abs() < 1e-4 * binding.scale.max(1.0), "{name}: {} vs {}", again.scale, binding.scale);
        assert!((again.rotation - binding.rotation).abs() < 1e-4, "{name}");
    }
}

/// Moving a bound layer from one surface onto another with a different local scale keeps its
/// visible size; a warp-disabled layer, already drawn flat, keeps its flat placement on unbinding.
#[test]
fn a_rebind_keeps_the_visible_size_and_a_warp_disabled_unbind_keeps_its_flat_placement() {
    let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(1000.0, 1000.0))]);
    // a: 4 flat units per px (bigger source); b, right of it: 2 px per flat unit (smaller source).
    doc.add_surface(0, sized_source_surface("a", 0.0, 0.0, 100.0, 100.0, 400.0)).expect("add a");
    doc.add_surface(0, sized_source_surface("b", 100.0, 0.0, 100.0, 100.0, 50.0)).expect("add b");
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: tf(30.0, 50.0), deform: None }).expect("bind a");
    assert_eq!(bound_to(&doc, "r").as_deref(), Some("a"));
    assert!((mesh_top_width(&doc, "r") - 20.0).abs() < 1e-2);
    let on_a = node(&doc, "r").surface_binding.clone().expect("bound");
    // Flat x 640 on a is page x 160, well inside b and visibly off a.
    doc.set_layer_placement(0, "r", PlacementIntent::Uv { u: 640.0, v: on_a.v, rotation: on_a.rotation, scale: on_a.scale }).expect("onto b");
    assert_eq!(bound_to(&doc, "r").as_deref(), Some("b"));
    assert!((mesh_top_width(&doc, "r") - 20.0).abs() < 1e-2, "still 20 px wide: {}", mesh_top_width(&doc, "r"));

    doc.set_layer_warp_disabled(0, "r", true).expect("flat");
    let flat = node(&doc, "r").surface_binding.clone().expect("bound");
    doc.set_layer_placement(0, "r", PlacementIntent::Uv { u: flat.u, v: flat.v + 500.0, rotation: flat.rotation, scale: flat.scale }).expect("drag off");
    let r = node(&doc, "r");
    assert!(r.surface_binding.is_none());
    assert_eq!([r.transform.scale, r.transform.rotation], [flat.scale, flat.rotation], "drawn flat before and after");
}

// ---- review round: mirrored surfaces, the contour handle budget, thin sources ----

/// Binds an unbound 20 × 10 raster shown at `page` onto the page's surface, checks it is bound and
/// seen `page.scale × 20` px wide, drags it off in flat space (1.2 source widths to the right: inside
/// the horizon, visibly off the surface) and checks the unbound placement shows the same scale and
/// rotation.
fn assert_bind_and_unbind_keep_the_visible(doc: &mut LayerDoc, surface_uid: &str, page: TransformRec, name: &str) {
    doc.set_layer_placement(0, "r", PlacementIntent::Affine { transform: page, deform: None }).expect("place");
    let binding = node(doc, "r").surface_binding.clone().unwrap_or_else(|| panic!("{name}: a mirrored surface still binds"));
    assert!((mesh_top_width(doc, "r") - 20.0 * page.scale).abs() < 1e-2, "{name}: seen {} px wide", mesh_top_width(doc, "r"));
    let width = active_mapping_of(doc, surface_uid).uv_size()[0];
    let far = PlacementIntent::Uv { u: binding.u + 1.2 * width, v: binding.v, rotation: binding.rotation, scale: binding.scale };
    doc.set_layer_placement(0, "r", far).expect("drag off");
    let r = node(doc, "r");
    assert!(r.surface_binding.is_none(), "{name}: unbound");
    assert!((r.transform.scale - page.scale).abs() < 1e-3, "{name}: page scale {}", r.transform.scale);
    assert!((r.transform.rotation - page.rotation).abs() < 1e-4, "{name}: page rotation {}", r.transform.rotation);
}

/// A MIRRORED perspective grid (the quad flipped top to bottom: counter-clockwise) stays legal; a
/// layer binds to it keeping its visible size, and unbinds back to the same page placement.
#[test]
fn a_layer_binds_to_a_mirrored_quad_and_keeps_its_visible_size() {
    let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(1000.0, 1000.0))]);
    let spec = SurfaceSpec {
        uid: "m".into(),
        name: "m".into(),
        quad_px: [[0.0, 100.0], [100.0, 100.0], [100.0, 0.0], [0.0, 0.0]],
        source: source::SourceShape::polygon(source::rectangle(50.0, 50.0)),
        display_px: None,
        transform_kind: SurfaceTransformKind::Raster,
    };
    doc.add_surface(0, spec).expect("a mirrored quad is legal");
    let mapping = active_mapping_of(&doc, "m");
    let local = super::binding::local_similarity(&mapping, [25.0, 25.0]).expect("a mirrored similarity, not None");
    assert!(local.mirrored && (local.scale - 2.0).abs() < 1e-4 && local.rotation.abs() < 1e-5, "{local:?}");
    assert_bind_and_unbind_keep_the_visible(&mut doc, "m", TransformRec { cx: 50.0, cy: 50.0, rotation: 0.2, scale: 1.5 }, "mirrored quad");
}

/// A triangle in the contour mode with its apex dragged below its base is a mirrored grid the fold
/// rule accepts; a layer still binds to it (keeping its visible size) and unbinds to what it showed.
#[test]
fn a_layer_binds_to_a_mirrored_triangle_contour() {
    let mut doc = doc_with(vec![raster_node("r", [20, 10], tf(1000.0, 1000.0))]);
    let spec = SurfaceSpec {
        uid: "s".into(),
        name: "s".into(),
        quad_px: rect_quad(0.0, 0.0, 200.0, 150.0),
        source: source::SourceShape::polygon(source::triangle(200.0, 150.0)),
        display_px: None,
        transform_kind: SurfaceTransformKind::Raster,
    };
    doc.add_surface(0, spec).expect("add");
    doc.set_surface_mode(0, "s", SurfaceMode::Contour).expect("contour mode");
    doc.set_surface_contour_counts(0, "s", 0, 0).expect("corners only");
    let mut points = contour_grid_of(&doc, "s").points_px;
    assert_eq!(points.len(), 3, "{points:?}");
    points[0] = [100.0, 300.0];
    doc.set_surface_contour_points(0, "s", points).expect("the apex below the base is a legal mirrored grid");
    let mapping = active_mapping_of(&doc, "s");
    assert!(super::binding::local_similarity(&mapping, [100.0, 100.0]).is_some_and(|l| l.mirrored));
    assert_bind_and_unbind_keep_the_visible(&mut doc, "s", TransformRec { cx: 100.0, cy: 200.0, rotation: -0.3, scale: 0.8 }, "mirrored triangle");
}

/// A regular `n`-gon polygon source of radius 100.
fn regular_polygon(n: usize) -> Vec<[f32; 2]> {
    (0..n)
        .map(|k| {
            // Vertex counts are tiny: the conversion is exact.
            let a = k as f32 / n as f32 * std::f32::consts::TAU;
            [100.0 + 100.0 * a.sin(), 100.0 - 100.0 * a.cos()]
        })
        .collect()
}

/// A surface over (0, 0)-(200, 200) whose source is a regular `n`-gon.
fn polygon_surface(uid: &str, n: usize) -> SurfaceSpec {
    SurfaceSpec {
        uid: uid.into(),
        name: uid.into(),
        quad_px: rect_quad(0.0, 0.0, 200.0, 200.0),
        source: source::SourceShape::polygon(regular_polygon(n)),
        display_px: None,
        transform_kind: SurfaceTransformKind::Raster,
    }
}

/// The contour grid keeps at most `CONTOUR_MAX_HANDLES` handles: the densest rectangle grid fits;
/// an explicit count edit beyond the budget is refused (nothing changed); a mode switch lowers its
/// default counts to fit; a source with more vertices than the budget cannot enter the mode.
#[test]
fn the_contour_handle_budget_is_kept() {
    use super::contour::{CONTOUR_MAX_HANDLES, CONTOUR_MAX_PER_SIDE, CONTOUR_MAX_RINGS, fit_to_budget};
    let mut doc = doc_with_contour_surface();
    doc.set_surface_contour_counts(0, "s", CONTOUR_MAX_PER_SIDE, CONTOUR_MAX_RINGS).expect("every rectangle density fits");
    assert!(contour_grid_of(&doc, "s").points_px.len() <= CONTOUR_MAX_HANDLES);

    let mut doc = doc_with(Vec::new());
    doc.add_surface(0, polygon_surface("g", 24)).expect("add");
    doc.set_surface_mode(0, "g", SurfaceMode::Contour).expect("24 x 2 handles fit");
    doc.set_surface_contour_counts(0, "g", 1, 3).expect("193 handles fit");
    let before = node(&doc, "g").surface_body().cloned();
    assert!(matches!(doc.set_surface_contour_counts(0, "g", 8, 3), Err(SurfaceEditError::Mapping(MappingError::LatticeSize))), "865 handles are refused");
    assert_eq!(node(&doc, "g").surface_body().cloned(), before, "nothing changed");

    // 120 vertices: the default per side 1 (240 handles) is lowered to 0 (120).
    let mut doc = doc_with(Vec::new());
    doc.add_surface(0, polygon_surface("h", 120)).expect("add");
    doc.set_surface_mode(0, "h", SurfaceMode::Contour).expect("clamped into the budget");
    let grid = contour_grid_of(&doc, "h");
    assert_eq!((grid.density, grid.rings, grid.points_px.len()), (ContourDensity::PerSide(0), 0, 120));

    // 250 vertices: not even the corners fit.
    let mut doc = doc_with(Vec::new());
    doc.add_surface(0, polygon_surface("k", 250)).expect("add");
    assert!(matches!(doc.set_surface_mode(0, "k", SurfaceMode::Contour), Err(SurfaceEditError::Mapping(MappingError::LatticeSize))));

    assert_eq!(fit_to_budget(4, ContourDensity::PerSide(8), 3), Some((ContourDensity::PerSide(8), 3)));
    assert_eq!(fit_to_budget(24, ContourDensity::PerSide(8), 3), Some((ContourDensity::PerSide(1), 3)));
    assert_eq!(fit_to_budget(60, ContourDensity::PerSide(1), 3), Some((ContourDensity::PerSide(0), 2)));
    assert_eq!(fit_to_budget(201, ContourDensity::PerSide(0), 0), None);
}

/// A thin convex source (3000 × 2.5) has a kernel: the margin is relative to its smaller side.
#[test]
fn a_thin_convex_source_is_star_shaped() {
    let thin = source::rectangle(3000.0, 2.5);
    let (flat_uv, centre_uv) = super::contour::layout_from_source(&thin, false, ContourDensity::PerSide(1), [3000.0, 2.5]).expect("a thin rectangle has a kernel");
    assert!(close(centre_uv, [0.5, 0.5], 1e-4), "{centre_uv:?}");
    let mut grid = ContourGrid { density: ContourDensity::PerSide(1), rings: 0, flat_uv, centre_uv, points_px: Vec::new() };
    grid.points_px = grid.flat_handles([3000.0, 2.5]);
    super::contour::ContourMapping::new(&grid, [3000.0, 2.5]).expect("and a usable identity mapping");
}

/// The flat layout of an unchecked, out-of-range density (an inert record's grid) answers instead of
/// panicking.
#[test]
fn an_unchecked_contour_density_does_not_panic() {
    let per_side = 12;
    let corners = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    let mut flat_uv = Vec::new();
    for k in 0..4 {
        let (a, b): ([f32; 2], [f32; 2]) = (corners[k], corners[(k + 1) % 4]);
        for j in 0..=per_side {
            // Tiny counts: the conversions are exact.
            let f = j as f32 / (per_side + 1) as f32;
            flat_uv.push([a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f]);
        }
    }
    let grid = ContourGrid { density: ContourDensity::PerSide(per_side), rings: 0, flat_uv, centre_uv: [0.5, 0.5], points_px: Vec::new() };
    let layout = grid.layout([100.0, 100.0]);
    let p = layout.flat_point(5.5, 0.0);
    assert!(p.iter().all(|v| v.is_finite()), "{p:?}");
}

/// `grid_after_source_edit` is the rule `set_surface_source` writes: a reshape of a bent contour
/// resets the bend to the helper's grid, a pure box scale keeps the grid, both identical.
#[test]
fn grid_after_source_edit_is_what_set_surface_source_writes() {
    for (name, shape) in [("reshape", source::triangle(200.0, 200.0)), ("box scale", source::rectangle(300.0, 200.0))] {
        let mut doc = doc_with_contour_surface();
        let bent = bent_contour_points(&doc);
        doc.set_surface_contour_points(0, "s", bent).expect("bend");
        let body = node(&doc, "s").surface_body().cloned().expect("surface");
        let old = body.source.clone().expect("a source");
        let grid = SurfaceGrid::Contour(contour_grid_of(&doc, "s"));
        let (points, _, _) = source::normalize(&shape, false).expect("normalized");
        let new = crate::layer_model::manifest::SurfaceSourceRec { points, display_px: old.display_px, smooth: false };
        let expected = super::grid_after_source_edit(&grid, &active_mapping_of(&doc, "s"), &old, &new).expect("the helper");
        doc.set_surface_source(0, "s", &source::SourceShape::polygon(shape)).expect("the edit");
        assert_eq!(SurfaceGrid::Contour(contour_grid_of(&doc, "s")), expected, "{name}");
        assert_eq!(expected == grid, name == "box scale", "{name}: only a box scale keeps the bent grid");
    }
}
