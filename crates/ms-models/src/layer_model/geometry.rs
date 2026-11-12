/*
File: layer_model/geometry.rs

Purpose:
The one owner of a layer's EFFECTIVE page-space geometry, derived from its canonical
`TransformRec` (centre-anchored affine placement, rotation in radians) and optional `DeformRec`
(cols×rows control points in page pixels): the affine footprint quad, the default (un-deformed)
quad in page UV and its projective expansion into a mesh, the homography / bilinear point of a quad,
the effective deform mesh (the stored mesh verbatim, else the 2×2 affine quad), the bilinear mesh
sampler and the mesh's axis-aligned bounds. GUI-free and pure: no egui, no I/O, no logging.

Key items:
- `affine_footprint_quad` — the four corners of the placed image, row-major TL, TR, BL, BR.
- `footprint_quad_uv` — the same quad in page UV, clockwise TL, TR, BR, BL, clamped to the caller's
  out-of-page allowance (the quad a default overlay mesh is expanded from).
- `projective_quad_point` / `bilinear_quad_point` — a point of a clockwise quad (homography with a
  bilinear fallback for a degenerate one); `projective_mesh_points` — a quad expanded to a grid.
- `QuadHomography` — the one unit-square -> quad homography (coefficients, denominator, unclamped
  point); `projective_quad_point` and the transformation-layer mapping (`surface::mapping`) use it.
- `effective_mesh` — the mesh every renderer draws a layer through.
- `MeshGrid` — a validated borrowed view of a control-point grid; `MeshGrid::sample` is THE bilinear
  sampler (`sample_mesh_page_px` is its `DeformRec` shorthand).
- `mesh_bounds` — axis-aligned bounds of a mesh's control points.
- `DEFORM_EDIT_GRID` / `MAX_OUT_OF_BOUNDS_UV` — the one definition of the deform edit-grid density
  and of the out-of-page UV allowance, shared by the typing tab and the legacy overlay codec.

Notes:
Callers own every policy on top of this geometry and pass it in as values: the typing runtime's page
clamp (`TypingOverlayDeformMesh`), its centre clamp, scale floor and sub-EPSILON angle skip (applied
to the `TransformRec` they pass), the out-of-page UV allowance, the mesh density, the PS editor's AABB
hit outline for a deformed text layer, the coordinate space a sampled point is converted to. The two
shared VALUES of those policies (edit-grid density, out-of-page allowance) are defined here once so
the crates cannot drift; the functions still take them as parameters.
Mesh density is an EDIT-mode property, not a storage property: a stored mesh of any valid density
(`cols, rows >= 2`) is drawn, sampled and exported as stored; only entering a layer's own transform
mode resamples it to `DEFORM_EDIT_GRID`. The
arithmetic is pinned bit-exactly by tests here and next to each caller; the float evaluation order
is the one of the persisted / exported default overlay mesh, so change it only together with those
pins (here, `mesh_geometry.rs`, `mask.rs`, `text_payload.rs` tests).
The default mesh of an un-deformed text overlay is `projective_mesh_points(footprint_quad_uv(..))`; a
legacy `transform_uv` quad expands the same way. `effective_mesh` returns a stored deform verbatim
(never resampled or clamped).

Not second owners (they stay with their tab and describe the same footprint within float rounding):
the typing overlay quad drawn on the canvas (`mesh_geometry::default_overlay_quad_scene`: display
math in SCENE space, zoom inside the arithmetic) and the PS editor's `PsTextLayer::world_corners`
(the clockwise outline of its hit-tests and affine draw, in the PS camera's types).
*/

use super::manifest::{DeformRec, TransformRec};

/// Control-point grid `[cols, rows]` a deform mesh is CREATED and EDITED at: the default overlay
/// mesh, the legacy `transform_uv` expansion and the resample on entering a layer's own transform
/// mode. Never a storage constraint: a stored mesh of another valid density is drawn and exported
/// as stored.
pub const DEFORM_EDIT_GRID: [usize; 2] = [13, 13];

