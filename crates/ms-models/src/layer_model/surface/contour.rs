/*
File: crates/ms-models/src/layer_model/surface/contour.rs

Purpose:
The CONTOUR-GRID mapping of a transformation layer («Сетка по контуру»): handles sit ON the source's
contour (and, optionally, on inner rings shrunk toward a centre), and the flat plane is interpolated
smoothly through them. Pure: no I/O, no logging.

Key items:
- `ContourDensity`, `ContourGrid`, `ContourHandle` — the grid (page-px handles + their flat layout),
  the per-handle role the editors need (boundary / side start / inner ring / centre).
- `ContourLayout` — the FLAT layout: the boundary curve, the centre, the rings; `flat_point(s, t)`
  gives the flat point of contour parameter `s` and radial parameter `t` (the grid lines).
- `layout_from_source` — the flat handle layout of a source (handles on its contour, the centre).
- `ContourMapping` — forward, inverse (Newton), Jacobian, validity (fold rule), outline
  densification.
- The named constants of the rules below.

Flat layout. The boundary handles lie on the source's shape polygon (`source::shape_polygon`): a
POLYGON source has a handle at every vertex plus `per_side` handles evenly spaced along each edge
(every `per_side + 1`-th handle starts a side); a SMOOTH source has `count` handles evenly spaced by
arc length, starting at control point 0 (one closed, periodic side). The flat boundary CURVE `B(s)`
(`s` in handle-index units, periodic over the handle count) is the per-side Catmull-Rom of the flat
handles (`mesh::curve`: one-sided end tangents; collinear, evenly spaced handles give exactly the
straight edge) or, for a smooth source, the periodic Catmull-Rom through them. The source must be
STAR-SHAPED with respect to the centre `c` (its area centroid when that lies in the kernel, else the
kernel's centroid): the flat point of `(s, t)` is `c + (1 - t)(B(s) - c)` (`t = 0` the contour,
`t = 1` the centre), ring `r` of `rings` sits at `t = r / (rings + 1)`, and the centre handle (when
`rings >= 1`) at `c`.

Interpolation. The page point of a flat point is an affine map plus a THIN-PLATE SPLINE
(`φ(r) = r² ln r`) through every constraint: the boundary densified (`CONTOUR_BOUNDARY_SAMPLE_BUDGET`
samples in all, at most `CONTOUR_MAX_SUBDIVISION` per handle segment: at flat `B(s)` the page value is
the same Catmull-Rom rule applied to the page handles, so corners stay C0 corners of the contour and
each side is smooth), every inner ring handle and the centre. The spline is exact at every handle,
C1 everywhere (C∞ away from the samples), reproduces an affine handle set exactly, has no singular
point (no polar centre, no crease along a corner -> centre spoke), and grows to its affine part far
away, so the plane outside the contour (bound layers may stick out of the outline) is a smooth
extrapolation up to the horizon: normalized `(u / W, v / H)` outside
`[-MAX_OUT_OF_BOUNDS_UV, 1 + MAX_OUT_OF_BOUNDS_UV]` has no image (the mesh's rule). Spline
coordinates are flat units divided by the larger box side, so the solve is scale-free.

Fold rule: a contour grid is usable iff the Jacobian determinant keeps one strict sign at
`CONTOUR_FOLD_SAMPLES_PER_SEGMENT` samples per boundary handle segment on every radial sample
(`CONTOUR_FOLD_SAMPLES_PER_RING` per ring band) and at the centre, AND the page image of the densified
flat boundary is a simple polygon; with both, the map of the contour region is one-to-one.
*/

use crate::layer_model::geometry::MAX_OUT_OF_BOUNDS_UV;
use crate::layer_model::manifest::ContourRec;

use super::geometry::validate_outline;
use super::mapping::MappingError;
use super::mesh::{MESH_INVERSE_MAX_ITERATIONS, MESH_INVERSE_TOLERANCE_PX, curve};
use super::source::shape_polygon;

/// Most extra handles per side of a polygon source.
pub const CONTOUR_MAX_PER_SIDE: usize = 8;
/// Extra handles per side of a polygon source switched into the contour mode.
pub const DEFAULT_CONTOUR_PER_SIDE: usize = 1;
/// Fewest handles on a smooth source's contour.
pub const CONTOUR_MIN_COUNT: usize = 4;
/// Most handles on a smooth source's contour.
pub const CONTOUR_MAX_COUNT: usize = 32;
/// Handles on a smooth source's contour switched into the contour mode.
pub const DEFAULT_CONTOUR_COUNT: usize = 8;
/// Most inner rings.
pub const CONTOUR_MAX_RINGS: usize = 3;
/// Most handles of one contour grid (boundary + inner rings + centre, `handle_count`): bounds the
/// thin-plate solve, which is O(n³) in its sites and runs when a mapping is built (on the GUI thread
/// in the editors). Review timings of `ContourMapping::new`: 145 handles 3.6 ms release / 42 ms
/// debug, 193 handles 3.7 ms / 59 ms, 865 handles 80 ms / 2.1 s. Every rectangle density (at most
/// 145) and a 24-gon at `per_side` 1 with 3 rings (193) fit; a denser grid is refused
/// ([`MappingError::LatticeSize`]) and the producers that pick the counts themselves clamp to it
/// ([`fit_to_budget`]).
pub const CONTOUR_MAX_HANDLES: usize = 200;
/// Inner rings of a surface switched into the contour mode.
pub const DEFAULT_CONTOUR_RINGS: usize = 0;
/// Target number of densified boundary samples of the spline (the subdivision per handle segment is
/// `budget / handles`, clamped to `1..=CONTOUR_MAX_SUBDIVISION`).
pub const CONTOUR_BOUNDARY_SAMPLE_BUDGET: usize = 128;
/// Most spline samples per boundary handle segment.
pub const CONTOUR_MAX_SUBDIVISION: usize = 8;
/// Fold-rule samples per boundary handle segment (and of the boundary simplicity check).
pub const CONTOUR_FOLD_SAMPLES_PER_SEGMENT: usize = 4;
/// Fold-rule radial samples per ring band (between two rings, or the last ring and the centre).
pub const CONTOUR_FOLD_SAMPLES_PER_RING: usize = 4;
/// Smallest |Jacobian determinant| (page px² per spline unit², a unit being the larger box side) a
/// usable contour grid keeps everywhere it is sampled: below it the map collapses.
pub const CONTOUR_MIN_JACOBIAN_DET_PX2: f64 = 1e-3;
/// Seeds per side of the inverse's coarse search, over normalized `[-0.25, 1.25]²`.
pub const CONTOUR_INVERSE_SEEDS_PER_SIDE: usize = 19;
/// Pieces per box side of a densified outline edge (an edge spanning the whole box is cut into this
/// many).
pub const CONTOUR_OUTLINE_PIECES_PER_BOX: usize = 48;
/// Most pieces one densified outline edge is cut into (bounds a degenerate input).
const CONTOUR_OUTLINE_MAX_PIECES: usize = 1024;
/// Distance (relative to the SMALLER box side) the centre keeps from every edge line of the source:
/// the margin of the kernel it is chosen in. Relative to the smaller side so a thin convex source
/// (3000 × 2.5) keeps a non-empty shrunk kernel.
pub const CONTOUR_KERNEL_MARGIN: f64 = 1e-3;
/// Samples per boundary handle segment of the star-shape check of the flat boundary curve.
const STAR_SAMPLES_PER_SEGMENT: usize = 8;
/// Smallest |cross product| (relative to the box side squared) of two consecutive star-check
/// directions: below it the boundary runs along a ray from the centre.
const STAR_MIN_CROSS: f64 = 1e-9;

/// How many handles the contour carries, by the kind of its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContourDensity {
    /// A polygon source: extra handles per side (`0..=CONTOUR_MAX_PER_SIDE`), besides its vertices.
    PerSide(usize),
    /// A smooth source: handles on its closed contour (`CONTOUR_MIN_COUNT..=CONTOUR_MAX_COUNT`).
    Count(usize),
}

