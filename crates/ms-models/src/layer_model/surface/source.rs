/*
File: crates/ms-models/src/layer_model/surface/source.rs

Purpose:
The SOURCE («исходник») of a transformation layer: a flat shape in real units whose bounding box
maps onto the grid quad. The shape is either a polygon (its points are the vertices) or a SMOOTH
closed curve through its points (control points). This file owns the pure rules around it: the ONE
rule turning a source into its shape polygon (`shape_polygon`, flattening a smooth curve), its
validity, normalization (shape box min at `(0, 0)`), its size (which IS the mapping's `uv_size`),
the presets (rectangle / triangle polygons, the smooth ellipse of `n` control points at a phase), the derived
page outline (the page image of the shape polygon), the relative re-placement of a binding when the
source box changes size, and building a surface body from a grid (perspective quad, mesh lattice or contour grid)
+ source (a contour grid's flat layout is rebuilt from the source by the doc's source edit,
`contour::layout_from_source`).

Smooth curve: segment `i -> i + 1` (closed) is a cubic Bézier with tangents
`T_i = (P_{i+1} - P_{i-1}) * k(N)`, inner control points `P_i + T_i` and `P_{i+1} - T_{i+1}`,
`k(N) = (2/3) * tan(π / 2N) / sin(2π / N)` (N = control count), so N points evenly on a circle give
the standard N-arc circle approximation (k(4) ≈ 0.2761). Each segment is flattened into
`SMOOTH_SAMPLES_PER_SEGMENT` samples, the first one being the control point itself. The rule is
linear in the points, so an affine map of the control points (translation, scale) maps the curve
identically: normalization and scaling act on the control points.

Notes:
A homography maps straight segments onto straight segments, so its page outline is exactly the
forward image of the shape polygon's vertices; a mesh or a contour grid bends them, so each edge of
the shape polygon is densified first (`SurfaceMapping::densify_flat`). Pure: no
I/O, no logging.
*/

use std::borrow::Cow;

use super::geometry::{OutlineError, polygon_bounds, validate_outline};
use super::mapping::{MappingError, SurfaceMapping};
use super::{SurfaceBody, SurfaceGrid};
use crate::layer_model::manifest::{SurfaceBindingRec, SurfaceMappingRec, SurfaceSourceRec, SurfaceTransformKind};

/// Samples per control segment of a smooth source's shape polygon (the first is the control point).
pub const SMOOTH_SAMPLES_PER_SEGMENT: usize = 16;

/// Fewest control points of a smooth source (and vertices of a polygon one).
pub const MIN_SOURCE_POINTS: usize = 3;

/// Page-px gap between the grid's box and the default source display position.
const DEFAULT_DISPLAY_GAP_PX: f32 = 24.0;

/// Why a source or a grid + source cannot make a usable surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    /// The polygon is not a usable simple polygon.
    #[error("source polygon: {0}")]
    Outline(OutlineError),
    /// The grid (with the source's size as `uv_size`) is not a usable mapping.
    #[error("grid: {0}")]
    Mapping(MappingError),
}

/// A normalized source: the points (box at `(0, 0)`), the box's former top-left and its size.
pub type Normalized = (Vec<[f32; 2]>, [f32; 2], [f32; 2]);

/// A source box size change `(old size, new size)`, flat units.
pub type BoxResize = ([f32; 2], [f32; 2]);

/// A source's shape without its display position: the points (vertices of a polygon, control
/// points of a smooth closed curve) and which of the two it is. The typed value of the source writes
/// (`LayerDoc::set_surface_source`, `SurfaceSpec`).
#[derive(Debug, Clone, PartialEq)]
pub struct SourceShape {
    pub points: Vec<[f32; 2]>,
    pub smooth: bool,
}

impl SourceShape {
    /// A polygon source with these vertices.
    #[must_use]
    pub fn polygon(points: Vec<[f32; 2]>) -> Self {
        Self { points, smooth: false }
    }

    /// A smooth source through these control points.
    #[must_use]
    pub fn smooth(points: Vec<[f32; 2]>) -> Self {
        Self { points, smooth: true }
    }

    /// The shape of a stored source.
    #[must_use]
    pub fn of_rec(rec: &SurfaceSourceRec) -> Self {
        Self { points: rec.points.clone(), smooth: rec.smooth }
    }
}