/// Out-of-page slack in page UV: a layer's control points and footprint may reach
/// `[-MAX_OUT_OF_BOUNDS_UV, 1 + MAX_OUT_OF_BOUNDS_UV]` of each page side (overlays may sit partly
/// off the page).
pub const MAX_OUT_OF_BOUNDS_UV: f32 = 0.90;

/// The four corners of an image of `size_px` (`[width, height]` image pixels) placed by
/// `transform`, in PAGE pixels, ordered row-major TL, TR, BL, BR (the control-point order of a 2×2
/// `DeformRec`). The image is centred on `(cx, cy)`, scaled by `scale`, then rotated by `rotation`
/// RADIANS about the centre (y-down, so a positive angle turns clockwise on screen); a rotation of
/// exactly zero is not applied at all. No clamp: a corner may lie off the page.
#[must_use]
pub fn affine_footprint_quad(transform: &TransformRec, size_px: [usize; 2]) -> [[f32; 2]; 4] {
    let (cx, cy) = (transform.cx, transform.cy);
    // Image dimensions are far below f32's 2^24 integer-exact range, so `usize as f32` is lossless.
    let half_w = size_px[0] as f32 * transform.scale * 0.5;
    let half_h = size_px[1] as f32 * transform.scale * 0.5;
    let rect = [
        [cx - half_w, cy - half_h],
        [cx + half_w, cy - half_h],
        [cx - half_w, cy + half_h],
        [cx + half_w, cy + half_h],
    ];
    if transform.rotation == 0.0 {
        return rect;
    }
    let (sin, cos) = transform.rotation.sin_cos();
    // Rotate the axis-aligned corners about the centre, re-deriving each offset from the rounded
    // corner (`corner - centre`) and keeping `c + dx*cos - dy*sin` left-associative: this evaluation
    // order is the persisted default overlay mesh's, pinned bit-exactly by the tests.
    rect.map(|corner| {
        let dx = corner[0] - cx;
        let dy = corner[1] - cy;
        [cx + dx * cos - dy * sin, cy + dx * sin + dy * cos]
    })
}

/// The [`affine_footprint_quad`] in page UV, CLOCKWISE TL, TR, BR, BL (the corner order of
/// [`projective_quad_point`]): each corner divided by the page side (`page_size` px, a zero side
/// counted as 1) and clamped to `[-max_out_of_bounds_uv, 1 + max_out_of_bounds_uv]`. This is the
/// quad an un-deformed layer's default mesh is expanded from ([`projective_mesh_points`]).
#[must_use]
pub fn footprint_quad_uv(transform: &TransformRec, size_px: [usize; 2], page_size: [usize; 2], max_out_of_bounds_uv: f32) -> [[f32; 2]; 4] {
    // Page sides are far below 2^24, so `usize as f32` is lossless.
    let page_w = page_size[0].max(1) as f32;
    let page_h = page_size[1].max(1) as f32;
    let (min, max) = (-max_out_of_bounds_uv, 1.0 + max_out_of_bounds_uv);
    let quad = affine_footprint_quad(transform, size_px);
    [quad[0], quad[1], quad[3], quad[2]].map(|p| [(p[0] / page_w).clamp(min, max), (p[1] / page_h).clamp(min, max)])
}

/// Bilinear point of a CLOCKWISE quad (TL, TR, BR, BL) at `(tu, tv)`, each clamped to `[0, 1]`.
#[must_use]
pub fn bilinear_quad_point(quad: [[f32; 2]; 4], tu: f32, tv: f32) -> [f32; 2] {
    let t = tu.clamp(0.0, 1.0);
    let v = tv.clamp(0.0, 1.0);
    let top_u = quad[0][0] + (quad[1][0] - quad[0][0]) * t;
    let top_v = quad[0][1] + (quad[1][1] - quad[0][1]) * t;
    let bot_u = quad[3][0] + (quad[2][0] - quad[3][0]) * t;
    let bot_v = quad[3][1] + (quad[2][1] - quad[3][1]) * t;
    [top_u + (bot_u - top_u) * v, top_v + (bot_v - top_v) * v]
}