impl ContourDensity {
    /// The default density for a source of this kind (`smooth`).
    #[must_use]
    pub fn default_for(smooth: bool) -> Self {
        if smooth { Self::Count(DEFAULT_CONTOUR_COUNT) } else { Self::PerSide(DEFAULT_CONTOUR_PER_SIDE) }
    }

    /// The density of `value` for a source of this kind (`smooth`): a count or a per-side number.
    #[must_use]
    pub fn of(smooth: bool, value: usize) -> Self {
        if smooth { Self::Count(value) } else { Self::PerSide(value) }
    }

    /// The number itself (per-side extra handles, or the count).
    #[must_use]
    pub fn value(self) -> usize {
        match self {
            Self::PerSide(value) | Self::Count(value) => value,
        }
    }

    /// Whether this density belongs to a smooth source.
    #[must_use]
    pub fn is_smooth(self) -> bool {
        matches!(self, Self::Count(_))
    }

    /// Checks the range of this density.
    ///
    /// # Errors
    /// [`MappingError::LatticeSize`] out of range.
    pub fn check(self) -> Result<(), MappingError> {
        let ok = match self {
            Self::PerSide(value) => value <= CONTOUR_MAX_PER_SIDE,
            Self::Count(value) => (CONTOUR_MIN_COUNT..=CONTOUR_MAX_COUNT).contains(&value),
        };
        if ok { Ok(()) } else { Err(MappingError::LatticeSize) }
    }

    /// Handles per side including the side's start vertex (`per_side + 1`), `None` for a smooth
    /// (periodic) contour.
    fn side_len(self) -> Option<usize> {
        match self {
            Self::PerSide(value) => Some(value + 1),
            Self::Count(_) => None,
        }
    }
}

/// The role of one contour-grid handle (an index into `ContourGrid::points_px`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContourHandle {
    /// On the contour: `index` along it; `side_start` for a polygon vertex (a corner).
    Boundary { index: usize, side_start: bool },
    /// On inner ring `ring` (`1..=rings`), at `index` (the same contour order as the boundary).
    Inner { ring: usize, index: usize },
    /// The centre (present when `rings >= 1`).
    Centre,
}

/// The grid of a contour-mode surface: page-px handles and the flat layout they sit at.
/// `flat_uv` are the boundary handles' flat positions normalized to the source box, `centre_uv` the
/// normalized centre; `points_px` lists the boundary (`flat_uv.len()`), each inner ring in the same
/// order, then the centre (when `rings >= 1`). See `manifest::ContourRec` for the stored form.
#[derive(Debug, Clone, PartialEq)]
pub struct ContourGrid {
    pub density: ContourDensity,
    pub rings: usize,
    pub flat_uv: Vec<[f32; 2]>,
    pub centre_uv: [f32; 2],
    pub points_px: Vec<[f32; 2]>,
}

/// Handles of a contour grid with `ring_len` boundary handles and `rings` inner rings (the centre
/// included when `rings >= 1`); `None` on overflow.
#[must_use]
pub fn handle_count(ring_len: usize, rings: usize) -> Option<usize> {
    ring_len.checked_mul(rings.checked_add(1)?)?.checked_add(usize::from(rings >= 1))
}

/// Boundary handles of a source whose shape polygon has `vertices` vertices at `density` (a polygon
/// source: every vertex plus `per_side` per edge; a smooth one: the count). `None` on overflow.
#[must_use]
pub fn boundary_handles(vertices: usize, density: ContourDensity) -> Option<usize> {
    match density {
        ContourDensity::PerSide(per_side) => vertices.checked_mul(per_side.checked_add(1)?),
        ContourDensity::Count(count) => Some(count),
    }
}

/// Whether a grid of `ring_len` boundary handles and `rings` inner rings stays within
/// [`CONTOUR_MAX_HANDLES`].
#[must_use]
pub fn within_handle_budget(ring_len: usize, rings: usize) -> bool {
    handle_count(ring_len, rings).is_some_and(|n| n <= CONTOUR_MAX_HANDLES)
}

/// The densest counts not above `density` / `rings` that fit [`CONTOUR_MAX_HANDLES`] for a source of
/// `vertices` shape-polygon vertices: the density is lowered first (a polygon's `per_side` toward 0,
/// a smooth count toward [`CONTOUR_MIN_COUNT`]), then the rings. `None` when not even the sparsest
/// grid fits (a polygon source with more vertices than the budget). For the producers that choose
/// the counts themselves (a mode switch, a source reset); an explicit count edit is refused instead.
#[must_use]
pub fn fit_to_budget(vertices: usize, density: ContourDensity, rings: usize) -> Option<(ContourDensity, usize)> {
    let densities: Vec<ContourDensity> = match density {
        ContourDensity::PerSide(per_side) => (0..=per_side).rev().map(ContourDensity::PerSide).collect(),
        ContourDensity::Count(count) => (CONTOUR_MIN_COUNT.min(count)..=count).rev().map(ContourDensity::Count).collect(),
    };
    // Rings are kept as long as any density fits them; within a ring count the densest fit wins.
    (0..=rings).rev().find_map(|r| densities.iter().find(|d| boundary_handles(vertices, **d).is_some_and(|m| within_handle_budget(m, r))).map(|d| (*d, r)))
}

impl ContourGrid {
    /// The grid of a stored record; `None` when it names both or neither of `per_side` / `count`.
    #[must_use]
    pub fn of_rec(rec: &ContourRec) -> Option<Self> {
        let density = match (rec.per_side, rec.count) {
            (Some(per_side), None) => ContourDensity::PerSide(per_side),
            (None, Some(count)) => ContourDensity::Count(count),
            (Some(_), Some(_)) | (None, None) => return None,
        };
        Some(Self { density, rings: rec.rings, flat_uv: rec.flat_uv.clone(), centre_uv: rec.centre_uv, points_px: rec.points_px.clone() })
    }

    /// The stored record of this grid over a source of box size `uv_size`.
    #[must_use]
    pub fn to_rec(&self, uv_size: [f32; 2]) -> ContourRec {
        let (per_side, count) = match self.density {
            ContourDensity::PerSide(value) => (Some(value), None),
            ContourDensity::Count(value) => (None, Some(value)),
        };
        ContourRec { per_side, count, rings: self.rings, flat_uv: self.flat_uv.clone(), centre_uv: self.centre_uv, points_px: self.points_px.clone(), uv_size }
    }

    /// Boundary handles (one ring).
    #[must_use]
    pub fn ring_len(&self) -> usize {
        self.flat_uv.len()
    }

    /// The role of handle `index`; `None` past the expected handle count.
    #[must_use]
    pub fn handle(&self, index: usize) -> Option<ContourHandle> {
        let m = self.ring_len();
        if m == 0 || Some(index) >= handle_count(m, self.rings) {
            return None;
        }
        let ring = index / m;
        let along = index % m;
        Some(if ring == 0 {
            ContourHandle::Boundary { index: along, side_start: self.density.side_len().is_some_and(|n| along.is_multiple_of(n)) }
        } else if ring <= self.rings {
            ContourHandle::Inner { ring, index: along }
        } else {
            ContourHandle::Centre
        })
    }

    /// The boundary handles that start a side (polygon vertices, in order); empty for a smooth
    /// (periodic) contour.
    #[must_use]
    pub fn side_starts(&self) -> Vec<usize> {
        match self.density.side_len() {
            Some(n) => (0..self.ring_len()).step_by(n).collect(),
            None => Vec::new(),
        }
    }

