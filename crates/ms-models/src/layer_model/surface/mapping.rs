/*
File: crates/ms-models/src/layer_model/surface/mapping.rs

Purpose:
The mapping of a transformation layer between its flat surface space `(u, v)` and page pixels, and
the ONE generic value every consumer uses (`SurfaceMapping`): the exact 4-point homography
(«Перспектива», `Homography`), the smooth grid warp («Сетка по прямоугольнику», `mesh::MeshMapping`)
or the contour-grid warp («Сетка по контуру», `contour::ContourMapping`). The on-disk
mapping is a tagged type (`manifest::SurfaceMappingRec`), so later kinds join without a data change.

Key items:
- `SurfaceMapping` — the usable mapping of a record: forward, inverse, Jacobian, `uv_size`,
  `lattice` (sampling at a lattice), `densify_flat` (outline densification of the curved kinds).
- `Homography` — forward `(u, v) -> px`, inverse `px -> (u, v)`, Jacobian; built on
  `geometry::QuadHomography` (the crate's one homography), scaled by the surface's `uv_size`.
- `MappingError` — why a mapping record does not give a usable mapping.

Notes:
Homography: forward and inverse are defined only on the quad's own side of the horizon: a point
whose projective denominator is not positive (`<= HORIZON_EPS`) has no image, and `None` is
returned. The inverse is evaluated in f64 from the forward coefficients, so `forward(inverse(p))`
reproduces `p` to f32 rounding inside the quad. The mesh's horizon and inverse: `mesh.rs`; the
contour grid's: `contour.rs`. Pure: no I/O, no logging.
*/

use std::sync::Arc;

use crate::layer_model::geometry::QuadHomography;
use super::contour::{ContourGrid, ContourMapping};
use super::mesh::MeshMapping;
use crate::layer_model::manifest::{HomographyRec, MeshRec, SurfaceMappingRec};

/// A projective denominator at or below this is on (or beyond) the horizon: no image.
const HORIZON_EPS: f32 = 1e-6;

/// The smallest corner turn (|cross product| of consecutive edges, px²) a usable quad must have:
/// below it the quad is collapsed onto a line or has a straight corner.
const MIN_CORNER_CROSS_PX2: f32 = 1e-3;

/// Why a mapping record does not yield a usable mapping. Each makes the surface inert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MappingError {
    /// The record's kind is not one this build knows (kept verbatim on disk).
    #[error("unknown mapping kind")]
    UnknownKind,
    /// A quad corner or a `uv_size` component is NaN or infinite.
    #[error("mapping holds a non-finite value")]
    NonFinite,
    /// `uv_size` has a side that is not strictly positive.
    #[error("mapping uv_size must be positive")]
    InvalidUvSize,
    /// The quad is not strictly convex (collapsed, self-intersecting, or with a straight / reflex
    /// corner), so the homography would fold or reach its horizon inside the quad.
    #[error("mapping quad is not strictly convex")]
    NotConvex,
    /// A mesh lattice side is outside `mesh::MESH_MIN_SIDE..=mesh::MESH_MAX_SIDE`, or the point
    /// count is not `cols * rows`; or a contour grid's density / ring count is out of range, of the
    /// other source kind, or does not match its handle count (`contour.rs`).
    #[error("grid has an invalid handle count")]
    LatticeSize,
    /// The mesh or contour grid folds over itself (the Jacobian changes sign or collapses somewhere,
    /// or its boundary crosses itself: the fold rule of `mesh.rs` / `contour.rs`).
    #[error("grid folds over itself")]
    Folded,
    /// The contour grid's source (or its flat boundary curve) is not star-shaped with respect to a
    /// centre, so its inner rings cannot shrink toward one (`contour.rs`).
    #[error("source is not star-shaped")]
    NotStarShaped,
}

