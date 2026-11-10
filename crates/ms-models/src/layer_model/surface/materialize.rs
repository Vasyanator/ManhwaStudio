/*
File: crates/ms-models/src/layer_model/surface/materialize.rs

Purpose:
Turns a layer's surface binding into the page geometry every renderer already understands: the
`TransformRec` (centre = the surface image of the binding's `(u, v)`, rotation and scale copied) and
a deform mesh sampled through the exact mapping (any kind, `SurfaceMapping`) on an adaptive odd grid.
The result is the cache a bound layer stores in its `transform` / `deform`.

Key items:
- `footprint_uv` — the layer's footprint in flat surface space (a rotated rectangle).
- `grid_for` — the smallest odd density in `MIN_GRID..=MAX_GRID` whose bilinear cells stay within
  `MAX_CHORD_ERROR_PX` of the exact mapping.
- `materialize` — binding -> `(TransformRec, DeformRec)`; `flat_transform` — the un-warped placement
  (warp disabled, or the geometry a layer keeps when it is unbound); `placement_of` — the ONE
  `warp_disabled` split between the two (what a bound layer's `transform` / `deform` must be).

Notes:
The centre goes into `transform.cx/cy`, never as an offset into the mesh (the renderers' padding
rule); mesh points are absolute page px, NOT clamped (callers clamp as their policy says). The mesh
is row-major, `points[row * cols + col]` at image parameter `(col / (cols - 1), row / (rows - 1))`,
the `geometry::MeshGrid` convention.
*/

use super::mapping::SurfaceMapping;
use crate::layer_model::manifest::{DeformRec, SurfaceBindingRec, TransformRec};

/// Smallest materialized grid density (control points per side).
pub const MIN_GRID: usize = 9;
/// Largest materialized grid density; used when even it exceeds the error bound.
pub const MAX_GRID: usize = 65;
/// Largest allowed distance (page px) between the bilinear interpolation of a mesh cell and the
/// exact mapping, checked at every cell centre and edge midpoint.
pub const MAX_CHORD_ERROR_PX: f32 = 0.5;

/// Why a binding cannot be materialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MaterializeError {
    /// Part of the layer's footprint lies at or beyond the surface's horizon (no page image).
    #[error("the layer reaches beyond the surface horizon")]
    BeyondHorizon,
    /// The binding holds a non-finite value.
    #[error("the binding holds a non-finite value")]
    NonFinite,
}

/// The footprint of an image of `size_px` placed by `binding` in FLAT surface space, as a cyclic
/// quad TL, TR, BR, BL: centred on `(u, v)`, scaled by `scale`, rotated by `rotation` (radians,
/// y-down) — `geometry::affine_footprint_quad`'s convention in flat space.
#[must_use]
pub fn footprint_uv(binding: &SurfaceBindingRec, size_px: [usize; 2]) -> [[f32; 2]; 4] {
    let corner = |tu: f32, tv: f32| local_point(binding, size_px, tu, tv);
    [corner(0.0, 0.0), corner(1.0, 0.0), corner(1.0, 1.0), corner(0.0, 1.0)]
}

/// The flat point of image parameter `(tu, tv)` (`[0, 1]²` over the image) under `binding`.
fn local_point(binding: &SurfaceBindingRec, size_px: [usize; 2], tu: f32, tv: f32) -> [f32; 2] {
    // Image sides are far below 2^24, so `usize as f32` is exact.
    let dx = (tu - 0.5) * size_px[0] as f32 * binding.scale;
    let dy = (tv - 0.5) * size_px[1] as f32 * binding.scale;
    let (sin, cos) = binding.rotation.sin_cos();
    [binding.u + dx * cos - dy * sin, binding.v + dx * sin + dy * cos]
}