    /// The flat layout of this grid over a source box of `uv_size` (flat units).
    #[must_use]
    pub fn layout(&self, uv_size: [f32; 2]) -> ContourLayout {
        let real = |p: [f32; 2]| [f64::from(p[0]) * f64::from(uv_size[0]), f64::from(p[1]) * f64::from(uv_size[1])];
        ContourLayout { density: self.density, boundary: self.flat_uv.iter().map(|p| real(*p)).collect(), centre: real(self.centre_uv), rings: self.rings }
    }

    /// The flat position (flat units, over a source box of `uv_size`) of every handle, in
    /// `points_px` order: the page points a mapping must give them are `forward` of these.
    #[must_use]
    pub fn flat_handles(&self, uv_size: [f32; 2]) -> Vec<[f32; 2]> {
        let layout = self.layout(uv_size);
        let m = self.ring_len();
        let mut out = Vec::with_capacity(handle_count(m, self.rings).unwrap_or(m));
        for ring in 0..=self.rings {
            // Ring counts are tiny: the conversions are exact.
            let t = ring as f64 / (self.rings + 1) as f64;
            out.extend(layout.boundary.iter().map(|b| narrow(layout.towards_centre(*b, t))));
        }
        if self.rings >= 1 {
            out.push(narrow(layout.centre));
        }
        out
    }
}

/// An f64 point as f32 (page / flat coordinates are far inside f32's range: the narrowing is the
/// documented output precision).
fn narrow(p: [f64; 2]) -> [f32; 2] {
    [p[0] as f32, p[1] as f32]
}

/// The FLAT layout of a contour grid (flat units): the boundary handles, the centre, the rings.
#[derive(Debug, Clone, PartialEq)]
pub struct ContourLayout {
    density: ContourDensity,
    boundary: Vec<[f64; 2]>,
    centre: [f64; 2],
    rings: usize,
}

/// The point at contour parameter `s` (handle-index units, wrapped over the handle count) of the
/// closed curve through `values` with the side structure of `density`: per side (each
/// `per_side + 1` handles plus the next side's start) a Catmull-Rom with one-sided end tangents
/// (`mesh::curve`), or the periodic Catmull-Rom for a smooth contour. Exact at every handle.
fn ring_curve(values: &[[f64; 2]], density: ContourDensity, s: f64) -> [f64; 2] {
    let m = values.len();
    if m == 0 {
        return [0.0, 0.0];
    }
    // Handle counts are far below 2^52: the conversions are exact.
    let total = m as f64;
    let s = s.rem_euclid(total);
    match density.side_len() {
        Some(n) => {
            let sides = m / n.max(1);
            let side = ((s / n as f64).floor() as usize).min(sides.saturating_sub(1));
            let local = s - (side * n) as f64;
            // A validated density fits the stack buffer; an unchecked one (an inert record's grid,
            // `per_side > CONTOUR_MAX_PER_SIDE`) takes the heap instead of panicking on the slice.
            let mut side_values = [[0.0_f64; 2]; CONTOUR_MAX_PER_SIDE + 2];
            if n < side_values.len() {
                for (k, slot) in side_values.iter_mut().take(n + 1).enumerate() {
                    *slot = values[(side * n + k) % m];
                }
                curve(&side_values[..=n], local).0
            } else {
                let side: Vec<[f64; 2]> = (0..=n).map(|k| values[(side * n + k) % m]).collect();
                curve(&side, local).0
            }
        }
        None => {
            let i = (s.floor() as usize).min(m - 1);
            let f = s - i as f64;
            let at = |k: usize| values[k % m];
            let (p0, p1) = (at(i), at(i + 1));
            let (prev, next) = (at(i + m - 1), at(i + 2));
            let m0 = [(p1[0] - prev[0]) * 0.5, (p1[1] - prev[1]) * 0.5];
            let m1 = [(next[0] - p0[0]) * 0.5, (next[1] - p0[1]) * 0.5];
            let (f2, f3) = (f * f, f * f * f);
            let (h00, h10, h01, h11) = (2.0 * f3 - 3.0 * f2 + 1.0, f3 - 2.0 * f2 + f, -2.0 * f3 + 3.0 * f2, f3 - f2);
            let mix = |k: usize| h00 * p0[k] + h10 * m0[k] + h01 * p1[k] + h11 * m1[k];
            [mix(0), mix(1)]
        }
    }
}

impl ContourLayout {
    /// Boundary handles (one ring).
    #[must_use]
    pub fn ring_len(&self) -> usize {
        self.boundary.len()
    }

    /// Inner rings.
    #[must_use]
    pub fn rings(&self) -> usize {
        self.rings
    }

    /// The radial parameter of ring `ring` (`0` the contour, `rings` the innermost): `ring / (rings + 1)`.
    #[must_use]
    pub fn ring_t(&self, ring: usize) -> f32 {
        // Ring counts are tiny: the conversions are exact.
        ring as f32 / (self.rings + 1) as f32
    }

    /// The flat centre (flat units).
    #[must_use]
    pub fn centre(&self) -> [f32; 2] {
        narrow(self.centre)
    }

    /// The flat point (flat units) at contour parameter `s` (handle-index units, wrapped; handle `k`
    /// at `s = k`) and radial parameter `t` (`0` the contour curve `B(s)`, `1` the centre):
    /// `c + (1 - t)(B(s) - c)`. Rings are `t = ring_t(r)`, spokes constant `s`: the editor draws them
    /// through the mapping.
    #[must_use]
    pub fn flat_point(&self, s: f32, t: f32) -> [f32; 2] {
        narrow(self.towards_centre(self.boundary_at(f64::from(s)), f64::from(t)))
    }

    /// The flat boundary curve `B(s)` (file header).
    fn boundary_at(&self, s: f64) -> [f64; 2] {
        ring_curve(&self.boundary, self.density, s)
    }

    /// `c + (1 - t)(p - c)`.
    fn towards_centre(&self, p: [f64; 2], t: f64) -> [f64; 2] {
        let c = self.centre;
        [c[0] + (1.0 - t) * (p[0] - c[0]), c[1] + (1.0 - t) * (p[1] - c[1])]
    }

    /// Whether the flat boundary curve is star-shaped with respect to the centre: sampled
    /// `STAR_SAMPLES_PER_SEGMENT` per handle segment, the direction from the centre turns strictly
    /// one way between consecutive samples and winds exactly once.
    fn is_star_shaped(&self, size: f64) -> bool {
        let m = self.ring_len();
        let steps = m * STAR_SAMPLES_PER_SEGMENT;
        let c = self.centre;
        let dirs: Vec<[f64; 2]> = (0..steps)
            .map(|k| {
                // Sample counts are tiny: the conversions are exact.
                let p = self.boundary_at(k as f64 / STAR_SAMPLES_PER_SEGMENT as f64);
                [p[0] - c[0], p[1] - c[1]]
            })
            .collect();
        let min_cross = STAR_MIN_CROSS * size * size;
        let mut sign = 0.0_f64;
        let mut winding = 0.0_f64;
        for k in 0..steps {
            let (a, b) = (dirs[k], dirs[(k + 1) % steps]);
            let cross = a[0] * b[1] - a[1] * b[0];
            let dot = a[0] * b[0] + a[1] * b[1];
            if !cross.is_finite() || cross.abs() <= min_cross {
                return false;
            }
            if sign == 0.0 {
                sign = cross.signum();
            } else if cross.signum() != sign {
                return false;
            }
            winding += cross.atan2(dot);
        }
        (winding.abs() - std::f64::consts::TAU).abs() < 1e-3
    }
}

