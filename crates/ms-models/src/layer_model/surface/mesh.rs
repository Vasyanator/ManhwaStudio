/*
File: crates/ms-models/src/layer_model/surface/mesh.rs

Purpose:
The math of the GRID (mesh) mapping of a transformation layer («Сетка»): a lattice of `cols × rows`
page-px handles through which the flat rectangle of `uv_size` is interpolated smoothly. Pure: no I/O,
no logging.

Key items:
- `MeshMapping` — forward `(u, v) -> px`, inverse (Newton), Jacobian, validity (fold-free rule).
- `coons_interior` — the derived interior of a lattice whose interior handles are not free.
- `sample_lattice` — a lattice of a given size sampled through any forward map (mode switch, count
  change).
- `densify_flat` — a flat polygon subdivided so its mesh image follows the curved edges.
- The named constants of the rules below.

Interpolation: uniform Catmull-Rom along each lattice row, then along the column of the row results
(a tensor product: every step is linear in the handles). The curve passes through every handle (the
boundary through the boundary handles); an end tangent is the second-order one-sided difference of
the three end handles (the end chord with only two, so a 2 × 2 lattice is exactly bilinear). Beyond the lattice the curve continues
along its end tangent (linear, C1), up to the horizon: normalized `(u / W, v / H)` outside
`[-MAX_OUT_OF_BOUNDS_UV, 1 + MAX_OUT_OF_BOUNDS_UV]` has no image (the same slack the deform meshes
allow), so a bound layer cannot reach arbitrarily far beyond the surface.

Fold rule: a lattice is usable iff the Jacobian determinant keeps one strict sign at
`MESH_FOLD_SAMPLES_PER_CELL` samples per cell side over the whole lattice AND its boundary curve
(densified the same way) is a simple polygon; with both, the map of the rectangle is one-to-one.
The interior handles of a lattice with `interior == false` come from `coons_interior` (the discrete
Coons patch of the boundary handles: the boundary Catmull-Rom curves sampled at the lattice
parameters ARE the boundary handles).

Evaluation runs in f64 on stack arrays (`MESH_MAX_SIDE` bounds every lattice side), so the hot
materialization loop allocates nothing.
*/

use crate::layer_model::geometry::MAX_OUT_OF_BOUNDS_UV;

use super::geometry::validate_outline;
use super::mapping::MappingError;

/// Fewest handles per lattice side.
pub const MESH_MIN_SIDE: usize = 2;
/// Most handles per lattice side.
pub const MESH_MAX_SIDE: usize = 9;
/// Samples per cell side at which the fold rule checks the Jacobian determinant (and at which the
/// lattice boundary is densified for its simplicity check).
pub const MESH_FOLD_SAMPLES_PER_CELL: usize = 4;
/// Smallest |Jacobian determinant| (page px² per lattice cell²) a usable lattice keeps everywhere:
/// below it a cell is collapsed.
pub const MESH_MIN_JACOBIAN_DET_PX2: f64 = 1e-3;
/// Page-px residual at which the inverse's Newton iteration has converged.
pub const MESH_INVERSE_TOLERANCE_PX: f64 = 1e-3;
/// Iteration cap of the inverse's Newton iteration (no convergence: no preimage).
pub const MESH_INVERSE_MAX_ITERATIONS: usize = 40;
/// Samples per cell side of the coarse lattice search that seeds the inverse.
pub const MESH_INVERSE_SEED_SAMPLES_PER_CELL: usize = 4;
/// Samples per lattice cell (along the larger axis an edge crosses) of a densified outline edge.
pub const MESH_OUTLINE_SAMPLES_PER_CELL: usize = 4;
/// Most pieces one densified outline edge is cut into (an edge crosses at most the whole lattice
/// plus the horizon slack; this only bounds a degenerate input).
const MESH_OUTLINE_MAX_PIECES: usize = 1024;

/// The usable grid mapping of a transformation layer (validated by [`MeshMapping::new`]).
#[derive(Debug, Clone, PartialEq)]
pub struct MeshMapping {
    cols: usize,
    rows: usize,
    /// Row-major lattice, page px (f64 for the evaluation).
    points: Vec<[f64; 2]>,
    uv_size: [f32; 2],
}

/// A value and its derivative along one Catmull-Rom curve (page px, per lattice step).
type ValueAndSlope = ([f64; 2], [f64; 2]);