/// Bilinear point of a cyclic quad (TL, TR, BR, BL) at `(tu, tv)`, unclamped.
fn quad_point(quad: &[[f32; 2]; 4], tu: f32, tv: f32) -> [f32; 2] {
    let lerp = |a: [f32; 2], b: [f32; 2], t: f32| [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
    lerp(lerp(quad[0], quad[1], tu), lerp(quad[3], quad[2], tu), tv)
}

/// The page image of every node of an `n × n` grid over `footprint` (row-major).
fn grid_points(mapping: &SurfaceMapping, footprint: &[[f32; 2]; 4], n: usize) -> Result<Vec<[f32; 2]>, MaterializeError> {
    // Grid sides are at most `MAX_GRID`; the conversion is exact.
    let step = 1.0 / (n - 1) as f32;
    let mut points = Vec::with_capacity(n * n);
    for row in 0..n {
        for col in 0..n {
            let uv = quad_point(footprint, col as f32 * step, row as f32 * step);
            points.push(mapping.forward(uv).ok_or(MaterializeError::BeyondHorizon)?);
        }
    }
    Ok(points)
}

/// The largest distance between the bilinear interpolation of an `n × n` grid's cells (`points`)
/// and the exact mapping, over every cell centre and every edge midpoint.
fn max_chord_error(mapping: &SurfaceMapping, footprint: &[[f32; 2]; 4], n: usize, points: &[[f32; 2]]) -> Result<f32, MaterializeError> {
    let step = 1.0 / (n - 1) as f32;
    let at = |col: usize, row: usize| points[row * n + col];
    let mid = |a: [f32; 2], b: [f32; 2]| [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5];
    let error_at = |tu: f32, tv: f32, approx: [f32; 2]| -> Result<f32, MaterializeError> {
        let exact = mapping.forward(quad_point(footprint, tu, tv)).ok_or(MaterializeError::BeyondHorizon)?;
        Ok((exact[0] - approx[0]).hypot(exact[1] - approx[1]))
    };
    let mut worst = 0.0_f32;
    for row in 0..n - 1 {
        for col in 0..n - 1 {
            let (p00, p10, p01, p11) = (at(col, row), at(col + 1, row), at(col, row + 1), at(col + 1, row + 1));
            let (tu0, tv0) = (col as f32 * step, row as f32 * step);
            let (tum, tvm) = (tu0 + step * 0.5, tv0 + step * 0.5);
            // Centre, top edge and left edge of every cell; the right / bottom edges of the last
            // column / row close the set (inner ones are a neighbour's left / top edge).
            worst = worst.max(error_at(tum, tvm, mid(mid(p00, p10), mid(p01, p11)))?);
            worst = worst.max(error_at(tum, tv0, mid(p00, p10))?);
            worst = worst.max(error_at(tu0, tvm, mid(p00, p01))?);
            if col == n - 2 {
                worst = worst.max(error_at(tu0 + step, tvm, mid(p10, p11))?);
            }
            if row == n - 2 {
                worst = worst.max(error_at(tum, tv0 + step, mid(p01, p11))?);
            }
            if worst > MAX_CHORD_ERROR_PX {
                return Ok(worst);
            }
        }
    }
    Ok(worst)
}

/// The grid density `[cols, rows]` for `footprint` (flat space) on `mapping`: the smallest odd `n`
/// in `MIN_GRID..=MAX_GRID` whose cells stay within `MAX_CHORD_ERROR_PX` of the exact mapping, else
/// `MAX_GRID`. Both sides use the same `n`.
///
/// # Errors
/// [`MaterializeError::BeyondHorizon`] when part of the footprint has no page image.
pub fn grid_for(mapping: &SurfaceMapping, footprint: &[[f32; 2]; 4]) -> Result<[usize; 2], MaterializeError> {
    Ok(grid_and_points(mapping, footprint)?.0)
}

/// [`grid_for`] plus the chosen grid's points (so `materialize` samples once).
fn grid_and_points(mapping: &SurfaceMapping, footprint: &[[f32; 2]; 4]) -> Result<([usize; 2], Vec<[f32; 2]>), MaterializeError> {
    let mut n = MIN_GRID;
    loop {
        let points = grid_points(mapping, footprint, n)?;
        if n >= MAX_GRID || max_chord_error(mapping, footprint, n, &points)? <= MAX_CHORD_ERROR_PX {
            return Ok(([n, n], points));
        }
        n += 2;
    }
}

/// The page placement of `binding` WITHOUT warping: centre = the surface image of `(u, v)`,
/// rotation and scale copied. This is a warp-disabled layer's placement and the `transform` of a
/// materialized one.
///
/// # Errors
/// [`MaterializeError::NonFinite`] for a non-finite binding; [`MaterializeError::BeyondHorizon`]
/// when `(u, v)` has no page image.
pub fn flat_transform(binding: &SurfaceBindingRec, mapping: &SurfaceMapping) -> Result<TransformRec, MaterializeError> {
    if ![binding.u, binding.v, binding.rotation, binding.scale].iter().all(|v| v.is_finite()) {
        return Err(MaterializeError::NonFinite);
    }
    let [cx, cy] = mapping.forward([binding.u, binding.v]).ok_or(MaterializeError::BeyondHorizon)?;
    Ok(TransformRec { cx, cy, rotation: binding.rotation, scale: binding.scale })
}

/// The page placement a layer of `size_px` bound by `binding` to `mapping` must carry: the
/// [`flat_transform`] alone (no mesh) when `binding.warp_disabled`, else the warped
/// [`materialize`] result. The ONE owner of that split: the doc, the typing editor's live preview
/// and the PS drag preview all call it.
///
/// # Errors
/// As [`flat_transform`] / [`materialize`].
pub fn placement_of(binding: &SurfaceBindingRec, mapping: &SurfaceMapping, size_px: [usize; 2]) -> Result<(TransformRec, Option<DeformRec>), MaterializeError> {
    if binding.warp_disabled {
        Ok((flat_transform(binding, mapping)?, None))
    } else {
        materialize(binding, mapping, size_px).map(|(transform, deform)| (transform, Some(deform)))
    }
}

/// The materialized page geometry of an image of `size_px` bound by `binding` to `mapping`: the
/// [`flat_transform`] and the deform mesh of [`grid_for`] density sampled through the exact
/// mapping. `binding.warp_disabled` is NOT consulted here (the caller places a warp-disabled layer
/// with [`flat_transform`] alone).
///
/// # Errors
/// As [`flat_transform`]; [`MaterializeError::BeyondHorizon`] when any part of the footprint has no
/// page image.
pub fn materialize(binding: &SurfaceBindingRec, mapping: &SurfaceMapping, size_px: [usize; 2]) -> Result<(TransformRec, DeformRec), MaterializeError> {
    let transform = flat_transform(binding, mapping)?;
    let footprint = footprint_uv(binding, size_px);
    let ([cols, rows], points_px) = grid_and_points(mapping, &footprint)?;
    Ok((transform, DeformRec { cols, rows, points_px }))
}