/// The flat handle layout of a source for a contour grid of `density`: `(flat_uv, centre_uv)`,
/// normalized to the source box `uv_size` (the boundary handles on the source's shape polygon, the
/// centre in its kernel; file header).
///
/// # Errors
/// [`MappingError::LatticeSize`] for a density out of range or of the other source kind;
/// [`MappingError::InvalidUvSize`]; [`MappingError::NotStarShaped`] when the source has no kernel
/// point at the margin (`CONTOUR_KERNEL_MARGIN`).
pub fn layout_from_source(points: &[[f32; 2]], smooth: bool, density: ContourDensity, uv_size: [f32; 2]) -> Result<(Vec<[f32; 2]>, [f32; 2]), MappingError> {
    density.check()?;
    if density.is_smooth() != smooth {
        return Err(MappingError::LatticeSize);
    }
    if uv_size.iter().any(|side| !side.is_finite() || *side <= 0.0) {
        return Err(MappingError::InvalidUvSize);
    }
    let polygon: Vec<[f64; 2]> = shape_polygon(points, smooth).iter().map(|p| [f64::from(p[0]), f64::from(p[1])]).collect();
    if polygon.len() < 3 {
        return Err(MappingError::NotStarShaped);
    }
    let handles = match density {
        ContourDensity::PerSide(per_side) => {
            let n = polygon.len();
            let mut out = Vec::with_capacity(n * (per_side + 1));
            for k in 0..n {
                let (a, b) = (polygon[k], polygon[(k + 1) % n]);
                for j in 0..=per_side {
                    // Handle counts are tiny: the conversions are exact.
                    let f = j as f64 / (per_side + 1) as f64;
                    out.push([a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f]);
                }
            }
            out
        }
        ContourDensity::Count(count) => arc_length_samples(&polygon, count),
    };
    let size = f64::from(uv_size[0].min(uv_size[1]));
    let centre = kernel_point(&polygon, size).ok_or(MappingError::NotStarShaped)?;
    let normalize = |p: [f64; 2]| [(p[0] / f64::from(uv_size[0])) as f32, (p[1] / f64::from(uv_size[1])) as f32];
    Ok((handles.into_iter().map(normalize).collect(), normalize(centre)))
}

/// `count` points evenly spaced by arc length along the closed `polygon`, the first at vertex 0.
fn arc_length_samples(polygon: &[[f64; 2]], count: usize) -> Vec<[f64; 2]> {
    let n = polygon.len();
    let lengths: Vec<f64> = (0..n).map(|k| {
        let (a, b) = (polygon[k], polygon[(k + 1) % n]);
        (b[0] - a[0]).hypot(b[1] - a[1])
    }).collect();
    let total: f64 = lengths.iter().sum();
    let mut out = Vec::with_capacity(count);
    let (mut edge, mut walked) = (0_usize, 0.0_f64);
    for j in 0..count {
        // Handle counts are tiny: the conversions are exact.
        let target = total * j as f64 / count as f64;
        while edge + 1 < n && walked + lengths[edge] < target {
            walked += lengths[edge];
            edge += 1;
        }
        let f = if lengths[edge] > 0.0 { ((target - walked) / lengths[edge]).clamp(0.0, 1.0) } else { 0.0 };
        let (a, b) = (polygon[edge], polygon[(edge + 1) % n]);
        out.push([a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f]);
    }
    out
}

/// Signed shoelace area of a closed polygon (positive clockwise on a y-down page).
fn signed_area(polygon: &[[f64; 2]]) -> f64 {
    let n = polygon.len();
    (0..n).map(|k| {
        let (a, b) = (polygon[k], polygon[(k + 1) % n]);
        a[0] * b[1] - b[0] * a[1]
    }).sum::<f64>() * 0.5
}

/// Area centroid of a closed polygon; `None` for a zero-area one.
fn area_centroid(polygon: &[[f64; 2]]) -> Option<[f64; 2]> {
    let area = signed_area(polygon);
    if !area.is_finite() || area.abs() <= f64::EPSILON {
        return None;
    }
    let n = polygon.len();
    let (mut cx, mut cy) = (0.0, 0.0);
    for k in 0..n {
        let (a, b) = (polygon[k], polygon[(k + 1) % n]);
        let cross = a[0] * b[1] - b[0] * a[1];
        cx += (a[0] + b[0]) * cross;
        cy += (a[1] + b[1]) * cross;
    }
    Some([cx / (6.0 * area), cy / (6.0 * area)])
}

/// The centre a contour grid of `polygon` shrinks toward: the area centroid when it lies in the
/// polygon's kernel shrunk by `CONTOUR_KERNEL_MARGIN · size` (`size` the smaller box side), else that
/// shrunk kernel's centroid.
/// `None` when the shrunk kernel is empty (not star-shaped at the margin).
fn kernel_point(polygon: &[[f64; 2]], size: f64) -> Option<[f64; 2]> {
    let orientation = signed_area(polygon).signum();
    if orientation == 0.0 {
        return None;
    }
    let margin = CONTOUR_KERNEL_MARGIN * size;
    let n = polygon.len();
    // Signed distance of `p` to the inner side of edge `k` (positive inside).
    let inside = |k: usize, p: [f64; 2]| {
        let (a, b) = (polygon[k], polygon[(k + 1) % n]);
        let (ex, ey) = (b[0] - a[0], b[1] - a[1]);
        let length = ex.hypot(ey);
        if length <= 0.0 { f64::INFINITY } else { orientation * (ex * (p[1] - a[1]) - ey * (p[0] - a[0])) / length }
    };
    let centroid = area_centroid(polygon)?;
    if (0..n).all(|k| inside(k, centroid) >= margin) {
        return Some(centroid);
    }
    // Clip a box around the polygon by every edge's shrunk half-plane (Sutherland-Hodgman).
    let (mut min, mut max) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
    for p in polygon {
        for axis in 0..2 {
            min[axis] = min[axis].min(p[axis]);
            max[axis] = max[axis].max(p[axis]);
        }
    }
    let mut kernel = vec![[min[0], min[1]], [max[0], min[1]], [max[0], max[1]], [min[0], max[1]]];
    for k in 0..n {
        let level = |p: [f64; 2]| inside(k, p) - margin;
        let mut next = Vec::with_capacity(kernel.len() + 1);
        for i in 0..kernel.len() {
            let (a, b) = (kernel[i], kernel[(i + 1) % kernel.len()]);
            let (la, lb) = (level(a), level(b));
            if la >= 0.0 {
                next.push(a);
            }
            if (la >= 0.0) != (lb >= 0.0) {
                let f = la / (la - lb);
                next.push([a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f]);
            }
        }
        kernel = next;
        if kernel.len() < 3 {
            return None;
        }
    }
    area_centroid(&kernel).filter(|c| (0..n).all(|k| inside(k, *c) >= margin * 0.5))
}

/// A thin-plate spline with its affine part: `value(x) = a0 + a1·x + a2·y + Σ w_i φ(|x - x_i|)`,
/// `φ(r) = r² ln r`, each term a page-px vector.
#[derive(Debug, Clone, PartialEq)]
struct ThinPlate {
    sites: Vec<[f64; 2]>,
    weights: Vec<[f64; 2]>,
    affine: [[f64; 2]; 3],
}