/// The homography (perspective-correct) point of a CLOCKWISE quad (TL, TR, BR, BL) at `(tu, tv)`,
/// each clamped to `[0, 1]`: the unit square's corners map exactly onto the quad's. Falls back to
/// [`bilinear_quad_point`] when the quad is degenerate (`|det| <= 1e-6`) or the point lies on the
/// homography's horizon (`|denominator| <= 1e-6`). Space-agnostic (page px or UV).
#[must_use]
pub fn projective_quad_point(quad: [[f32; 2]; 4], tu: f32, tv: f32) -> [f32; 2] {
    let Some(homography) = QuadHomography::of_quad(quad) else {
        return bilinear_quad_point(quad, tu, tv);
    };
    let u = tu.clamp(0.0, 1.0);
    let v = tv.clamp(0.0, 1.0);
    homography.point(u, v).unwrap_or_else(|| bilinear_quad_point(quad, u, v))
}

/// The projective map of the unit square onto a CLOCKWISE quad (TL, TR, BR, BL): `(0,0)`, `(1,0)`,
/// `(1,1)`, `(0,1)` go to the four corners exactly. The ONE homography of the crate: the default
/// overlay mesh ([`projective_quad_point`]) and the transformation-layer mapping
/// (`surface::mapping::Homography`) are both built on it.
///
/// `point(u, v) = ((a·u + b·v + c) / w, (d·u + e·v + f) / w)` with `w = g·u + h·v + 1`. Space-agnostic
/// (page px or UV). The float evaluation order is pinned bit-exactly by the default-mesh tests.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuadHomography {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
    g: f32,
    h: f32,
}

impl QuadHomography {
    /// The homography of `quad` (clockwise TL, TR, BR, BL). `None` when the quad is degenerate for
    /// this construction (`|det| <= 1e-6`, e.g. a quad collapsed onto a line).
    #[must_use]
    pub fn of_quad(quad: [[f32; 2]; 4]) -> Option<Self> {
        let [p0, p1, p2, p3] = quad;

        let a1 = p2[0] - p1[0];
        let b1 = p2[0] - p3[0];
        let c1 = p1[0] + p3[0] - p0[0] - p2[0];
        let a2 = p2[1] - p1[1];
        let b2 = p2[1] - p3[1];
        let c2 = p1[1] + p3[1] - p0[1] - p2[1];
        let det = a1 * b2 - a2 * b1;

        if det.abs() <= 1e-6 {
            return None;
        }

        let g = (c1 * b2 - c2 * b1) / det;
        let h = (a1 * c2 - a2 * c1) / det;

        Some(Self {
            a: p1[0] * (g + 1.0) - p0[0],
            b: p3[0] * (h + 1.0) - p0[0],
            c: p0[0],
            d: p1[1] * (g + 1.0) - p0[1],
            e: p3[1] * (h + 1.0) - p0[1],
            f: p0[1],
            g,
            h,
        })
    }

    /// The projective denominator `w = g·u + h·v + 1` at unit-square parameter `(u, v)`. Positive on
    /// the quad's own side of the horizon (it is 1 at `(0, 0)` and positive at every corner of a
    /// convex quad); zero on the horizon, negative beyond it.
    #[must_use]
    pub fn denominator(&self, u: f32, v: f32) -> f32 {
        self.g * u + self.h * v + 1.0
    }

    /// The UNCLAMPED image of unit-square parameter `(u, v)`. `None` on the horizon
    /// (`|w| <= 1e-6`); a point beyond the horizon (`w < 0`) is returned as computed, so a caller that
    /// needs the quad's side checks [`Self::denominator`] first.
    #[must_use]
    pub fn point(&self, u: f32, v: f32) -> Option<[f32; 2]> {
        let denom = self.denominator(u, v);
        if denom.abs() <= 1e-6 {
            return None;
        }
        Some([(self.a * u + self.b * v + self.c) / denom, (self.d * u + self.e * v + self.f) / denom])
    }