/// The tangent of a uniform Catmull-Rom curve through `values` at handle `i`. Inner handles: the
/// central difference. End handles: the second-order one-sided difference
/// (`(-3 P_0 + 4 P_1 - P_2) / 2`, the phantom point `P_-1 = 3 P_0 - 3 P_1 + P_2` that continues the
/// parabola through the three end handles), or the end chord when the curve has only two handles
/// (so a 2 × 2 lattice is exactly bilinear).
fn tangent(values: &[[f64; 2]], i: usize) -> [f64; 2] {
    let n = values.len();
    let half = |a: [f64; 2], b: [f64; 2]| [(b[0] - a[0]) * 0.5, (b[1] - a[1]) * 0.5];
    if n == 2 {
        return [values[1][0] - values[0][0], values[1][1] - values[0][1]];
    }
    let one_sided = |p0: [f64; 2], p1: [f64; 2], p2: [f64; 2]| [(-3.0 * p0[0] + 4.0 * p1[0] - p2[0]) * 0.5, (-3.0 * p0[1] + 4.0 * p1[1] - p2[1]) * 0.5];
    if i == 0 {
        one_sided(values[0], values[1], values[2])
    } else if i + 1 == n {
        let m = one_sided(values[n - 1], values[n - 2], values[n - 3]);
        [-m[0], -m[1]]
    } else {
        half(values[i - 1], values[i + 1])
    }
}

/// The point and slope of the Catmull-Rom curve through `values` (at least two) at parameter `s`
/// (handle index units: handle `i` at `s = i`); beyond the ends the curve continues linearly along
/// its end tangent. Also the per-side curve of a contour grid (`contour.rs`).
pub(super) fn curve(values: &[[f64; 2]], s: f64) -> ValueAndSlope {
    let n = values.len();
    // A lattice or contour side has at most a few handles: the conversion is exact.
    let last = (n - 1) as f64;
    if s < 0.0 {
        let m = tangent(values, 0);
        return ([values[0][0] + s * m[0], values[0][1] + s * m[1]], m);
    }
    if s > last {
        let m = tangent(values, n - 1);
        let d = s - last;
        return ([values[n - 1][0] + d * m[0], values[n - 1][1] + d * m[1]], m);
    }
    // `s` is in `[0, n - 1]`: its floor is a valid handle index; the last segment takes `s = n - 1`.
    let i = (s.floor() as usize).min(n - 2);
    let t = s - i as f64;
    let (p0, p1) = (values[i], values[i + 1]);
    let (m0, m1) = (tangent(values, i), tangent(values, i + 1));
    let (t2, t3) = (t * t, t * t * t);
    let (h00, h10, h01, h11) = (2.0 * t3 - 3.0 * t2 + 1.0, t3 - 2.0 * t2 + t, -2.0 * t3 + 3.0 * t2, t3 - t2);
    let (d00, d10, d01, d11) = (6.0 * t2 - 6.0 * t, 3.0 * t2 - 4.0 * t + 1.0, -6.0 * t2 + 6.0 * t, 3.0 * t2 - 2.0 * t);
    let mix = |a: f64, b: f64, c: f64, d: f64, k: usize| a * p0[k] + b * m0[k] + c * p1[k] + d * m1[k];
    ([mix(h00, h10, h01, h11, 0), mix(h00, h10, h01, h11, 1)], [mix(d00, d10, d01, d11, 0), mix(d00, d10, d01, d11, 1)])
}

/// Point and partial derivatives (per lattice step along `s` = columns and `t` = rows) of the
/// tensor-product surface through a row-major lattice at `(s, t)`.
fn surface_eval(points: &[[f64; 2]], cols: usize, rows: usize, s: f64, t: f64) -> ([f64; 2], [f64; 2], [f64; 2]) {
    let mut row_values = [[0.0_f64; 2]; MESH_MAX_SIDE];
    let mut row_slopes = [[0.0_f64; 2]; MESH_MAX_SIDE];
    for row in 0..rows {
        let (value, slope) = curve(&points[row * cols..(row + 1) * cols], s);
        row_values[row] = value;
        row_slopes[row] = slope;
    }
    let (point, d_dt) = curve(&row_values[..rows], t);
    // The column operator is linear in the row results, so it maps the row slopes to d/ds.
    let (d_ds, _) = curve(&row_slopes[..rows], t);
    (point, d_ds, d_dt)
}

/// Checks a lattice's shape: both sides in `MESH_MIN_SIDE..=MESH_MAX_SIDE`, `cols * rows` points.
///
/// # Errors
/// [`MappingError::LatticeSize`].
pub fn check_lattice_size(cols: usize, rows: usize, points: usize) -> Result<(), MappingError> {
    let side_ok = |n: usize| (MESH_MIN_SIDE..=MESH_MAX_SIDE).contains(&n);
    if side_ok(cols) && side_ok(rows) && cols.checked_mul(rows) == Some(points) { Ok(()) } else { Err(MappingError::LatticeSize) }
}