impl ThinPlate {
    /// The spline through `values` at `sites` (distinct points): the standard bordered system
    /// `[K P; Pᵀ 0][w; a] = [y; 0]` solved by Gaussian elimination with partial pivoting. `None`
    /// for a singular system (coincident or collinear sites).
    fn solve(sites: Vec<[f64; 2]>, values: &[[f64; 2]]) -> Option<Self> {
        let n = sites.len();
        let size = n + 3;
        let mut a = vec![0.0_f64; size * size];
        let mut rhs = vec![[0.0_f64; 2]; size];
        for i in 0..n {
            for j in 0..n {
                a[i * size + j] = kernel_value(sites[i], sites[j]);
            }
            let row = [1.0, sites[i][0], sites[i][1]];
            for (k, value) in row.iter().enumerate() {
                a[i * size + n + k] = *value;
                a[(n + k) * size + i] = *value;
            }
            rhs[i] = values[i];
        }
        let scale = a.iter().fold(0.0_f64, |m, v| m.max(v.abs())).max(1.0);
        for col in 0..size {
            let pivot = (col..size).max_by(|x, y| a[x * size + col].abs().total_cmp(&a[y * size + col].abs()))?;
            // `<=` alone would let a NaN pivot through: test finiteness explicitly.
            let magnitude = a[pivot * size + col].abs();
            if !magnitude.is_finite() || magnitude <= 1e-12 * scale {
                return None;
            }
            if pivot != col {
                for k in 0..size {
                    a.swap(pivot * size + k, col * size + k);
                }
                rhs.swap(pivot, col);
            }
            let diagonal = a[col * size + col];
            for row in col + 1..size {
                let factor = a[row * size + col] / diagonal;
                if factor == 0.0 {
                    continue;
                }
                for k in col..size {
                    a[row * size + k] -= factor * a[col * size + k];
                }
                rhs[row][0] -= factor * rhs[col][0];
                rhs[row][1] -= factor * rhs[col][1];
            }
        }
        let mut solution = vec![[0.0_f64; 2]; size];
        for row in (0..size).rev() {
            let mut acc = rhs[row];
            for k in row + 1..size {
                acc[0] -= a[row * size + k] * solution[k][0];
                acc[1] -= a[row * size + k] * solution[k][1];
            }
            let diagonal = a[row * size + row];
            solution[row] = [acc[0] / diagonal, acc[1] / diagonal];
        }
        if solution.iter().flatten().any(|v| !v.is_finite()) {
            return None;
        }
        let affine = [solution[n], solution[n + 1], solution[n + 2]];
        solution.truncate(n);
        Some(Self { sites, weights: solution, affine })
    }

    /// The value at `x` and its partial derivatives `(∂/∂x, ∂/∂y)`.
    fn eval(&self, x: [f64; 2]) -> ([f64; 2], [f64; 2], [f64; 2]) {
        let [a0, a1, a2] = self.affine;
        let mut value = [a0[0] + a1[0] * x[0] + a2[0] * x[1], a0[1] + a1[1] * x[0] + a2[1] * x[1]];
        let mut d_dx = a1;
        let mut d_dy = a2;
        for (site, w) in self.sites.iter().zip(&self.weights) {
            let (dx, dy) = (x[0] - site[0], x[1] - site[1]);
            let r2 = dx * dx + dy * dy;
            if r2 <= 0.0 {
                continue;
            }
            let log = r2.ln();
            // φ = r² ln r = ½ r² ln r²; ∇φ = (ln r² + 1)·(x - x_i).
            let phi = 0.5 * r2 * log;
            let g = log + 1.0;
            for k in 0..2 {
                value[k] += w[k] * phi;
                d_dx[k] += w[k] * g * dx;
                d_dy[k] += w[k] * g * dy;
            }
        }
        (value, d_dx, d_dy)
    }
}

/// `φ(|a - b|)` of the thin-plate spline.
fn kernel_value(a: [f64; 2], b: [f64; 2]) -> f64 {
    let r2 = (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2);
    if r2 <= 0.0 { 0.0 } else { 0.5 * r2 * r2.ln() }
}

/// The usable contour-grid mapping of a transformation layer (validated by [`ContourMapping::new`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ContourMapping {
    layout: ContourLayout,
    uv_size: [f32; 2],
    /// Flat units per spline unit (the larger box side).
    scale: f64,
    spline: ThinPlate,
}

impl ContourMapping {
    /// The usable mapping of contour `grid` over a source box of `uv_size` (flat units).
    ///
    /// # Errors
    /// [`MappingError::LatticeSize`] for a density / ring count out of range, a handle count that
    /// does not match it, or more than [`CONTOUR_MAX_HANDLES`] handles, [`MappingError::NonFinite`], [`MappingError::InvalidUvSize`],
    /// [`MappingError::NotStarShaped`] when the flat boundary is not star-shaped with respect to the
    /// centre, and [`MappingError::Folded`] when the spline system is singular or the fold rule (file
    /// header) fails.
    pub fn new(grid: &ContourGrid, uv_size: [f32; 2]) -> Result<Self, MappingError> {
        grid.density.check()?;
        let m = grid.ring_len();
        let sides_ok = match grid.density.side_len() {
            Some(n) => m.is_multiple_of(n) && m / n >= 3,
            None => m == grid.density.value(),
        };
        if !sides_ok || grid.rings > CONTOUR_MAX_RINGS || handle_count(m, grid.rings) != Some(grid.points_px.len()) || !within_handle_budget(m, grid.rings) {
            return Err(MappingError::LatticeSize);
        }
        if grid.flat_uv.iter().chain(grid.points_px.iter()).chain(std::iter::once(&grid.centre_uv)).flatten().chain(uv_size.iter()).any(|v| !v.is_finite()) {
            return Err(MappingError::NonFinite);
        }
        if uv_size.iter().any(|side| *side <= 0.0) {
            return Err(MappingError::InvalidUvSize);
        }
        let layout = grid.layout(uv_size);
        let scale = f64::from(uv_size[0].max(uv_size[1]));
        if !layout.is_star_shaped(scale) {
            return Err(MappingError::NotStarShaped);
        }
        let page: Vec<[f64; 2]> = grid.points_px.iter().map(|p| [f64::from(p[0]), f64::from(p[1])]).collect();
        let subdivision = (CONTOUR_BOUNDARY_SAMPLE_BUDGET / m).clamp(1, CONTOUR_MAX_SUBDIVISION);
        let mut sites = Vec::new();
        let mut values = Vec::new();
        let unit = |p: [f64; 2]| [p[0] / scale, p[1] / scale];
        for k in 0..m {
            for j in 0..subdivision {
                // Handle and sample counts are tiny: the conversions are exact.
                let s = k as f64 + j as f64 / subdivision as f64;
                sites.push(unit(layout.boundary_at(s)));
                values.push(ring_curve(&page[..m], grid.density, s));
            }
        }
        let flat = grid.flat_handles(uv_size);
        // Inner rings and the centre: their own handles (the lists share `points_px` order).
        for (flat, page) in flat.iter().zip(&page).skip(m) {
            sites.push(unit([f64::from(flat[0]), f64::from(flat[1])]));
            values.push(*page);
        }
        let spline = ThinPlate::solve(sites, &values).ok_or(MappingError::Folded)?;
        let mapping = Self { layout, uv_size, scale, spline };
        if !mapping.fold_free() {
            return Err(MappingError::Folded);
        }
        Ok(mapping)
    }

    /// The flat layout (boundary curve, centre, rings) this mapping interpolates over.
    #[must_use]
    pub fn layout(&self) -> &ContourLayout {
        &self.layout
    }

    /// The flat size `[width, height]` of the source box.
    #[must_use]
    pub fn uv_size(&self) -> [f32; 2] {
        self.uv_size
    }

    /// The spline at flat point `p` (flat units): value and the derivatives per SPLINE unit.
    fn eval_flat(&self, p: [f64; 2]) -> ([f64; 2], [f64; 2], [f64; 2]) {
        self.spline.eval([p[0] / self.scale, p[1] / self.scale])
    }

    /// The fold rule (file header).
    fn fold_free(&self) -> bool {
        let m = self.layout.ring_len();
        let radial = CONTOUR_FOLD_SAMPLES_PER_RING * (self.layout.rings + 1);
        let mut sign = 0.0_f64;
        let mut check = |p: [f64; 2]| {
            let (_, d_dx, d_dy) = self.eval_flat(p);
            let det = d_dx[0] * d_dy[1] - d_dx[1] * d_dy[0];
            if !det.is_finite() || det.abs() <= CONTOUR_MIN_JACOBIAN_DET_PX2 {
                return false;
            }
            if sign == 0.0 {
                sign = det.signum();
                true
            } else {
                det.signum() == sign
            }
        };
        let mut boundary: Vec<[f32; 2]> = Vec::with_capacity(m * CONTOUR_FOLD_SAMPLES_PER_SEGMENT);
        for k in 0..m * CONTOUR_FOLD_SAMPLES_PER_SEGMENT {
            // Sample counts are tiny: the conversions are exact.
            let s = k as f64 / CONTOUR_FOLD_SAMPLES_PER_SEGMENT as f64;
            let edge = self.layout.boundary_at(s);
            for i in 0..radial {
                let t = i as f64 / radial as f64;
                if !check(self.layout.towards_centre(edge, t)) {
                    return false;
                }
            }
            boundary.push(narrow(self.eval_flat(edge).0));
        }
        check(self.layout.centre) && validate_outline(&boundary).is_ok()
    }