    /// The row-major 3×3 matrix `[[a, b, c], [d, e, f], [g, h, 1]]` mapping homogeneous `(u, v, 1)`.
    #[must_use]
    pub fn matrix(&self) -> [[f32; 3]; 3] {
        [[self.a, self.b, self.c], [self.d, self.e, self.f], [self.g, self.h, 1.0]]
    }
}

/// A CLOCKWISE quad (TL, TR, BR, BL) expanded into a `cols × rows` grid of control points, row-major,
/// each the [`projective_quad_point`] at `(col / (cols - 1), row / (rows - 1))`, in the quad's own
/// space (unclamped). `None` when `cols < 2` or `rows < 2`.
#[must_use]
pub fn projective_mesh_points(quad: [[f32; 2]; 4], cols: usize, rows: usize) -> Option<Vec<[f32; 2]>> {
    if cols < 2 || rows < 2 {
        return None;
    }
    let mut points = Vec::with_capacity(cols.saturating_mul(rows));
    for row in 0..rows {
        // Grid counts are tiny (13 in the app); `usize as f32` is exact below 2^24.
        let tv = row as f32 / (rows - 1) as f32;
        for col in 0..cols {
            let tu = col as f32 / (cols - 1) as f32;
            points.push(projective_quad_point(quad, tu, tv));
        }
    }
    Some(points)
}

/// The mesh a layer is drawn through: `deform` cloned VERBATIM when present (never resampled,
/// never clamped, not validated — a malformed stored mesh is the caller's to reject, e.g. through
/// [`MeshGrid::of`]), else the 2×2 [`affine_footprint_quad`] of `transform` over `size_px`.
#[must_use]
pub fn effective_mesh(transform: &TransformRec, deform: Option<&DeformRec>, size_px: [usize; 2]) -> DeformRec {
    match deform {
        Some(deform) => deform.clone(),
        None => DeformRec {
            cols: 2,
            rows: 2,
            points_px: affine_footprint_quad(transform, size_px).to_vec(),
        },
    }
}

/// A validated, borrowed control-point grid: `cols × rows` points, row-major, `cols >= 2`,
/// `rows >= 2`, `points.len() == cols * rows`. The coordinate space is the caller's (page pixels
/// for a `DeformRec`, page UV for the typing mask clip): bilinear interpolation is linear, so
/// sampling commutes with any per-axis scale the caller applies.
#[derive(Debug, Clone, Copy)]
pub struct MeshGrid<'a> {
    cols: usize,
    rows: usize,
    points: &'a [[f32; 2]],
}

impl<'a> MeshGrid<'a> {
    /// Validates the grid shape. `None` when `cols < 2`, `rows < 2`, or `points.len()` differs from
    /// `cols * rows` (overflow counts as a mismatch).
    #[must_use]
    pub fn new(cols: usize, rows: usize, points: &'a [[f32; 2]]) -> Option<Self> {
        if cols < 2 || rows < 2 || cols.checked_mul(rows) != Some(points.len()) {
            return None;
        }
        Some(Self { cols, rows, points })
    }

    /// [`MeshGrid::new`] over a stored `DeformRec`.
    #[must_use]
    pub fn of(mesh: &'a DeformRec) -> Option<Self> {
        Self::new(mesh.cols, mesh.rows, &mesh.points_px)
    }

