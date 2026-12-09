/*
File: crates/ms-widgets/src/tiled_image/deform.rs

Purpose:
The triangulation a mesh-deformed image (or one tile of it) is drawn with. A deformed image maps
its full-image UV square through a caller-supplied sampler (a bilinear control grid in the
callers); a tiled image draws each tile as its own sub-mesh over the tile's UV sub-range, so the
sub-range must be subdivided densely enough to follow the deform.

Key items:
- `DeformSubdivision`: the two vertex-placement rules the application uses (the PS editor's
  uniform rule, the typing tab's control-line rule)
- `DeformPatch`: the row-major vertex grid of one UV sub-range, its patch-local UV and triangles
- `control_line_index`: which control line an exact control-line parameter is, for samplers that
  must return control points bit-exactly
- `MAX_PATCH_VERTICES`: the vertex cap that keeps absurd inputs from allocating

Notes:
Pure data, no egui, thread-safe: the PS editor's CPU composite rasterizes the same patches the
canvas draws. The float formulas are copied operation for operation from the code they replace
(the PS editor's former private `DeformPatch`, `ms-tab-typing` `mesh_geometry.rs`); the tests pin them.
*/

/// The most vertices one [`DeformPatch`] may hold (2^20). A deform grid has a few dozen points per
/// side, so real patches stay far below it; the cap keeps a corrupt density or count from
/// allocating without bound and keeps every vertex index inside egui's `u32` mesh indices.
pub const MAX_PATCH_VERTICES: usize = 1 << 20;

/// How a UV sub-range of a deformed image is subdivided into vertices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeformSubdivision {
    /// `ceil(density * range) + 1` evenly spaced vertices per side (at least 2), `density` =
    /// `[columns, rows]` of the deform grid. The PS editor's rule, shared with its CPU composite:
    /// a whole-image range has one more vertex per side than the deform grid has points.
    Uniform {
        /// Per-axis density, `[horizontal, vertical]`; each must be at least 1.
        density: [usize; 2],
    },
    /// A vertex on every control line `k / (count - 1)` strictly inside the range, plus the two
    /// range ends. The typing tab's rule: a whole-image range is exactly the `count` control grid,
    /// so a one-tile image draws its control points as vertices.
    ControlLines {
        /// Control points per axis, `[columns, rows]`; each must be at least 2.
        counts: [usize; 2],
    },
}

/// The triangulated vertex grid of one full-image UV sub-range `u_range x v_range` of a deformed
/// image: `cols x rows` vertices (row-major, both at least 2), each the sampler's point for its
/// full-image UV. Every cell is two triangles ([`DeformPatch::triangles`]); inside a triangle the
/// image UV is linear in output space, which is how the GPU maps the texture.
#[derive(Clone, Debug, PartialEq)]
pub struct DeformPatch {
    /// Vertex columns (`>= 2`).
    cols: usize,
    /// Vertex rows (`>= 2`).
    rows: usize,
    /// Row-major `(sampled point, full-image uv)` of every vertex.
    vertices: Vec<([f32; 2], [f32; 2])>,
    /// Patch-local u of every vertex column (`0.0` first, `1.0` last).
    local_u: Vec<f32>,
    /// Patch-local v of every vertex row (`0.0` first, `1.0` last).
    local_v: Vec<f32>,
}

/// One axis of a patch: the full-image parameter of every vertex line and its patch-local twin.
struct AxisLines {
    full: Vec<f32>,
    local: Vec<f32>,
}

impl DeformPatch {
    /// The patch over the full-image UV range `u_range x v_range` (`[start, end]` each), placing
    /// vertices by `subdivision` and asking `sample(u, v)` for each vertex's point (row-major,
    /// rows outer). `sample` gets the exact full-image parameters, so a whole-range
    /// `ControlLines` patch asks for exactly `k as f32 / (count - 1) as f32`.
    ///
    /// `None` (nothing to draw) when a density is 0, a count is below 2, a range is non-finite or
    /// empty (`start >= end`), or the patch would exceed [`MAX_PATCH_VERTICES`].
    #[must_use]
    pub fn new(subdivision: DeformSubdivision, u_range: [f32; 2], v_range: [f32; 2], sample: impl Fn(f32, f32) -> [f32; 2]) -> Option<Self> {
        let (u, v) = match subdivision {
            DeformSubdivision::Uniform { density } => (uniform_axis(density[0], u_range)?, uniform_axis(density[1], v_range)?),
            DeformSubdivision::ControlLines { counts } => (control_axis(counts[0], u_range)?, control_axis(counts[1], v_range)?),
        };
        let (cols, rows) = (u.full.len(), v.full.len());
        let total = cols.checked_mul(rows).filter(|total| *total <= MAX_PATCH_VERTICES)?;
        let mut vertices = Vec::with_capacity(total);
        for &vv in &v.full {
            for &uu in &u.full {
                vertices.push((sample(uu, vv), [uu, vv]));
            }
        }
        Some(Self { cols, rows, vertices, local_u: u.local, local_v: v.local })
    }

