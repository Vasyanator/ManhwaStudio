/*
File: crates/ms-models/src/layer_model/surface/geometry.rs

Purpose:
Polygon rules of a transformation layer's outline (page px): validity, even-odd point containment,
segment crossing and bounds. The outline is an implicitly closed polygon; it must be SIMPLE (no two
non-adjacent edges meet) with at least three finite points and a non-zero area.

Key functions: `validate_outline`, `point_in_polygon`, `segments_intersect`, `polygon_bounds`,
`polygon_area`.

Notes:
Pure and allocation-free except where noted. The validity check is O(n²) in the vertex count; an
outline has a handful to a few hundred vertices (a smooth source's flattened curve: its control
points × `source::SMOOTH_SAMPLES_PER_SEGMENT`).
*/

/// An outline area (px²) at or below this is degenerate (all points on a line or coincident).
const MIN_OUTLINE_AREA_PX2: f32 = 1e-3;

/// Why an outline polygon is not usable. A surface with such an outline is inert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OutlineError {
    /// Fewer than three points.
    #[error("outline has fewer than three points")]
    TooFewPoints,
    /// A coordinate is NaN or infinite.
    #[error("outline holds a non-finite point")]
    NonFinite,
    /// The polygon has (near) zero area.
    #[error("outline has no area")]
    Degenerate,
    /// Two non-adjacent edges meet (or a vertex repeats), so the polygon is not simple.
    #[error("outline intersects itself")]
    SelfIntersecting,
}

/// Checks that `outline` is a usable simple polygon.
///
/// # Errors
/// The first [`OutlineError`] found, in declaration order.
pub fn validate_outline(outline: &[[f32; 2]]) -> Result<(), OutlineError> {
    let n = outline.len();
    if n < 3 {
        return Err(OutlineError::TooFewPoints);
    }
    if outline.iter().flatten().any(|v| !v.is_finite()) {
        return Err(OutlineError::NonFinite);
    }
    if polygon_area(outline).abs() <= MIN_OUTLINE_AREA_PX2 {
        return Err(OutlineError::Degenerate);
    }
    for i in 0..n {
        let (a0, a1) = (outline[i], outline[(i + 1) % n]);
        // Edges sharing a vertex with edge `i` are its neighbours (i - 1, i + 1); every other pair
        // must not meet. A triangle has no non-adjacent edge pair.
        for j in (i + 2)..n {
            if i == 0 && j == n - 1 {
                continue;
            }
            let (b0, b1) = (outline[j], outline[(j + 1) % n]);
            if segments_intersect(a0, a1, b0, b1) {
                return Err(OutlineError::SelfIntersecting);
            }
        }
    }
    Ok(())
}

/// Signed area of the closed polygon (shoelace): positive for a clockwise outline in y-down page
/// coordinates, negative for a counter-clockwise one.
#[must_use]
pub fn polygon_area(polygon: &[[f32; 2]]) -> f32 {
    let n = polygon.len();
    let twice: f32 = (0..n)
        .map(|i| {
            let (p, q) = (polygon[i], polygon[(i + 1) % n]);
            p[0] * q[1] - q[0] * p[1]
        })
        .sum();
    twice * 0.5
}

/// Whether `point` lies inside the closed `polygon` under the even-odd rule (the rule
/// `ms_raster::fill_polygon_spans` fills with). A point exactly on an edge may go either way.
#[must_use]
pub fn point_in_polygon(point: [f32; 2], polygon: &[[f32; 2]]) -> bool {
    let n = polygon.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let (pi, pj) = (polygon[i], polygon[j]);
        if (pi[1] > point[1]) != (pj[1] > point[1]) {
            let x_cross = pj[0] + (point[1] - pj[1]) / (pi[1] - pj[1]) * (pi[0] - pj[0]);
            if point[0] < x_cross {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

/// Whether the closed segments `a0-a1` and `b0-b1` share at least one point (crossing, touching or
/// collinear overlap).
#[must_use]
pub fn segments_intersect(a0: [f32; 2], a1: [f32; 2], b0: [f32; 2], b1: [f32; 2]) -> bool {
    let orient = |p: [f32; 2], q: [f32; 2], r: [f32; 2]| (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0]);
    let on_segment = |p: [f32; 2], q: [f32; 2], r: [f32; 2]| {
        r[0] >= p[0].min(q[0]) && r[0] <= p[0].max(q[0]) && r[1] >= p[1].min(q[1]) && r[1] <= p[1].max(q[1])
    };
    let d1 = orient(b0, b1, a0);
    let d2 = orient(b0, b1, a1);
    let d3 = orient(a0, a1, b0);
    let d4 = orient(a0, a1, b1);
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0)) && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0)) {
        return true;
    }
    (d1 == 0.0 && on_segment(b0, b1, a0))
        || (d2 == 0.0 && on_segment(b0, b1, a1))
        || (d3 == 0.0 && on_segment(a0, a1, b0))
        || (d4 == 0.0 && on_segment(a0, a1, b1))
}

/// Axis-aligned bounds `(min, max)` of the polygon's points; `None` for an empty polygon. NaN
/// coordinates are skipped by `f32::min` / `max`.
#[must_use]
pub fn polygon_bounds(polygon: &[[f32; 2]]) -> Option<([f32; 2], [f32; 2])> {
    if polygon.is_empty() {
        return None;
    }
    let mut min = [f32::INFINITY; 2];
    let mut max = [f32::NEG_INFINITY; 2];
    for p in polygon {
        min = [min[0].min(p[0]), min[1].min(p[1])];
        max = [max[0].max(p[0]), max[1].max(p[1])];
    }
    Some((min, max))
}