    /// Bilinear sample at grid parameter `(tu, tv)`: `tu` runs left->right across the columns, `tv`
    /// top->bottom across the rows, each clamped to `[0, 1]`; the point is interpolated inside the
    /// one cell that holds it (`(1, 1)` is the last control point exactly). Unclamped output, in the
    /// grid's own space. A NaN parameter samples the first cell (the historical behaviour).
    #[must_use]
    pub fn sample(&self, tu: f32, tv: f32) -> [f32; 2] {
        // Grid counts are tiny (a few dozen per side at most); `usize as f32` is exact below 2^24 and the same
        // rounding every former sampler used, so the result stays bit-identical to them.
        let u = tu.clamp(0.0, 1.0) * (self.cols - 1) as f32;
        let v = tv.clamp(0.0, 1.0) * (self.rows - 1) as f32;
        // The value is integral and clamped into `0..=cols-2` (NaN casts to 0), so the saturating
        // `as usize` is exact.
        let col0 = u.floor().clamp(0.0, (self.cols - 2) as f32) as usize;
        let row0 = v.floor().clamp(0.0, (self.rows - 2) as f32) as usize;
        let col1 = (col0 + 1).min(self.cols - 1);
        let row1 = (row0 + 1).min(self.rows - 1);
        let local_u = (u - col0 as f32).clamp(0.0, 1.0);
        let local_v = (v - row0 as f32).clamp(0.0, 1.0);
        let at = |col: usize, row: usize| self.points[row * self.cols + col];
        let (p00, p10, p11, p01) = (at(col0, row0), at(col1, row0), at(col1, row1), at(col0, row1));
        // `a + (b - a) * t` form: pinned bit-exact to the typing export and mask-clip samplers.
        let top = [p00[0] + (p10[0] - p00[0]) * local_u, p00[1] + (p10[1] - p00[1]) * local_u];
        let bottom = [p01[0] + (p11[0] - p01[0]) * local_u, p01[1] + (p11[1] - p01[1]) * local_u];
        [top[0] + (bottom[0] - top[0]) * local_v, top[1] + (bottom[1] - top[1]) * local_v]
    }
}

/// Bilinear sample of a stored mesh at `(tu, tv)` (see [`MeshGrid::sample`]), in page pixels.
/// `None` for an invalid mesh (`cols < 2`, `rows < 2`, or a point-count mismatch).
#[must_use]
pub fn sample_mesh_page_px(mesh: &DeformRec, tu: f32, tv: f32) -> Option<[f32; 2]> {
    MeshGrid::of(mesh).map(|grid| grid.sample(tu, tv))
}