/// The tangent factor `k(N)` of a smooth source with `n` control points (see the file header);
/// `0` below three points.
#[must_use]
fn smooth_tangent_factor(n: usize) -> f32 {
    if n < MIN_SOURCE_POINTS {
        return 0.0;
    }
    // Control counts are tiny: `usize as f32` is exact.
    let n = n as f32;
    let half_step = std::f32::consts::PI / (2.0 * n);
    (2.0 / 3.0) * half_step.tan() / (4.0 * half_step).sin()
}

/// THE polygon of a source shape: the points themselves for a polygon source; for a smooth one
/// (at least three points) the closed curve flattened into `SMOOTH_SAMPLES_PER_SEGMENT` samples per
/// control segment, segment `i` contributing samples `i * S .. (i + 1) * S` (sample `i * S` is
/// control point `i`). A smooth shape with fewer than three points is returned as is (invalid:
/// [`validate_shape`] refuses it).
#[must_use]
pub fn shape_polygon(points: &[[f32; 2]], smooth: bool) -> Cow<'_, [[f32; 2]]> {
    let n = points.len();
    if !smooth || n < MIN_SOURCE_POINTS {
        return Cow::Borrowed(points);
    }
    let k = smooth_tangent_factor(n);
    let tangent = |i: usize| {
        let (next, prev) = (points[(i + 1) % n], points[(i + n - 1) % n]);
        [(next[0] - prev[0]) * k, (next[1] - prev[1]) * k]
    };
    let mut out = Vec::with_capacity(n.saturating_mul(SMOOTH_SAMPLES_PER_SEGMENT));
    for i in 0..n {
        let (p0, p3) = (points[i], points[(i + 1) % n]);
        let (t0, t3) = (tangent(i), tangent(i + 1));
        let p1 = [p0[0] + t0[0], p0[1] + t0[1]];
        let p2 = [p3[0] - t3[0], p3[1] - t3[1]];
        out.push(p0);
        for j in 1..SMOOTH_SAMPLES_PER_SEGMENT {
            // Sample counts are tiny: the conversions are exact.
            let t = j as f32 / SMOOTH_SAMPLES_PER_SEGMENT as f32;
            let s = 1.0 - t;
            let (b0, b1, b2, b3) = (s * s * s, 3.0 * s * s * t, 3.0 * s * t * t, t * t * t);
            out.push([b0 * p0[0] + b1 * p1[0] + b2 * p2[0] + b3 * p3[0], b0 * p0[1] + b1 * p1[1] + b2 * p2[1] + b3 * p3[1]]);
        }
    }
    Cow::Owned(out)
}

/// The control segment (index of its first control point) an edge of a source's shape polygon lies
/// on: the edge itself for a polygon source, `edge / SMOOTH_SAMPLES_PER_SEGMENT` for a smooth one.
#[must_use]
pub fn control_segment_of_edge(edge: usize, smooth: bool) -> usize {
    if smooth { edge / SMOOTH_SAMPLES_PER_SEGMENT } else { edge }
}

/// Checks that a source shape is usable: at least three points and a valid simple shape polygon.
///
/// # Errors
/// The first [`OutlineError`] of the shape polygon (`TooFewPoints` for fewer than three points).
pub fn validate_shape(points: &[[f32; 2]], smooth: bool) -> Result<(), OutlineError> {
    if points.len() < MIN_SOURCE_POINTS {
        return Err(OutlineError::TooFewPoints);
    }
    validate_outline(&shape_polygon(points, smooth))
}

/// A source shape with the bounding box of its shape polygon moved to `(0, 0)`: returns the
/// translated points (control points of a smooth source: the curve moves with them), the box's
/// former top-left (`min`, so a caller can keep the drawn shape in place) and its size.
///
/// # Errors
/// [`SourceError::Outline`] when the shape is not valid ([`validate_shape`]).
pub fn normalize(points: &[[f32; 2]], smooth: bool) -> Result<Normalized, SourceError> {
    validate_shape(points, smooth).map_err(SourceError::Outline)?;
    let (min, max) = polygon_bounds(&shape_polygon(points, smooth)).ok_or(SourceError::Outline(OutlineError::TooFewPoints))?;
    let normalized = points.iter().map(|p| [p[0] - min[0], p[1] - min[1]]).collect();
    Ok((normalized, min, [max[0] - min[0], max[1] - min[1]]))
}