    /// Normalized `(u / W, v / H)` of `uv` when inside the horizon (the mesh's rule).
    fn inside_horizon(&self, uv: [f32; 2]) -> bool {
        let range = -MAX_OUT_OF_BOUNDS_UV..=1.0 + MAX_OUT_OF_BOUNDS_UV;
        range.contains(&(uv[0] / self.uv_size[0])) && range.contains(&(uv[1] / self.uv_size[1]))
    }

    /// The page-px image of flat point `uv`. `None` beyond the horizon (and for a non-finite input).
    #[must_use]
    pub fn forward(&self, uv: [f32; 2]) -> Option<[f32; 2]> {
        if !self.inside_horizon(uv) {
            return None;
        }
        let (p, _, _) = self.eval_flat([f64::from(uv[0]), f64::from(uv[1])]);
        let out = narrow(p);
        out.iter().all(|v| v.is_finite()).then_some(out)
    }

    /// The Jacobian of [`Self::forward`] at `uv`: `[[dx/du, dx/dv], [dy/du, dy/dv]]` in page px per
    /// flat unit. `None` where `forward` has no image.
    #[must_use]
    pub fn jacobian(&self, uv: [f32; 2]) -> Option<[[f32; 2]; 2]> {
        if !self.inside_horizon(uv) {
            return None;
        }
        let (_, d_dx, d_dy) = self.eval_flat([f64::from(uv[0]), f64::from(uv[1])]);
        let k = self.scale;
        let out = [[(d_dx[0] / k) as f32, (d_dy[0] / k) as f32], [(d_dx[1] / k) as f32, (d_dy[1] / k) as f32]];
        out.iter().flatten().all(|v| v.is_finite()).then_some(out)
    }