impl MeshMapping {
    /// The usable grid mapping of lattice `points_px` (row-major, `cols × rows`, page px) over the
    /// flat rectangle of `uv_size`.
    ///
    /// # Errors
    /// [`MappingError::LatticeSize`] for a bad lattice shape, [`MappingError::NonFinite`],
    /// [`MappingError::InvalidUvSize`], and [`MappingError::Folded`] when the fold rule (file
    /// header) fails.
    pub fn new(cols: usize, rows: usize, points_px: &[[f32; 2]], uv_size: [f32; 2]) -> Result<Self, MappingError> {
        check_lattice_size(cols, rows, points_px.len())?;
        if points_px.iter().flatten().chain(uv_size.iter()).any(|v| !v.is_finite()) {
            return Err(MappingError::NonFinite);
        }
        if uv_size.iter().any(|side| *side <= 0.0) {
            return Err(MappingError::InvalidUvSize);
        }
        let mapping = Self { cols, rows, points: points_px.iter().map(|p| [f64::from(p[0]), f64::from(p[1])]).collect(), uv_size };
        if !mapping.fold_free() {
            return Err(MappingError::Folded);
        }
        Ok(mapping)
    }

    /// Handles per horizontal side.
    #[must_use]
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Handles per vertical side.
    #[must_use]
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// The flat size `[width, height]` of the surface rectangle.
    #[must_use]
    pub fn uv_size(&self) -> [f32; 2] {
        self.uv_size
    }

    /// The fold rule (file header): one strict Jacobian sign at the dense sample and a simple
    /// densified boundary.
    fn fold_free(&self) -> bool {
        let (cols, rows) = (self.cols, self.rows);
        let samples = |n: usize| (n - 1) * MESH_FOLD_SAMPLES_PER_CELL + 1;
        // Sample counts are tiny: the conversions are exact.
        let step = 1.0 / MESH_FOLD_SAMPLES_PER_CELL as f64;
        let mut sign = 0.0_f64;
        for j in 0..samples(rows) {
            for i in 0..samples(cols) {
                let (_, d_ds, d_dt) = surface_eval(&self.points, cols, rows, i as f64 * step, j as f64 * step);
                let det = d_ds[0] * d_dt[1] - d_ds[1] * d_dt[0];
                if !det.is_finite() || det.abs() <= MESH_MIN_JACOBIAN_DET_PX2 {
                    return false;
                }
                if sign == 0.0 {
                    sign = det.signum();
                } else if det.signum() != sign {
                    return false;
                }
            }
        }
        // The boundary curve, clockwise in parameter space: top, right, bottom, left.
        let (last_s, last_t) = ((cols - 1) as f64, (rows - 1) as f64);
        let mut boundary: Vec<[f32; 2]> = Vec::new();
        let mut push = |s: f64, t: f64| {
            let (p, _, _) = surface_eval(&self.points, cols, rows, s, t);
            // Page coordinates are far inside f32's range: the narrowing is the output precision.
            boundary.push([p[0] as f32, p[1] as f32]);
        };
        for i in 0..samples(cols) - 1 {
            push(i as f64 * step, 0.0);
        }
        for j in 0..samples(rows) - 1 {
            push(last_s, j as f64 * step);
        }
        for i in (1..samples(cols)).rev() {
            push(i as f64 * step, last_t);
        }
        for j in (1..samples(rows)).rev() {
            push(0.0, j as f64 * step);
        }
        validate_outline(&boundary).is_ok()
    }

    /// Normalized `(u / W, v / H)` of `uv` when inside the horizon (file header).
    fn normalized(&self, uv: [f32; 2]) -> Option<[f64; 2]> {
        let a = f64::from(uv[0]) / f64::from(self.uv_size[0]);
        let b = f64::from(uv[1]) / f64::from(self.uv_size[1]);
        let range = -f64::from(MAX_OUT_OF_BOUNDS_UV)..=1.0 + f64::from(MAX_OUT_OF_BOUNDS_UV);
        (range.contains(&a) && range.contains(&b)).then_some([a, b])
    }

    /// Lattice parameters `(s, t)` (handle index units) of normalized `[a, b]`.
    fn lattice_params(&self, [a, b]: [f64; 2]) -> (f64, f64) {
        // Lattice sides are at most `MESH_MAX_SIDE`: the conversions are exact.
        (a * (self.cols - 1) as f64, b * (self.rows - 1) as f64)
    }