/// The bounding-box size of a (normalized) source's shape polygon: the mapping's `uv_size`.
/// `[0, 0]` for an empty source.
#[must_use]
pub fn source_size(points: &[[f32; 2]], smooth: bool) -> [f32; 2] {
    polygon_bounds(&shape_polygon(points, smooth)).map_or([0.0, 0.0], |(min, max)| [max[0] - min[0], max[1] - min[1]])
}

/// The rectangle preset of flat size `width × height` (clockwise from the top-left).
#[must_use]
pub fn rectangle(width: f32, height: f32) -> Vec<[f32; 2]> {
    vec![[0.0, 0.0], [width, 0.0], [width, height], [0.0, height]]
}

/// The triangle preset of flat size `width × height`: apex at the top centre, base along the bottom.
#[must_use]
pub fn triangle(width: f32, height: f32) -> Vec<[f32; 2]> {
    vec![[width * 0.5, 0.0], [width, height], [0.0, height]]
}

/// The rotation step of a smooth ellipse with `n` control points, degrees (`360 / n`): a phase is
/// meaningful only within `[0, step)` (a full step gives the same points renumbered). `360` below one
/// point.
#[must_use]
pub fn ellipse_phase_step_deg(n: usize) -> f32 {
    // Handle counts are tiny: `usize as f32` is exact.
    360.0 / n.max(1) as f32
}

/// The CONTROL points of the smooth ellipse preset of flat size `width × height` with `n` control
/// points (handles): evenly by parametric angle on the inscribed ellipse, point `k` at
/// `phase_deg + k · 360° / n` measured from the top centre, clockwise on the page (y down), then
/// scaled per axis so the box of the flattened curve is `[0, width] × [0, height]` (at an off-axis
/// phase, or for `n` not a multiple of 4, the curve's extremes lie between control points). The
/// record is smooth ([`SourceShape::smooth`]); the phase is not stored. Fewer than three points make
/// an invalid source.
#[must_use]
pub fn smooth_ellipse(width: f32, height: f32, n: usize, phase_deg: f32) -> Vec<[f32; 2]> {
    let (rx, ry) = (width * 0.5, height * 0.5);
    let phase = phase_deg.to_radians();
    let points: Vec<[f32; 2]> = (0..n)
        .map(|i| {
            // Handle counts are tiny: `usize as f32` is exact.
            let angle = phase + i as f32 / n as f32 * std::f32::consts::TAU;
            [rx + rx * angle.sin(), ry - ry * angle.cos()]
        })
        .collect();
    let Some((min, max)) = polygon_bounds(&shape_polygon(&points, true)) else {
        return points;
    };
    let size = [max[0] - min[0], max[1] - min[1]];
    // The fit is affine, so the curve follows its control points exactly; `x / size * side` puts
    // both box extremes on `0` and `side` exactly.
    let fit = |value: f32, axis: usize, side: f32| if size[axis] > 0.0 { (value - min[axis]) / size[axis] * side } else { value - min[axis] };
    points.iter().map(|p| [fit(p[0], 0, width), fit(p[1], 1, height)]).collect()
}

/// The page outline of a source on a mapping: the forward image of its shape polygon, each edge
/// densified first on a mesh (`SurfaceMapping::densify_flat`; exact and undensified on a homography,
/// which keeps straight edges straight). `None` when a point has no image (cannot happen for a
/// source inside its own box on a usable grid, kept for safety).
#[must_use]
pub fn derived_outline(mapping: &SurfaceMapping, points: &[[f32; 2]], smooth: bool) -> Option<Vec<[f32; 2]>> {
    let shape = shape_polygon(points, smooth);
    mapping.densify_flat(&shape).iter().map(|p| mapping.forward(*p)).collect()
}

/// The on-disk mapping of `grid` over a source of box size `source_size`.
#[must_use]
pub fn mapping_of(grid: &SurfaceGrid, source_size: [f32; 2]) -> SurfaceMappingRec {
    grid.to_rec(source_size)
}