    /// Vertex columns (at least 2).
    #[must_use]
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Vertex rows (at least 2).
    #[must_use]
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Row-major `(sampled point, full-image uv)` of every vertex; `cols * rows` entries.
    #[must_use]
    pub fn vertices(&self) -> &[([f32; 2], [f32; 2])] {
        &self.vertices
    }

    /// Patch-local UV of vertex `index`: `[0, 1]^2` over the patch, i.e. the UV inside the tile
    /// texture that holds exactly this sub-range. `None` when `index` is out of range.
    #[must_use]
    pub fn local_uv(&self, index: usize) -> Option<[f32; 2]> {
        let u = self.local_u.get(index % self.cols)?;
        let v = self.local_v.get(index / self.cols)?;
        Some([*u, *v])
    }

    /// The two triangles of every cell as vertex indices, in draw order (cells row-major; per cell
    /// `[top-left, top-right, bottom-left]` then `[bottom-left, top-right, bottom-right]`).
    pub fn triangles(&self) -> impl Iterator<Item = [usize; 3]> + '_ {
        (0..self.rows - 1).flat_map(move |ir| {
            (0..self.cols - 1).flat_map(move |ic| {
                let i0 = ir * self.cols + ic;
                let i2 = (ir + 1) * self.cols + ic;
                [[i0, i0 + 1, i2], [i2, i0 + 1, i2 + 1]]
            })
        })
    }
}

/// The control-line index `k` when `t` is exactly `k as f32 / (count - 1) as f32` (the parameter
/// [`DeformSubdivision::ControlLines`] passes for control line `k`), else `None`. A sampler whose
/// interpolation is not exact on control lines (a bilinear `a + (b - a) * t` may land one ULP off
/// the control point) uses it to return control point `k` itself, which keeps a one-tile patch
/// bit-identical to drawing the control grid directly. `None` for `count < 2` or a count above
/// [`MAX_PATCH_VERTICES`].
#[must_use]
pub fn control_line_index(t: f32, count: usize) -> Option<usize> {
    if !(2..=MAX_PATCH_VERTICES).contains(&count) {
        return None;
    }
    let denom = index_to_f32(count - 1);
    let k = (t * denom).round();
    if k.is_nan() || k < 0.0 || k > denom {
        return None;
    }
    // `k` is integral, finite and inside `0..=count - 1` (at most 2^20) here, so the cast is exact.
    let k = k as usize;
    (index_to_f32(k) / denom == t).then_some(k)
}

/// `ceil(density * span) + 1` evenly spaced lines over `range` (the PS editor's formula).
fn uniform_axis(density: usize, range: [f32; 2]) -> Option<AxisLines> {
    if density == 0 || !valid_range(range) {
        return None;
    }
    let cells = (index_to_f32(density) * (range[1] - range[0])).ceil();
    // Rejects NaN, infinity and absurd densities before the cast.
    if !cells.is_finite() || cells > index_to_f32(MAX_PATCH_VERTICES) {
        return None;
    }
    // `cells` is integral and inside `0..=MAX_PATCH_VERTICES` here, so the cast is exact; `.max(1)`
    // keeps the PS rule for a range so thin the product rounds to zero.
    let count = (cells as usize).max(1) + 1;
    let last = index_to_f32(count - 1);
    let local: Vec<f32> = (0..count).map(|i| index_to_f32(i) / last).collect();
    let full = local.iter().map(|&t| lerp(range[0], range[1], t)).collect();
    Some(AxisLines { full, local })
}

/// The range ends plus every control line `k / (count - 1)` strictly inside the range.
fn control_axis(count: usize, range: [f32; 2]) -> Option<AxisLines> {
    if !(2..=MAX_PATCH_VERTICES).contains(&count) || !valid_range(range) {
        return None;
    }
    let denom = index_to_f32(count - 1);
    let mut full = vec![range[0]];
    full.extend((0..count).map(|k| index_to_f32(k) / denom).filter(|&t| t > range[0] && t < range[1]));
    full.push(range[1]);
    let span = range[1] - range[0];
    let last = full.len() - 1;
    // The ends are pinned to exactly 0 and 1 so neighbouring tiles' seam vertices share a texel
    // edge; interior lines are the parameter's position inside the range.
    let local = full
        .iter()
        .enumerate()
        .map(|(i, &t)| match i {
            0 => 0.0,
            i if i == last => 1.0,
            _ => (t - range[0]) / span,
        })
        .collect();
    Some(AxisLines { full, local })
}

/// A finite, non-empty `[start, end]` range.
fn valid_range(range: [f32; 2]) -> bool {
    range[0].is_finite() && range[1].is_finite() && range[0] < range[1]
}

/// `a + (b - a) * t`, the PS editor's interpolation order.
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// A vertex index or count as `f32`. Every value passed here is at most [`MAX_PATCH_VERTICES`]
/// (2^20) or a deform density checked against it right after, far below 2^24, so the conversion is
/// exact; it is the plain `as` the replaced code used, which keeps the formulas bit-identical.
fn index_to_f32(value: usize) -> f32 {
    value as f32
}