    /// The page-px image of flat point `uv`. `None` beyond the horizon (and for a non-finite input).
    #[must_use]
    pub fn forward(&self, uv: [f32; 2]) -> Option<[f32; 2]> {
        let (s, t) = self.lattice_params(self.normalized(uv)?);
        let (p, _, _) = surface_eval(&self.points, self.cols, self.rows, s, t);
        let out = [p[0] as f32, p[1] as f32];
        out.iter().all(|v| v.is_finite()).then_some(out)
    }

    /// The Jacobian of [`Self::forward`] at `uv`: `[[dx/du, dx/dv], [dy/du, dy/dv]]` in page px per
    /// flat unit. `None` where `forward` has no image.
    #[must_use]
    pub fn jacobian(&self, uv: [f32; 2]) -> Option<[[f32; 2]; 2]> {
        let (s, t) = self.lattice_params(self.normalized(uv)?);
        let (_, d_ds, d_dt) = surface_eval(&self.points, self.cols, self.rows, s, t);
        let ku = (self.cols - 1) as f64 / f64::from(self.uv_size[0]);
        let kv = (self.rows - 1) as f64 / f64::from(self.uv_size[1]);
        let out = [[(d_ds[0] * ku) as f32, (d_dt[0] * kv) as f32], [(d_ds[1] * ku) as f32, (d_dt[1] * kv) as f32]];
        out.iter().flatten().all(|v| v.is_finite()).then_some(out)
    }

    /// The flat point whose image is page point `px`: Newton iteration on [`Self::forward`] seeded by
    /// the nearest of a coarse lattice sample (`MESH_INVERSE_SEED_SAMPLES_PER_CELL` per cell side),
    /// halving a step that does not reduce the residual. `None` when it does not converge within
    /// `MESH_INVERSE_MAX_ITERATIONS` to `MESH_INVERSE_TOLERANCE_PX`, or the solution lies beyond the
    /// horizon (or `px` is non-finite).
    #[must_use]
    pub fn inverse(&self, px: [f32; 2]) -> Option<[f32; 2]> {
        if !px[0].is_finite() || !px[1].is_finite() {
            return None;
        }
        let target = [f64::from(px[0]), f64::from(px[1])];
        let (cols, rows) = (self.cols, self.rows);
        let residual = |s: f64, t: f64| {
            let (p, d_ds, d_dt) = surface_eval(&self.points, cols, rows, s, t);
            ([p[0] - target[0], p[1] - target[1]], d_ds, d_dt)
        };
        let norm = |r: [f64; 2]| r[0].hypot(r[1]);
        // Coarse search for the seed.
        let step = 1.0 / MESH_INVERSE_SEED_SAMPLES_PER_CELL as f64;
        let mut seed = (0.0, 0.0, f64::INFINITY);
        for j in 0..=(rows - 1) * MESH_INVERSE_SEED_SAMPLES_PER_CELL {
            for i in 0..=(cols - 1) * MESH_INVERSE_SEED_SAMPLES_PER_CELL {
                let (s, t) = (i as f64 * step, j as f64 * step);
                let distance = norm(residual(s, t).0);
                if distance < seed.2 {
                    seed = (s, t, distance);
                }
            }
        }
        let (mut s, mut t, _) = seed;
        let mut converged = false;
        for _ in 0..MESH_INVERSE_MAX_ITERATIONS {
            let (r, d_ds, d_dt) = residual(s, t);
            let error = norm(r);
            if !error.is_finite() {
                return None;
            }
            if error <= MESH_INVERSE_TOLERANCE_PX {
                converged = true;
                break;
            }
            let det = d_ds[0] * d_dt[1] - d_ds[1] * d_dt[0];
            if !det.is_finite() || det.abs() <= f64::EPSILON {
                return None;
            }
            // Solve J · δ = -r (Cramer).
            let ds = (-r[0] * d_dt[1] + r[1] * d_dt[0]) / det;
            let dt = (-d_ds[0] * r[1] + d_ds[1] * r[0]) / det;
            let mut factor = 1.0;
            let mut accepted = false;
            for _ in 0..8 {
                let (ns, nt) = (s + ds * factor, t + dt * factor);
                if norm(residual(ns, nt).0) < error {
                    (s, t) = (ns, nt);
                    accepted = true;
                    break;
                }
                factor *= 0.5;
            }
            if !accepted {
                // No descent along the Newton direction: a stationary point, not a preimage.
                return None;
            }
        }
        if !converged && norm(residual(s, t).0) > MESH_INVERSE_TOLERANCE_PX {
            return None;
        }
        let a = s / (cols - 1) as f64;
        let b = t / (rows - 1) as f64;
        let uv = [(a * f64::from(self.uv_size[0])) as f32, (b * f64::from(self.uv_size[1])) as f32];
        self.normalized(uv).map(|_| uv)
    }