/// A default display position for a source drawn next to a grid with handles `grid_px`: right of the
/// grid's box, level with its top.
#[must_use]
pub fn default_display_px(grid_px: &[[f32; 2]]) -> [f32; 2] {
    polygon_bounds(grid_px).map_or([0.0, 0.0], |(min, max)| [max[0] + DEFAULT_DISPLAY_GAP_PX, min[1]])
}

/// A binding re-placed for a source box that changed from `old_size` to `new_size`: `(u, v)` keep
/// their RELATIVE position in the box (`u' = u / old_w * new_w`, same for `v`); rotation, scale and
/// `warp_disabled` are unchanged (so a bigger source shows the layer smaller). A zero old side keeps
/// that coordinate.
#[must_use]
pub fn rescale_binding(binding: &SurfaceBindingRec, old_size: [f32; 2], new_size: [f32; 2]) -> SurfaceBindingRec {
    let scale = |value: f32, old: f32, new: f32| if old > 0.0 { value / old * new } else { value };
    SurfaceBindingRec { u: scale(binding.u, old_size[0], new_size[0]), v: scale(binding.v, old_size[1], new_size[1]), ..binding.clone() }
}

/// An ACTIVE surface body from a grid and a NORMALIZED source: the grid made canonical
/// (`SurfaceGrid::canonical`: a mesh with its interior off gets the derived interior, so this is
/// the one place that rule is applied on every write and read), the mapping (`uv_size` = the box
/// size of the source's shape polygon) and the derived outline, together with its usable mapping.
///
/// # Errors
/// [`SourceError::Outline`] for an unusable source shape or derived outline;
/// [`SourceError::Mapping`] for an unusable grid (non-convex quad, mis-sized or folded mesh).
pub fn active_body(grid: SurfaceGrid, source: SurfaceSourceRec, transform_kind: SurfaceTransformKind) -> Result<(SurfaceBody, SurfaceMapping), SourceError> {
    validate_shape(&source.points, source.smooth).map_err(SourceError::Outline)?;
    let size = source_size(&source.points, source.smooth);
    let mapping = mapping_of(&grid.canonical(), size);
    let usable = SurfaceMapping::from_rec(&mapping).map_err(SourceError::Mapping)?;
    let outline_px = derived_outline(&usable, &source.points, source.smooth).ok_or(SourceError::Mapping(MappingError::NotConvex))?;
    validate_outline(&outline_px).map_err(SourceError::Outline)?;
    Ok((SurfaceBody { outline_px, mapping, source: Some(source), transform_kind }, usable))
}

/// Relative tolerance of [`sizes_differ`].
const SIZE_REL_TOLERANCE: f32 = 1e-5;

/// Whether a stored `uv_size` and a re-derived source box size differ beyond float noise. A smooth
/// source's flattened curve is not bit-exactly translation invariant, so re-normalizing it on read
/// may move its box by a few ulps; that must not re-place its bindings on every load.
#[must_use]
fn sizes_differ(stored: [f32; 2], derived: [f32; 2]) -> bool {
    stored.iter().zip(derived.iter()).any(|(a, b)| (a - b).abs() > SIZE_REL_TOLERANCE * a.abs().max(b.abs()).max(1.0))
}

/// A surface body read from its on-disk parts, with what the reader must still do.
#[derive(Debug, Clone)]
pub struct ReadBody {
    pub body: SurfaceBody,
    /// `(stored uv_size, new uv_size)` when the record's `uv_size` was not its source's box size (a
    /// record without `source`, or an unnormalized one): the bindings to this surface must be
    /// re-placed with [`rescale_binding`] and re-materialized.
    pub uv_rescale: Option<BoxResize>,
    /// Why the surface is inert (kept verbatim), `None` for an active one.
    pub inert: Option<String>,
    /// The usable mapping of an ACTIVE body (the one built while reading it), `None` for an inert
    /// one: callers never build it a second time.
    pub mapping: Option<SurfaceMapping>,
}