/// The usable mapping of a transformation layer, whatever its kind. Cheap to clone (the mesh lattice
/// is shared). Every consumer (binding, materialization, outline, the tabs' previews and drags) goes
/// through it, never through a concrete kind.
#[derive(Debug, Clone, PartialEq)]
pub enum SurfaceMapping {
    /// «Перспектива»: the exact 4-point homography.
    Homography(Homography),
    /// «Сетка по прямоугольнику»: the smooth lattice warp.
    Mesh(Arc<MeshMapping>),
    /// «Сетка по контуру»: the smooth warp through handles on the source contour.
    Contour(Arc<ContourMapping>),
}

impl SurfaceMapping {
    /// The usable mapping of an on-disk mapping record (as stored: a mesh with `interior == false`
    /// is NOT re-derived here; the body builders store it canonical).
    ///
    /// # Errors
    /// [`MappingError::UnknownKind`] for a kind this build does not know;
    /// [`MappingError::LatticeSize`] for a contour record naming both or neither of `per_side` /
    /// `count`; otherwise as [`Homography::from_quad`] / [`MeshMapping::new`] /
    /// [`ContourMapping::new`].
    pub fn from_rec(rec: &SurfaceMappingRec) -> Result<Self, MappingError> {
        match rec {
            SurfaceMappingRec::Homography(HomographyRec { quad_px, uv_size }) => Homography::from_quad(*quad_px, *uv_size).map(Self::Homography),
            SurfaceMappingRec::Mesh(MeshRec { cols, rows, points_px, uv_size, interior: _ }) => MeshMapping::new(*cols, *rows, points_px, *uv_size).map(|mesh| Self::Mesh(Arc::new(mesh))),
            SurfaceMappingRec::Contour(rec) => {
                let grid = ContourGrid::of_rec(rec).ok_or(MappingError::LatticeSize)?;
                ContourMapping::new(&grid, rec.uv_size).map(|contour| Self::Contour(Arc::new(contour)))
            }
            SurfaceMappingRec::Unknown(_) => Err(MappingError::UnknownKind),
        }
    }

    /// The page-px image of flat point `uv`; `None` beyond the horizon (per kind).
    #[must_use]
    pub fn forward(&self, uv: [f32; 2]) -> Option<[f32; 2]> {
        match self {
            Self::Homography(h) => h.forward(uv),
            Self::Mesh(m) => m.forward(uv),
            Self::Contour(c) => c.forward(uv),
        }
    }

    /// The flat point whose image is page point `px`; `None` when it has none within the horizon.
    #[must_use]
    pub fn inverse(&self, px: [f32; 2]) -> Option<[f32; 2]> {
        match self {
            Self::Homography(h) => h.inverse(px),
            Self::Mesh(m) => m.inverse(px),
            Self::Contour(c) => c.inverse(px),
        }
    }

    /// The Jacobian of [`Self::forward`] at `uv` (`[[dx/du, dx/dv], [dy/du, dy/dv]]`, page px per
    /// flat unit); `None` where `forward` has no image.
    #[must_use]
    pub fn jacobian(&self, uv: [f32; 2]) -> Option<[[f32; 2]; 2]> {
        match self {
            Self::Homography(h) => h.jacobian(uv),
            Self::Mesh(m) => m.jacobian(uv),
            Self::Contour(c) => c.jacobian(uv),
        }
    }

    /// The flat size `[width, height]` of the surface rectangle.
    #[must_use]
    pub fn uv_size(&self) -> [f32; 2] {
        match self {
            Self::Homography(h) => h.uv_size(),
            Self::Mesh(m) => m.uv_size(),
            Self::Contour(c) => c.uv_size(),
        }
    }

    /// Whether the mapping keeps straight flat segments straight (a homography): then an outline is
    /// the image of its vertices alone; otherwise (mesh, contour grid) flat edges must be densified
    /// first ([`Self::densify_flat`]).
    #[must_use]
    pub fn keeps_lines_straight(&self) -> bool {
        matches!(self, Self::Homography(_))
    }