/// Axis-aligned bounds `(min, max)` of `mesh`'s control points, in page pixels. Only the points are
/// read (`cols` / `rows` are not validated); `None` when there are no points. NaN coordinates are
/// skipped by `f32::min` / `max`.
#[must_use]
pub fn mesh_bounds(mesh: &DeformRec) -> Option<([f32; 2], [f32; 2])> {
    if mesh.points_px.is_empty() {
        return None;
    }
    let mut min = [f32::INFINITY; 2];
    let mut max = [f32::NEG_INFINITY; 2];
    for p in &mesh.points_px {
        min[0] = min[0].min(p[0]);
        min[1] = min[1].min(p[1]);
        max[0] = max[0].max(p[0]);
        max[1] = max[1].max(p[1]);
    }
    Some((min, max))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Grid parameters shared by the sampler characterization (edges, interior, out of range).
    const TUV: [[f32; 2]; 20] = [
        [0.0, 0.0], [1.0, 1.0], [0.5, 0.5], [0.123, 0.987], [0.333, 0.25],
        [0.75, 0.1], [0.999, 0.001], [0.0833, 0.9167], [0.41, 0.59], [0.618_034, 0.381_966_1],
        [0.05, 0.95], [0.27, 0.73], [0.88, 0.12], [0.5, 0.0], [0.0, 0.5],
        [1.0, 0.5], [-0.2, 0.4], [1.3, 0.7], [0.2, -0.5], [0.95, 1.25],
    ];

    /// A warped 13×13 mesh (the app's density) with non-uniform cells.
    fn mesh_13() -> DeformRec {
        let mut points_px = Vec::new();
        for r in 0..13usize {
            for c in 0..13usize {
                let (cf, rf) = (c as f32, r as f32);
                points_px.push([
                    120.0 + cf * 37.25 + (r * r) as f32 * 0.75,
                    64.0 + rf * 41.5 + (c * r) as f32 * 0.3125 + (c * c) as f32 * 0.125,
                ]);
            }
        }
        DeformRec { cols: 13, rows: 13, points_px }
    }

    fn mesh_2() -> DeformRec {
        DeformRec {
            cols: 2,
            rows: 2,
            points_px: vec![[10.5, 20.25], [300.75, 15.0], [5.0, 400.5], [310.0, 390.0]],
        }
    }

    fn bits(p: [f32; 2]) -> [u32; 2] {
        [p[0].to_bits(), p[1].to_bits()]
    }

    /// Bits produced by the typing tab's `sample_deform_mesh_page_px_for_size` (page large enough
    /// that its page clamp is inert) BEFORE it delegated here, at `TUV` over `mesh_13`.
    const OLD_SAMPLES_13: [[u32; 2]; 20] = [
        [0x42f00000, 0x42800000], [0x4428c000, 0x441c4000], [0x43b94000, 0x43a46000], [0x438c251f, 0x440c52b9],
        [0x4389ccee, 0x43423e25], [0x43e4399a, 0x42fe999a], [0x440da3f7, 0x42a50454], [0x4377fdf5, 0x440304fb],
        [0x43aa75c3, 0x43b9dec8], [0x43ce19a9, 0x4387dfbd], [0x43700000, 0x4406d400], [0x439530a4, 0x43dadf4c],
        [0x4400c666, 0x430e7b64], [0x43abc000, 0x42890000], [0x43130000, 0x439c8000], [0x44148000, 0x43b0c000],
        [0x43096666, 0x4383999a], [0x441b0666, 0x43e70ccc], [0x43516667, 0x42818000], [0x44232999, 0x441b419a],
    ];

    /// Same as `OLD_SAMPLES_13`, over `mesh_2`.
    const OLD_SAMPLES_2: [[u32; 2]; 20] = [
        [0x41280000, 0x41a20000], [0x439b0000, 0x43c30000], [0x431c9000, 0x434e7000], [0x422a406d, 0x43c52307],
        [0x42d6032b, 0x42e24120], [0x4364be66, 0x4257c667], [0x43963c08, 0x41761587], [0x41f61931, 0x43b7fe54],
        [0x4301d355, 0x43712cce], [0x433f43fc, 0x43210233], [0x41a3e7ae, 0x43be7ce1], [0x42af84fb, 0x4393b0ac],
        [0x438568a7, 0x4272d289], [0x431ba000, 0x418d0000], [0x40f80000, 0x43526000], [0x4398b000, 0x434a8000],
        [0x4104cccd, 0x432c599a], [0x43999ccd, 0x438ac000], [0x4289199a, 0x4199999a], [0x43936000, 0x43c34333],
    ];

    #[test]
    fn sampler_is_bit_exact_with_the_former_typing_sampler() {
        for (mesh, expected) in [(mesh_13(), OLD_SAMPLES_13), (mesh_2(), OLD_SAMPLES_2)] {
            for (tuv, want) in TUV.iter().zip(expected) {
                let got = sample_mesh_page_px(&mesh, tuv[0], tuv[1]).expect("valid mesh");
                assert_eq!(bits(got), want, "cols {} at {tuv:?}: {got:?}", mesh.cols);
            }
        }
    }

    #[test]
    fn sampler_hits_control_points_exactly_at_grid_nodes() {
        let mesh = mesh_13();
        let grid = MeshGrid::of(&mesh).expect("valid mesh");
        for (row, col) in [(0usize, 0usize), (0, 12), (12, 0), (12, 12), (5, 7)] {
            let got = grid.sample(col as f32 / 12.0, row as f32 / 12.0);
            assert_eq!(got, mesh.points_px[row * 13 + col]);
        }
    }

    #[test]
    fn invalid_meshes_are_rejected() {
        let short = DeformRec { cols: 1, rows: 3, points_px: vec![[1.0, 2.0]; 3] };
        let flat = DeformRec { cols: 3, rows: 1, points_px: vec![[1.0, 2.0]; 3] };
        let mismatch = DeformRec { cols: 2, rows: 2, points_px: vec![[1.0, 2.0]; 3] };
        for mesh in [&short, &flat, &mismatch] {
            assert!(sample_mesh_page_px(mesh, 0.5, 0.5).is_none());
            assert!(MeshGrid::of(mesh).is_none());
        }
        assert!(MeshGrid::new(usize::MAX, 2, &[]).is_none());
    }

    fn transform(cx: f32, cy: f32, rotation: f32, scale: f32) -> TransformRec {
        TransformRec { cx, cy, rotation, scale }
    }

    /// Bits of the footprint quad for four placements (rotation 0, 90° with scale 2, two arbitrary),
    /// recorded from the typing export's former inline raster quad, which these agree with; plus one
    /// placement where they do not (see `the_canonical_quad_is_the_default_overlay_form`).
    #[test]
    fn affine_quad_pins() {
        let cases: [(TransformRec, [usize; 2], [[u32; 2]; 4]); 4] = [
            (
                transform(500.5, 700.25, 0.0, 1.0),
                [301, 157],
                [[0x43af0000, 0x441b7000], [0x4422c000, 0x441b7000], [0x43af0000, 0x4442b000], [0x4422c000, 0x4442b000]],
            ),
            (
                transform(500.5, 700.25, std::f32::consts::FRAC_PI_2, 2.0),
                [301, 157],
                [[0x44246000, 0x43c7a000], [0x44246000, 0x447a5000], [0x43abc000, 0x43c7a000], [0x43abc000, 0x447a5000]],
            ),
            (
                transform(1234.75, 88.5, 0.7, 0.85),
                [640, 96],
                [[0x44839fe7, 0xc2ebdd94], [0x44b7a247, 0x4368858a], [0x447a1b72, 0xc25e1628], [0x44b11019, 0x43937765]],
            ),
            (
                transform(10.0, 10.0, -2.5, 1.5),
                [33, 77],
                [[0xc0977880, 0x428e280d], [0xc2318f6e, 0x4225d0c0], [0x4280c7b7, 0xc1aba17f], [0x41c5de20, 0xc24c501a]],
            ),
        ];
        for (rec, size, want) in cases {
            let got = affine_footprint_quad(&rec, size).map(bits);
            assert_eq!(got, want, "{rec:?} {size:?}");
        }
        // Readable anchor for the unrotated case: centre ± half size, row-major TL, TR, BL, BR.
        assert_eq!(
            affine_footprint_quad(&transform(500.5, 700.25, 0.0, 1.0), [301, 157]),
            [[350.0, 621.75], [651.0, 621.75], [350.0, 778.75], [651.0, 778.75]]
        );
    }

    /// The quad's float evaluation order is the default overlay mesh's (rect corners first, then the
    /// rotation about the centre), which is persisted and exported; the typing export's former raster
    /// quad (`c + dx*cos - dy*sin` with `dx = ±half`) gave the bottom-right y one ulp lower here
    /// (`0x41ed54ad`). A rotation of exactly zero is not applied.
    #[test]
    fn the_canonical_quad_is_the_default_overlay_form() {
        let rec = transform(50.83, 33.199_997, -2.830_000_2, 0.470_000_03);
        assert_eq!(
            affine_footprint_quad(&rec, [18, 10]).map(bits),
            [[0x42588b1f, 0x4212ef41], [0x4238553d, 0x42088f63], [0x425e4e9b, 0x42010a35], [0x423e18b9, 0x41ed54ae]]
        );
        let unrotated = transform(0.1, 0.3, 0.0, 1.0);
        let quad = affine_footprint_quad(&unrotated, [2001, 3]);
        assert_eq!(quad[0], [0.1 - 1000.5, 0.3 - 1.5]);
        assert_eq!(quad[3], [0.1 + 1000.5, 0.3 + 1.5]);
    }

    /// `footprint_quad_uv` is the quad divided by the page side, clockwise, clamped to the allowance.
    #[test]
    fn footprint_quad_uv_is_clockwise_page_uv_with_the_allowance_clamp() {
        let rec = transform(50.0, 25.0, 0.0, 1.0);
        assert_eq!(
            footprint_quad_uv(&rec, [40, 10], [100, 50], 0.9),
            [[0.3, 0.4], [0.7, 0.4], [0.7, 0.6], [0.3, 0.6]]
        );
        let huge = transform(50.0, 25.0, 0.0, 10.0);
        let clamped = footprint_quad_uv(&huge, [40, 10], [100, 50], 0.5);
        assert_eq!(clamped[0], [-0.5, -0.5]);
        assert_eq!(clamped[2], [1.5, 1.5]);
        // A zero page side counts as 1 px instead of dividing by zero.
        assert!(footprint_quad_uv(&rec, [40, 10], [0, 0], 0.9).iter().flatten().all(|c| c.is_finite()));
    }

    /// Bits of the homography of a perspective quad and of a collapsed quad (bilinear fallback),
    /// recorded from the typing tab's former `projective_quad_uv`, which equalled the layer codec's copy.
    #[test]
    fn projective_point_is_bit_exact_with_the_former_copies() {
        let tuv = [[0.0f32, 0.0f32], [0.333, 0.25], [0.618_034, 0.381_966_1], [1.0, 1.0], [-0.2, 1.3], [0.5, 0.5]];
        let perspective = [[0.1f32, 0.1f32], [0.8, 0.15], [0.9, 0.85], [0.05, 0.7]];
        let want = [
            [0x3dcccccd, 0x3dcccccd], [0x3ea0c07a, 0x3e810138], [0x3f066105, 0x3eb4158d],
            [0x3f666667, 0x3f59999b], [0x3d4ccccd, 0x3f333333], [0x3edfd30e, 0x3ed50911],
        ];
        for (t, w) in tuv.iter().zip(want) {
            assert_eq!(bits(projective_quad_point(perspective, t[0], t[1])), w, "{t:?}");
        }
        let collapsed = [[0.2f32, 0.2f32]; 4];
        for t in tuv {
            assert_eq!(bits(projective_quad_point(collapsed, t[0], t[1])), [0x3e4ccccd, 0x3e4ccccd]);
        }
        // The unit square's corners land exactly on the quad's corners (clockwise order).
        assert_eq!(projective_quad_point(perspective, 1.0, 0.0), perspective[1]);
        assert_eq!(projective_quad_point(perspective, 0.0, 1.0), perspective[3]);
    }

    #[test]
    fn projective_mesh_is_row_major_and_rejects_a_degenerate_density() {
        let quad = [[0.0f32, 0.0f32], [4.0, 0.0], [4.0, 2.0], [0.0, 2.0]];
        let points = projective_mesh_points(quad, 3, 2).expect("3x2");
        assert_eq!(points, vec![[0.0, 0.0], [2.0, 0.0], [4.0, 0.0], [0.0, 2.0], [2.0, 2.0], [4.0, 2.0]]);
        assert!(projective_mesh_points(quad, 1, 5).is_none());
        assert!(projective_mesh_points(quad, 5, 1).is_none());
    }

    #[test]
    fn effective_mesh_is_the_deform_verbatim_else_the_affine_quad() {
        let rec = transform(40.0, 30.0, 0.3, 1.25);
        let stored = mesh_13();
        let got = effective_mesh(&rec, Some(&stored), [64, 32]);
        assert_eq!((got.cols, got.rows), (13, 13));
        assert_eq!(got.points_px, stored.points_px);
        // Even a malformed stored mesh is returned untouched (validation is the caller's).
        let odd = DeformRec { cols: 3, rows: 2, points_px: vec![[-5.0, 1e6]; 4] };
        assert_eq!(effective_mesh(&rec, Some(&odd), [64, 32]).points_px, odd.points_px);
        let quad = effective_mesh(&rec, None, [64, 32]);
        assert_eq!((quad.cols, quad.rows), (2, 2));
        assert_eq!(quad.points_px, affine_footprint_quad(&rec, [64, 32]).to_vec());
    }

    #[test]
    fn mesh_bounds_cover_every_point_and_reject_an_empty_mesh() {
        let (min, max) = mesh_bounds(&mesh_2()).expect("non-empty");
        assert_eq!((min, max), ([5.0, 15.0], [310.0, 400.5]));
        let empty = DeformRec { cols: 2, rows: 2, points_px: Vec::new() };
        assert!(mesh_bounds(&empty).is_none());
    }
}