/// Builds the body of a stored surface record. An active record is normalized into the model's
/// invariants (normalized source, `uv_size` = its box size, canonical grid, outline derived). A record
/// WITHOUT a source gets one: for a perspective grid, a rectangle of `uv_size` when the stored outline
/// is the grid quad, else the inverse-mapped outline (normalized; a rectangle of `uv_size` when that
/// fails); for a mesh or contour grid, a rectangle of `uv_size`; drawn at [`default_display_px`]. An unusable
/// record (unknown mapping kind, bad grid or polygon) is kept verbatim and inert.
///
/// Cost: ONE mapping build for a record with a source (every in-memory body has one), so the
/// verdict is affordable per placement and per projection; a legacy source-less record whose
/// outline is not its quad builds a second one to inverse-map that outline.
#[must_use]
pub fn body_from_record(outline_px: Vec<[f32; 2]>, mapping: SurfaceMappingRec, source: Option<SurfaceSourceRec>, transform_kind: SurfaceTransformKind) -> ReadBody {
    let inert = |outline_px, mapping, source, transform_kind, reason: String| ReadBody {
        body: SurfaceBody { outline_px, mapping, source, transform_kind },
        uv_rescale: None,
        inert: Some(reason),
        mapping: None,
    };
    let stored_uv = match &mapping {
        SurfaceMappingRec::Homography(rec) => rec.uv_size,
        SurfaceMappingRec::Mesh(rec) => rec.uv_size,
        SurfaceMappingRec::Contour(rec) => rec.uv_size,
        SurfaceMappingRec::Unknown(_) => return inert(outline_px, mapping, source, transform_kind, MappingError::UnknownKind.to_string()),
    };
    let Some(grid) = SurfaceGrid::of_rec(&mapping) else {
        return inert(outline_px, mapping, source, transform_kind, MappingError::UnknownKind.to_string());
    };
    // The usable stored mapping is needed only to inverse-map a source-less record's outline; every
    // other record is judged by the ONE build `active_body` makes (same grid, the source's box).
    let outline_is_quad = |quad_px: &[[f32; 2]; 4]| outline_px.len() == 4 && outline_px.iter().zip(quad_px.iter()).all(|(a, b)| (a[0] - b[0]).abs() <= 0.01 && (a[1] - b[1]).abs() <= 0.01);
    let needs_inverse = source.is_none() && matches!(&grid, SurfaceGrid::Quad(quad_px) if !outline_is_quad(quad_px));
    let stored_usable = if needs_inverse {
        match SurfaceMapping::from_rec(&grid.clone().canonical().to_rec(stored_uv)) {
            Ok(usable) => Some(usable),
            Err(err) => return inert(outline_px, mapping, source, transform_kind, err.to_string()),
        }
    } else {
        None
    };
    let normalized = match &source {
        Some(stored) => normalize(&stored.points, stored.smooth).map(|(points, min, _)| SurfaceSourceRec {
            points,
            display_px: [stored.display_px[0] + min[0], stored.display_px[1] + min[1]],
            smooth: stored.smooth,
        }),
        None => {
            let points = match (&grid, &stored_usable) {
                // The stored outline is not the quad: the inverse-mapped outline.
                (SurfaceGrid::Quad(_), Some(usable)) => outline_px
                    .iter()
                    .map(|p| usable.inverse(*p))
                    .collect::<Option<Vec<_>>>()
                    .and_then(|inverse| normalize(&inverse, false).ok().map(|(points, _, _)| points))
                    .unwrap_or_else(|| rectangle(stored_uv[0], stored_uv[1])),
                (SurfaceGrid::Quad(_), None) => rectangle(stored_uv[0], stored_uv[1]),
                // Mesh and contour records were never written without a source: the whole
                // rectangle is the only defensible reading.
                (SurfaceGrid::Mesh(_) | SurfaceGrid::Contour(_), _) => rectangle(stored_uv[0], stored_uv[1]),
            };
            Ok(SurfaceSourceRec { points, display_px: default_display_px(grid.points()), smooth: false })
        }
    };
    let normalized = match normalized {
        Ok(normalized) => normalized,
        Err(err) => return inert(outline_px, mapping, source, transform_kind, err.to_string()),
    };
    let new_size = source_size(&normalized.points, normalized.smooth);
    match active_body(grid, normalized, transform_kind.clone()) {
        Ok((body, usable)) => ReadBody { body, uv_rescale: sizes_differ(stored_uv, new_size).then_some((stored_uv, new_size)), inert: None, mapping: Some(usable) },
        Err(err) => inert(outline_px, mapping, source, transform_kind, err.to_string()),
    }
}