    /// A flat closed polygon prepared for mapping: unchanged for a homography (exact: lines stay
    /// lines), every edge subdivided for a mesh (`MeshMapping::densify_flat`) or a contour grid
    /// (`ContourMapping::densify_flat`).
    #[must_use]
    pub fn densify_flat<'a>(&self, polygon: &'a [[f32; 2]]) -> std::borrow::Cow<'a, [[f32; 2]]> {
        match self {
            Self::Homography(_) => std::borrow::Cow::Borrowed(polygon),
            Self::Mesh(m) => std::borrow::Cow::Owned(m.densify_flat(polygon)),
            Self::Contour(c) => std::borrow::Cow::Owned(c.densify_flat(polygon)),
        }
    }

    /// This mapping sampled at a `cols × rows` lattice (row-major, page px) at uniform flat
    /// parameters (`mesh::sample_lattice`): the lattice a switch to the grid mode or a count change
    /// starts from. `None` when a sample has no image.
    #[must_use]
    pub fn lattice(&self, cols: usize, rows: usize) -> Option<Vec<[f32; 2]>> {
        super::mesh::sample_lattice(cols, rows, self.uv_size(), |uv| self.forward(uv))
    }
}

/// The exact homography of a transformation layer: flat `(u, v)` in `[0, uv_size[0]] x [0, uv_size[1]]`
/// maps onto the quad (CLOCKWISE TL, TR, BR, BL in page px), and extends projectively beyond it up
/// to the horizon.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Homography {
    quad_px: [[f32; 2]; 4],
    uv_size: [f32; 2],
    unit: QuadHomography,
    /// Inverse of `unit.matrix()` (f64), mapping homogeneous page px to the unit square.
    inverse: [[f64; 3]; 3],
}

impl Homography {
    /// The homography taking the flat rectangle of `uv_size` onto `quad_px` (CLOCKWISE TL, TR, BR,
    /// BL; a mirrored, counter-clockwise quad is accepted too).
    ///
    /// # Errors
    /// [`MappingError::NonFinite`], [`MappingError::InvalidUvSize`] or [`MappingError::NotConvex`].
    pub fn from_quad(quad_px: [[f32; 2]; 4], uv_size: [f32; 2]) -> Result<Self, MappingError> {
        if quad_px.iter().flatten().chain(uv_size.iter()).any(|v| !v.is_finite()) {
            return Err(MappingError::NonFinite);
        }
        if uv_size.iter().any(|side| *side <= 0.0) {
            return Err(MappingError::InvalidUvSize);
        }
        if !strictly_convex(&quad_px) {
            return Err(MappingError::NotConvex);
        }
        let unit = QuadHomography::of_quad(quad_px).ok_or(MappingError::NotConvex)?;
        let inverse = invert3(unit.matrix()).ok_or(MappingError::NotConvex)?;
        Ok(Self { quad_px, uv_size, unit, inverse })
    }

    /// The quad (page px, clockwise TL, TR, BR, BL) the flat rectangle maps onto.
    #[must_use]
    pub fn quad_px(&self) -> [[f32; 2]; 4] {
        self.quad_px
    }

    /// The flat size `[width, height]` of the surface rectangle.
    #[must_use]
    pub fn uv_size(&self) -> [f32; 2] {
        self.uv_size
    }

    /// The page-px image of flat point `uv`. `None` at or beyond the horizon (and for a non-finite
    /// input). Unclamped: a point outside the flat rectangle maps outside the quad.
    #[must_use]
    pub fn forward(&self, uv: [f32; 2]) -> Option<[f32; 2]> {
        let (s, t) = (uv[0] / self.uv_size[0], uv[1] / self.uv_size[1]);
        if !s.is_finite() || !t.is_finite() || self.unit.denominator(s, t) <= HORIZON_EPS {
            return None;
        }
        self.unit.point(s, t)
    }