    /// The flat point whose image is page point `px`: Newton iteration on [`Self::forward`] seeded by
    /// the nearest of a coarse sample (`CONTOUR_INVERSE_SEEDS_PER_SIDE` per side over normalized
    /// `[-0.25, 1.25]²`), halving a step that does not reduce the residual. `None` when it does not
    /// converge within `mesh::MESH_INVERSE_MAX_ITERATIONS` to `mesh::MESH_INVERSE_TOLERANCE_PX`, or
    /// the solution lies beyond the horizon (or `px` is non-finite).
    #[must_use]
    pub fn inverse(&self, px: [f32; 2]) -> Option<[f32; 2]> {
        if !px[0].is_finite() || !px[1].is_finite() {
            return None;
        }
        let target = [f64::from(px[0]), f64::from(px[1])];
        let (w, h) = (f64::from(self.uv_size[0]), f64::from(self.uv_size[1]));
        let residual = |p: [f64; 2]| {
            let (value, d_dx, d_dy) = self.eval_flat(p);
            ([value[0] - target[0], value[1] - target[1]], d_dx, d_dy)
        };
        let norm = |r: [f64; 2]| r[0].hypot(r[1]);
        let last = (CONTOUR_INVERSE_SEEDS_PER_SIDE - 1) as f64;
        let mut seed = ([0.0, 0.0], f64::INFINITY);
        for j in 0..CONTOUR_INVERSE_SEEDS_PER_SIDE {
            for i in 0..CONTOUR_INVERSE_SEEDS_PER_SIDE {
                // Seed counts are tiny: the conversions are exact.
                let p = [(-0.25 + 1.5 * i as f64 / last) * w, (-0.25 + 1.5 * j as f64 / last) * h];
                let distance = norm(residual(p).0);
                if distance < seed.1 {
                    seed = (p, distance);
                }
            }
        }
        let mut p = seed.0;
        let mut converged = false;
        for _ in 0..MESH_INVERSE_MAX_ITERATIONS {
            let (r, d_dx, d_dy) = residual(p);
            let error = norm(r);
            if !error.is_finite() {
                return None;
            }
            if error <= MESH_INVERSE_TOLERANCE_PX {
                converged = true;
                break;
            }
            let det = d_dx[0] * d_dy[1] - d_dx[1] * d_dy[0];
            if !det.is_finite() || det.abs() <= f64::EPSILON {
                return None;
            }
            // Solve J · δ = -r in spline units (Cramer), then back to flat units.
            let dx = (-r[0] * d_dy[1] + r[1] * d_dy[0]) / det * self.scale;
            let dy = (-d_dx[0] * r[1] + d_dx[1] * r[0]) / det * self.scale;
            let mut factor = 1.0;
            let mut accepted = false;
            for _ in 0..8 {
                let next = [p[0] + dx * factor, p[1] + dy * factor];
                if norm(residual(next).0) < error {
                    p = next;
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
        if !converged && norm(residual(p).0) > MESH_INVERSE_TOLERANCE_PX {
            return None;
        }
        let uv = narrow(p);
        self.inside_horizon(uv).then_some(uv)
    }

    /// `polygon` (flat, closed) with every edge subdivided into pieces spanning at most
    /// `1 / CONTOUR_OUTLINE_PIECES_PER_BOX` of the box along either axis: the page image of the result
    /// follows the curved image of each straight flat edge. Vertex `0` stays vertex `0`, and the input
    /// vertices keep their order.
    #[must_use]
    pub fn densify_flat(&self, polygon: &[[f32; 2]]) -> Vec<[f32; 2]> {
        let n = polygon.len();
        let mut out = Vec::with_capacity(n.saturating_mul(4));
        for i in 0..n {
            let (a, b) = (polygon[i], polygon[(i + 1) % n]);
            let span = ((b[0] - a[0]).abs() / self.uv_size[0]).max((b[1] - a[1]).abs() / self.uv_size[1]);
            // A float count clamped into `1..=CONTOUR_OUTLINE_MAX_PIECES` before the conversion (NaN
            // becomes the lower bound), so the cast neither truncates a meaningful value nor overflows.
            let wanted = (span * CONTOUR_OUTLINE_PIECES_PER_BOX as f32).ceil();
            let pieces = if wanted.is_finite() { wanted.clamp(1.0, CONTOUR_OUTLINE_MAX_PIECES as f32) as usize } else { 1 };
            for k in 0..pieces {
                let f = k as f32 / pieces as f32;
                out.push([a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f]);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layer_model::surface::source;

    /// A contour grid over `points` (normalized source, box `uv_size`) with page handles `page_of` of
    /// the flat handles.
    fn grid_of(points: &[[f32; 2]], smooth: bool, density: ContourDensity, rings: usize, page_of: impl Fn([f32; 2]) -> [f32; 2]) -> (ContourGrid, [f32; 2]) {
        let uv_size = source::source_size(points, smooth);
        let (flat_uv, centre_uv) = layout_from_source(points, smooth, density, uv_size).expect("a star-shaped source");
        let mut grid = ContourGrid { density, rings, flat_uv, centre_uv, points_px: Vec::new() };
        grid.points_px = grid.flat_handles(uv_size).into_iter().map(page_of).collect();
        (grid, uv_size)
    }

    fn affine(p: [f32; 2]) -> [f32; 2] {
        [30.0 + 1.2 * p[0] + 0.3 * p[1], 50.0 - 0.2 * p[0] + 0.9 * p[1]]
    }

    fn close(a: [f32; 2], b: [f32; 2], tol: f32) -> bool {
        (a[0] - b[0]).abs() <= tol && (a[1] - b[1]).abs() <= tol
    }

    /// The 200 × 100 rectangle with its top-middle handle (per_side 1) raised by 30 px.
    fn bent_rectangle(rings: usize) -> (ContourMapping, ContourGrid, [f32; 2]) {
        let (mut grid, uv_size) = grid_of(&source::rectangle(200.0, 100.0), false, ContourDensity::PerSide(1), rings, |p| p);
        grid.points_px[1][1] -= 30.0;
        (ContourMapping::new(&grid, uv_size).expect("usable"), grid, uv_size)
    }

    #[test]
    fn handle_layout_and_roles() {
        let (grid, _) = grid_of(&source::triangle(90.0, 60.0), false, ContourDensity::PerSide(2), 0, |p| p);
        assert_eq!(grid.points_px.len(), 9, "a triangle with two extra handles per side");
        assert_eq!(grid.side_starts(), vec![0, 3, 6]);
        assert_eq!(grid.handle(3), Some(ContourHandle::Boundary { index: 3, side_start: true }));
        assert_eq!(grid.handle(4), Some(ContourHandle::Boundary { index: 4, side_start: false }));
        assert_eq!(grid.handle(9), None);
        let (grid, _) = grid_of(&source::rectangle(40.0, 20.0), false, ContourDensity::PerSide(0), 2, |p| p);
        assert_eq!(grid.points_px.len(), 4 * 3 + 1);
        assert_eq!(grid.handle(5), Some(ContourHandle::Inner { ring: 1, index: 1 }));
        assert_eq!(grid.handle(12), Some(ContourHandle::Centre));
        let (grid, _) = grid_of(&source::smooth_ellipse(80.0, 50.0, 6, 0.0), true, ContourDensity::Count(8), 0, |p| p);
        assert!(grid.side_starts().is_empty());
        assert_eq!(grid.ring_len(), 8);
        // Smooth handles lie on the flattened curve and are evenly spaced by arc length.
        let polygon = source::shape_polygon(&source::smooth_ellipse(80.0, 50.0, 6, 0.0), true).into_owned();
        let on_curve = |p: [f32; 2]| polygon.iter().zip(polygon.iter().cycle().skip(1)).any(|(a, b)| {
            let (ab, ap) = ([b[0] - a[0], b[1] - a[1]], [p[0] - a[0], p[1] - a[1]]);
            (ab[0] * ap[1] - ab[1] * ap[0]).abs() <= 1e-2 * ab[0].hypot(ab[1]) && (ap[0] * ab[0] + ap[1] * ab[1]) >= -1e-3 && ap[0].hypot(ap[1]) <= ab[0].hypot(ab[1]) + 1e-3
        });
        assert!(grid.flat_handles([80.0, 50.0]).iter().all(|p| on_curve(*p)));
    }

    #[test]
    fn an_affine_handle_set_is_reproduced_exactly() {
        for rings in [0, 2] {
            let (grid, uv_size) = grid_of(&source::rectangle(200.0, 100.0), false, ContourDensity::PerSide(1), rings, affine);
            let mapping = ContourMapping::new(&grid, uv_size).expect("usable");
            for uv in [[0.0, 0.0], [37.0, 81.0], [199.0, 3.0], [-40.0, 120.0], [100.0, 50.0]] {
                assert!(close(mapping.forward(uv).expect("inside the horizon"), affine(uv), 2e-3), "{uv:?}");
                let j = mapping.jacobian(uv).expect("inside");
                assert!(close(j[0], [1.2, 0.3], 1e-4) && close(j[1], [-0.2, 0.9], 1e-4), "{j:?}");
            }
        }
    }

    #[test]
    fn handles_are_exact_and_inverse_round_trips() {
        for rings in [0, 1, 3] {
            let (mut grid, uv_size) = grid_of(&source::rectangle(200.0, 100.0), false, ContourDensity::PerSide(2), rings, |p| [p[0] + 10.0, p[1] + 20.0]);
            grid.points_px[1][1] -= 25.0;
            grid.points_px[7][0] += 15.0;
            if rings >= 1 {
                let last = grid.points_px.len() - 1;
                grid.points_px[last] = [grid.points_px[last][0] + 5.0, grid.points_px[last][1] - 4.0];
                grid.points_px[12][1] += 5.0;
            }
            let mapping = ContourMapping::new(&grid, uv_size).unwrap_or_else(|err| panic!("rings {rings}: {err}"));
            for (flat, page) in grid.flat_handles(uv_size).iter().zip(&grid.points_px) {
                assert!(close(mapping.forward(*flat).expect("inside"), *page, 1e-3), "rings {rings}: {flat:?}");
            }
            for j in -2..=12 {
                for i in -2..=12 {
                    let uv = [i as f32 * 20.0, j as f32 * 10.0];
                    let px = mapping.forward(uv).expect("inside the horizon");
                    let back = mapping.inverse(px).unwrap_or_else(|| panic!("rings {rings}: no preimage of {uv:?}"));
                    assert!(close(back, uv, 1e-2), "rings {rings}: {uv:?} -> {back:?}");
                }
            }
            // The horizon: normalized beyond 1 + MAX_OUT_OF_BOUNDS_UV has no image.
            assert!(mapping.forward([-0.95 * 200.0, 50.0]).is_none());
            assert!(mapping.forward([-0.5 * 200.0, 50.0]).is_some());
        }
    }

    #[test]
    fn jacobian_matches_finite_differences() {
        let (mapping, _, _) = bent_rectangle(1);
        let h = 1e-2_f32;
        for uv in [[20.0, 30.0], [100.0, 50.0], [180.0, 90.0], [-30.0, 40.0]] {
            let j = mapping.jacobian(uv).expect("inside");
            let f = |p: [f32; 2]| mapping.forward(p).expect("inside");
            let (pu, mu) = (f([uv[0] + h, uv[1]]), f([uv[0] - h, uv[1]]));
            let (pv, mv) = (f([uv[0], uv[1] + h]), f([uv[0], uv[1] - h]));
            let du = [(pu[0] - mu[0]) / (2.0 * h), (pu[1] - mu[1]) / (2.0 * h)];
            let dv = [(pv[0] - mv[0]) / (2.0 * h), (pv[1] - mv[1]) / (2.0 * h)];
            assert!(close([j[0][0], j[1][0]], du, 2e-2) && close([j[0][1], j[1][1]], dv, 2e-2), "{uv:?}: {j:?} vs {du:?} {dv:?}");
        }
    }

    /// The top side bends smoothly through its middle handle, the corner stays a corner, the
    /// untouched right side stays (nearly) straight, and with no rings there is no crease along the
    /// corner -> centre spoke.
    #[test]
    fn corners_stay_corners_sides_are_smooth_and_no_spoke_crease() {
        let (mapping, _, _) = bent_rectangle(0);
        let f = |p: [f32; 2]| mapping.forward(p).expect("inside");
        let slope = |a: [f32; 2], b: [f32; 2]| (b[1] - a[1]) / (b[0] - a[0]);
        // C1 through the top-middle handle (u = 100).
        let (left, right) = (slope(f([99.0, 0.0]), f([99.9, 0.0])), slope(f([100.1, 0.0]), f([101.0, 0.0])));
        assert!((left - right).abs() < 2e-2, "top side slope {left} vs {right}");
        assert!(close(f([100.0, 0.0]), [100.0, -30.0], 1e-3));
        // The TR corner: the top side arrives going down-right, the right side leaves straight down.
        let top = f([199.0, 0.0]);
        let corner = f([200.0, 0.0]);
        let down = f([200.0, 1.0]);
        let (a, b) = ([corner[0] - top[0], corner[1] - top[1]], [down[0] - corner[0], down[1] - corner[1]]);
        let turn = (a[0] * b[1] - a[1] * b[0]).atan2(a[0] * b[0] + a[1] * b[1]);
        assert!(turn.abs() > 0.5, "a corner, turn {turn}");
        // The right side stays straight within a fraction of a pixel.
        let worst = (0..=20).map(|k| (f([200.0, k as f32 * 5.0])[0] - 200.0).abs()).fold(0.0_f32, f32::max);
        assert!(worst < 0.5, "right side bows by {worst} px");
        // No crease along the TR corner -> centre spoke: the Jacobian on both sides of it agrees to
        // first order in the offset.
        let centre = mapping.layout().centre();
        let eps = 0.05_f32;
        for t in [0.2_f32, 0.5, 0.8] {
            let p = [200.0 + (centre[0] - 200.0) * t, (centre[1]) * t];
            let dir = [centre[0] - 200.0, centre[1]];
            let normal = { let n = dir[0].hypot(dir[1]); [-dir[1] / n, dir[0] / n] };
            let ja = mapping.jacobian([p[0] + normal[0] * eps, p[1] + normal[1] * eps]).expect("inside");
            let jb = mapping.jacobian([p[0] - normal[0] * eps, p[1] - normal[1] * eps]).expect("inside");
            let jump = ja.iter().flatten().zip(jb.iter().flatten()).map(|(x, y)| (x - y).abs()).fold(0.0_f32, f32::max);
            assert!(jump < 1e-2, "Jacobian jump {jump} across the spoke at t {t}");
        }
    }

    #[test]
    fn the_centre_is_non_degenerate() {
        let (mut grid, uv_size) = grid_of(&source::rectangle(200.0, 100.0), false, ContourDensity::PerSide(1), 1, |p| p);
        let last = grid.points_px.len() - 1;
        grid.points_px[last] = [115.0, 40.0];
        let mapping = ContourMapping::new(&grid, uv_size).expect("usable");
        let c = mapping.layout().centre();
        assert!(close(mapping.forward(c).expect("inside"), [115.0, 40.0], 1e-3));
        let j = mapping.jacobian(c).expect("inside");
        let det = j[0][0] * j[1][1] - j[0][1] * j[1][0];
        assert!(det > 0.2, "det at the centre {det}");
        let h = 1e-2_f32;
        let f = |p: [f32; 2]| mapping.forward(p).expect("inside");
        for dir in [[1.0, 0.0], [0.0, 1.0], [0.6, 0.8], [-0.8, 0.6]] {
            let (a, b) = (f([c[0] + dir[0] * h, c[1] + dir[1] * h]), f([c[0] - dir[0] * h, c[1] - dir[1] * h]));
            let numeric = [(a[0] - b[0]) / (2.0 * h), (a[1] - b[1]) / (2.0 * h)];
            let exact = [j[0][0] * dir[0] + j[0][1] * dir[1], j[1][0] * dir[0] + j[1][1] * dir[1]];
            assert!(close(numeric, exact, 1e-2), "direction {dir:?}: {numeric:?} vs {exact:?}");
        }
    }

    #[test]
    fn a_smooth_contour_is_periodic() {
        let points = source::smooth_ellipse(160.0, 100.0, 8, 0.0);
        let (mut grid, uv_size) = grid_of(&points, true, ContourDensity::Count(8), 0, |p| p);
        grid.points_px[0][1] -= 20.0;
        let mapping = ContourMapping::new(&grid, uv_size).expect("usable");
        let layout = mapping.layout();
        // The contour curve is C1 through handle 0 (where the period wraps) and through handle 3: the
        // one-sided slopes from either side agree (f64, so the step can be small; a kink would differ
        // by O(1)).
        let g = |x: f64| mapping.eval_flat(layout.boundary_at(x.rem_euclid(8.0))).0;
        for s in [0.0_f64, 3.0] {
            let h = 1e-5_f64;
            let (before, after) = ((g(s)[1] - g(s - h)[1]) / h, (g(s + h)[1] - g(s)[1]) / h);
            let (before_x, after_x) = ((g(s)[0] - g(s - h)[0]) / h, (g(s + h)[0] - g(s)[0]) / h);
            assert!((before - after).abs() < 0.05 && (before_x - after_x).abs() < 0.05, "s {s}: ({before_x}, {before}) vs ({after_x}, {after})");
        }
        assert!(close(layout.flat_point(8.0, 0.0), layout.flat_point(0.0, 0.0), 1e-4));
        assert!(close(layout.flat_point(2.0, 1.0), layout.centre(), 1e-4));
    }

    #[test]
    fn folding_and_mis_sized_grids_are_refused() {
        let (mut grid, uv_size) = grid_of(&source::rectangle(200.0, 100.0), false, ContourDensity::PerSide(1), 0, |p| p);
        // The top-middle handle dragged far below the bottom side folds the map.
        grid.points_px[1] = [100.0, 260.0];
        assert_eq!(ContourMapping::new(&grid, uv_size), Err(MappingError::Folded));
        let (mut grid, _) = grid_of(&source::rectangle(200.0, 100.0), false, ContourDensity::PerSide(1), 0, |p| p);
        grid.points_px.pop();
        assert_eq!(ContourMapping::new(&grid, uv_size), Err(MappingError::LatticeSize));
        let (mut grid, _) = grid_of(&source::rectangle(200.0, 100.0), false, ContourDensity::PerSide(1), 0, |p| p);
        grid.density = ContourDensity::PerSide(9);
        assert_eq!(ContourMapping::new(&grid, uv_size), Err(MappingError::LatticeSize));
        assert_eq!(layout_from_source(&source::rectangle(20.0, 10.0), false, ContourDensity::Count(8), [20.0, 10.0]), Err(MappingError::LatticeSize), "a count on a polygon");
        assert_eq!(layout_from_source(&source::rectangle(20.0, 10.0), true, ContourDensity::Count(3), [20.0, 10.0]), Err(MappingError::LatticeSize));
    }

    #[test]
    fn a_source_that_is_not_star_shaped_is_refused() {
        // A comb: two deep slots, no point sees the whole boundary.
        let comb = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 90.0], [20.0, 90.0], [20.0, 0.0], [30.0, 0.0], [30.0, 90.0], [40.0, 90.0], [40.0, 0.0], [50.0, 0.0], [50.0, 100.0], [0.0, 100.0]];
        assert_eq!(layout_from_source(&comb, false, ContourDensity::PerSide(1), [50.0, 100.0]), Err(MappingError::NotStarShaped));
        // A concave but star-shaped "L" is accepted; its centre is moved into the kernel.
        let l_shape = vec![[0.0, 0.0], [30.0, 0.0], [30.0, 70.0], [100.0, 70.0], [100.0, 100.0], [0.0, 100.0]];
        let (flat, centre) = layout_from_source(&l_shape, false, ContourDensity::PerSide(1), [100.0, 100.0]).expect("star-shaped");
        assert_eq!(flat.len(), 12);
        assert!(centre[0] < 0.3 && centre[1] > 0.7, "centre {centre:?} in the kernel");
        // A stored grid whose flat boundary is not star-shaped about its centre is refused.
        let (mut grid, uv_size) = grid_of(&source::rectangle(200.0, 100.0), false, ContourDensity::PerSide(0), 0, |p| p);
        grid.centre_uv = [1.5, 0.5];
        assert_eq!(ContourMapping::new(&grid, uv_size), Err(MappingError::NotStarShaped));
    }

    #[test]
    fn records_round_trip() {
        let (grid, uv_size) = grid_of(&source::rectangle(20.0, 10.0), false, ContourDensity::PerSide(0), 0, |p| p);
        assert_eq!(ContourGrid::of_rec(&grid.to_rec(uv_size)), Some(grid.clone()));
        let mut both = grid.to_rec(uv_size);
        both.count = Some(8);
        assert_eq!(ContourGrid::of_rec(&both), None);
    }
}