    /// `polygon` (flat, closed) with every edge subdivided so its pieces span at most
    /// `1 / MESH_OUTLINE_SAMPLES_PER_CELL` of a lattice cell along either axis: the page image of the
    /// result follows the curved image of each straight flat edge. Vertex `0` of the input stays
    /// vertex `0`, and the input vertices keep their order.
    #[must_use]
    pub fn densify_flat(&self, polygon: &[[f32; 2]]) -> Vec<[f32; 2]> {
        let n = polygon.len();
        let cells = [(self.cols - 1) as f32 / self.uv_size[0], (self.rows - 1) as f32 / self.uv_size[1]];
        let mut out = Vec::with_capacity(n.saturating_mul(MESH_OUTLINE_SAMPLES_PER_CELL));
        for i in 0..n {
            let (a, b) = (polygon[i], polygon[(i + 1) % n]);
            let span = ((b[0] - a[0]).abs() * cells[0]).max((b[1] - a[1]).abs() * cells[1]);
            // A float count: clamped into `1..=MESH_OUTLINE_MAX_PIECES` before the conversion, so the
            // cast neither truncates a meaningful value nor overflows (NaN becomes the lower bound).
            let wanted = (span * MESH_OUTLINE_SAMPLES_PER_CELL as f32).ceil();
            let pieces = if wanted.is_finite() { wanted.clamp(1.0, MESH_OUTLINE_MAX_PIECES as f32) as usize } else { 1 };
            for k in 0..pieces {
                let f = k as f32 / pieces as f32;
                out.push([a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f]);
            }
        }
        out
    }
}

/// `points` (row-major `cols × rows`, page px) with every INTERIOR handle replaced by the discrete
/// Coons patch of the boundary handles: at normalized `(a, b) = (i / (cols - 1), j / (rows - 1))`,
/// `(1 - b)·top(i) + b·bottom(i) + (1 - a)·left(j) + a·right(j)` minus the bilinear blend of the four
/// corners. A lattice that is an affine image of a uniform lattice keeps its interior exactly (up to
/// rounding). A lattice of the wrong length, or with no interior, is returned unchanged.
#[must_use]
pub fn coons_interior(cols: usize, rows: usize, points: &[[f32; 2]]) -> Vec<[f32; 2]> {
    let mut out = points.to_vec();
    if cols < 3 || rows < 3 || cols.checked_mul(rows) != Some(points.len()) {
        return out;
    }
    let at = |i: usize, j: usize| points[j * cols + i].map(f64::from);
    let (p00, p10, p01, p11) = (at(0, 0), at(cols - 1, 0), at(0, rows - 1), at(cols - 1, rows - 1));
    for j in 1..rows - 1 {
        for i in 1..cols - 1 {
            // Lattice sides are at most `MESH_MAX_SIDE`: the conversions are exact.
            let a = i as f64 / (cols - 1) as f64;
            let b = j as f64 / (rows - 1) as f64;
            let (top, bottom, left, right) = (at(i, 0), at(i, rows - 1), at(0, j), at(cols - 1, j));
            let blend = |k: usize| {
                (1.0 - b) * top[k] + b * bottom[k] + (1.0 - a) * left[k] + a * right[k]
                    - ((1.0 - a) * (1.0 - b) * p00[k] + a * (1.0 - b) * p10[k] + (1.0 - a) * b * p01[k] + a * b * p11[k])
            };
            out[j * cols + i] = [blend(0) as f32, blend(1) as f32];
        }
    }
    out
}

/// A `cols × rows` lattice (row-major, page px) sampled through `forward` (any flat -> page map over
/// the rectangle of `uv_size`) at uniform flat parameters; the corner samples are taken at exactly
/// `(0, 0)`, `(W, 0)`, `(W, H)`, `(0, H)`. `None` when a sample has no image.
#[must_use]
pub fn sample_lattice(cols: usize, rows: usize, uv_size: [f32; 2], forward: impl Fn([f32; 2]) -> Option<[f32; 2]>) -> Option<Vec<[f32; 2]>> {
    let param = |k: usize, n: usize, side: f32| if k + 1 == n { side } else { k as f32 / (n - 1) as f32 * side };
    let mut out = Vec::with_capacity(cols.saturating_mul(rows));
    for j in 0..rows {
        for i in 0..cols {
            out.push(forward([param(i, cols, uv_size[0]), param(j, rows, uv_size[1])])?);
        }
    }
    Some(out)
}