    /// The flat point whose image is page point `px`. `None` when `px` has no preimage on the quad's
    /// side of the horizon (or is non-finite).
    #[must_use]
    pub fn inverse(&self, px: [f32; 2]) -> Option<[f32; 2]> {
        if !px[0].is_finite() || !px[1].is_finite() {
            return None;
        }
        let (x, y) = (f64::from(px[0]), f64::from(px[1]));
        let m = &self.inverse;
        let su = m[0][0] * x + m[0][1] * y + m[0][2];
        let sv = m[1][0] * x + m[1][1] * y + m[1][2];
        let sw = m[2][0] * x + m[2][1] * y + m[2][2];
        if sw.abs() <= f64::from(HORIZON_EPS) {
            return None;
        }
        let (s, t) = (su / sw, sv / sw);
        // The f64 -> f32 narrowing is the documented output precision (page and flat coordinates are
        // far inside f32's range for any real page; an out-of-range value becomes ±inf and is
        // rejected just below).
        let (s, t) = (s as f32, t as f32);
        if !s.is_finite() || !t.is_finite() || self.unit.denominator(s, t) <= HORIZON_EPS {
            return None;
        }
        Some([s * self.uv_size[0], t * self.uv_size[1]])
    }

    /// The Jacobian of [`Self::forward`] at `uv`: `[[dx/du, dx/dv], [dy/du, dy/dv]]` in page px per
    /// flat unit. Converts a page-px nudge into a flat step (`J⁻¹ · Δpx`). `None` where `forward`
    /// has no image.
    #[must_use]
    pub fn jacobian(&self, uv: [f32; 2]) -> Option<[[f32; 2]; 2]> {
        let [x, y] = self.forward(uv)?;
        let (s, t) = (uv[0] / self.uv_size[0], uv[1] / self.uv_size[1]);
        let w = self.unit.denominator(s, t);
        let [[a, b, _], [d, e, _], [g, h, _]] = self.unit.matrix();
        // d/ds of (a·s + b·t + c) / w is (a - x·g) / w; likewise for t and for y. The flat
        // coordinates are s·W, t·H, so each column is divided by its side.
        let (width, height) = (self.uv_size[0], self.uv_size[1]);
        Some([
            [(a - x * g) / w / width, (b - x * h) / w / height],
            [(d - y * g) / w / width, (e - y * h) / w / height],
        ])
    }
}

/// Whether the quad (in either winding) turns the same way, by more than `MIN_CORNER_CROSS_PX2`, at
/// every corner: strictly convex and not self-intersecting.
fn strictly_convex(quad: &[[f32; 2]; 4]) -> bool {
    let crosses: Vec<f32> = (0..4)
        .map(|i| {
            let p0 = quad[i];
            let p1 = quad[(i + 1) % 4];
            let p2 = quad[(i + 2) % 4];
            (p1[0] - p0[0]) * (p2[1] - p1[1]) - (p1[1] - p0[1]) * (p2[0] - p1[0])
        })
        .collect();
    let all_positive = crosses.iter().all(|c| *c > MIN_CORNER_CROSS_PX2);
    let all_negative = crosses.iter().all(|c| *c < -MIN_CORNER_CROSS_PX2);
    // Four same-sign turns can still wind twice (a self-intersecting star) only with more than four
    // vertices; a quad with four same-sign turns is simple.
    all_positive || all_negative
}

/// Inverse of a 3×3 matrix in f64 (adjugate / determinant). `None` for a singular matrix.
fn invert3(m: [[f32; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    let m = m.map(|row| row.map(f64::from));
    let cofactor = |r0: usize, r1: usize, c0: usize, c1: usize| m[r0][c0] * m[r1][c1] - m[r0][c1] * m[r1][c0];
    let c00 = cofactor(1, 2, 1, 2);
    let c01 = -cofactor(1, 2, 0, 2);
    let c02 = cofactor(1, 2, 0, 1);
    let det = m[0][0] * c00 + m[0][1] * c01 + m[0][2] * c02;
    if !det.is_finite() || det.abs() <= 1e-12 {
        return None;
    }
    let c10 = -cofactor(0, 2, 1, 2);
    let c11 = cofactor(0, 2, 0, 2);
    let c12 = -cofactor(0, 2, 0, 1);
    let c20 = cofactor(0, 1, 1, 2);
    let c21 = -cofactor(0, 1, 0, 2);
    let c22 = cofactor(0, 1, 0, 1);
    // inverse = adjugate / det, adjugate = transposed cofactor matrix.
    Some([
        [c00 / det, c10 / det, c20 / det],
        [c01 / det, c11 / det, c21 / det],
        [c02 / det, c12 / det, c22 / det],
    ])
}
