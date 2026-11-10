/*
File: crates/ms-models/src/layer_model/surface/mod.rs

Purpose:
Transformation layers («Слой трансформации», internally "surfaces"): a layer node that renders
nothing itself but warps the raster / text layers bound to it. This module owns everything about
them that is not drawing: the in-memory body, the flat-space mapping math, the binding rule, the
materialization of a bound layer's page geometry, the outline clip coverage and the `LayerDoc`
operations that keep bindings and materialized geometry consistent.

Main responsibilities (one file each):
- `mapping`  — `SurfaceMapping`, the generic usable mapping (flat `(u, v)` <-> page px, Jacobian)
  over its kinds: `Homography` (over `geometry::QuadHomography`), the mesh and the contour grid.
- `mesh`     — the grid (mesh) mapping: Catmull-Rom lattice warp, Newton inverse, fold rule, the
  derived (Coons) interior, lattice sampling, outline densification.
- `contour`  — the contour-grid mapping: handles on the source contour (+ inner rings, centre), the
  flat layout and its star-shape rule, thin-plate-spline warp, Newton inverse, fold rule.
- `source`   — the flat SOURCE (a polygon or a smooth closed curve through control points): the one
  shape-polygon rule, normalization, presets, derived page outline, relative re-placement of
  bindings when its box changes, building a body from grid + source.
- `geometry` — outline polygon rules (validity, point-in-polygon, segment crossing, bounds).
- `binding`  — which surface a layer binds to (`resolve`) and its flat placement (`bind`).
- `materialize` — a binding -> the layer's page `TransformRec` + adaptive deform mesh.
- `clip`     — anti-aliased outline coverage for the consumers' outline clip.
- `doc_ops`  — `LayerDoc` mutators: `set_layer_placement`, `set_layer_warp_disabled`, the refits,
  `add_surface`, `remove_surface`, the grid writes (`set_surface_grid`, `set_surface_quad`,
  `set_surface_mesh_points`, `set_surface_mode`, `set_surface_mesh_size`,
  `set_surface_mesh_interior`, `set_surface_contour_points`, `set_surface_contour_counts`),
  `set_surface_source`,
  `set_surface_source_display`, `set_surface_params`, the page's persisted surface state
  (`SurfacesEdit`).

Key types: `SurfaceBody`, `SurfaceShape`, `SurfaceGrid`, `MeshGrid`, `ContourGrid`, `SurfaceMode`, `SurfaceParamsValue`, `SurfaceSpec`, `PlacementIntent`,
`PlacementError`, `SurfaceEditError`.

Notes:
On disk a surface is a side table (`PageLayers.surfaces`), in memory a `LayerNode` of kind
`NodeKind::Surface`, so every Z-axis owner treats it as a node. A bound layer's `transform` /
`deform` are a cache materialized here; canvas, export, PS composite and page ops render them with
no knowledge of surfaces. Drawing consumers never draw a surface node.
*/

pub mod binding;
pub mod clip;
pub mod contour;
mod doc_ops;
pub mod geometry;
pub mod mapping;
pub mod materialize;
pub mod mesh;
pub mod source;
#[cfg(test)]
mod tests;

pub use doc_ops::{BoundGeometry, DEFAULT_MESH_COLS, DEFAULT_MESH_INTERIOR, DEFAULT_MESH_ROWS, PlacementError, PlacementIntent, SurfaceEditError, grid_after_source_edit};
pub(in crate::layer_model) use doc_ops::{BindingTarget, binding_target, settle_binding, target_of, unbind_all_from};
pub use contour::{ContourDensity, ContourGrid, ContourHandle, ContourLayout, DEFAULT_CONTOUR_COUNT, DEFAULT_CONTOUR_PER_SIDE, DEFAULT_CONTOUR_RINGS};

use super::manifest::{HomographyRec, MeshRec, SurfaceMappingRec, SurfaceRec, SurfaceSourceRec, SurfaceTransformKind};

/// The kind-specific data of a surface node (`NodeBody::Surface`).
///
/// An ACTIVE surface is its grid (`mapping`: the perspective quad or the mesh lattice, with `uv_size`
/// always the source's box size; a mesh with `interior == false` always holds its derived interior)
/// and its flat `source` (polygon or smooth curve, `source::shape_polygon`); `outline_px` is DERIVED
/// from them (the page image of the source, `source::derived_outline`) and kept in sync by every
/// edit, never edited directly. `mapping` stays in its on-disk form, so an unknown kind is written
/// back verbatim. A body the reader would not accept as active ([`SurfaceBody::inert_reason`]: an
/// unknown or unusable mapping, an invalid source shape, a derived outline that fails) is INERT: it
/// binds nothing (see [`SurfaceBody::active_mapping`]) and is round-tripped as read.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceBody {
    pub outline_px: Vec<[f32; 2]>,
    pub mapping: SurfaceMappingRec,
    pub source: Option<SurfaceSourceRec>,
    pub transform_kind: SurfaceTransformKind,
}

impl SurfaceBody {
    /// The usable mapping of this surface, or `None` when the surface is inert
    /// ([`Self::inert_reason`]). One mapping build per call: the reader's own (`classify`).
    #[must_use]
    pub fn active_mapping(&self) -> Option<mapping::SurfaceMapping> {
        self.classify().ok()
    }

    /// Why this surface is inert, `None` when it is active. THE one inert rule: the reader's
    /// verdict on these parts (`source::body_from_record`), so a body read inert stays inert, an
    /// active body (normalized, outline derived) stays active, and the save's binding keep
    /// ([`record_is_inert`], `persist::SurfacesEdit`) agrees with both. Costs one mapping build;
    /// call it per edit, placement or projection, not per pixel.
    #[must_use]
    pub fn inert_reason(&self) -> Option<String> {
        self.classify().err()
    }

    /// The reader's verdict on this body: its usable mapping, or why it is inert.
    fn classify(&self) -> Result<mapping::SurfaceMapping, String> {
        let read = source::body_from_record(self.outline_px.clone(), self.mapping.clone(), self.source.clone(), self.transform_kind.clone());
        match (read.inert, read.mapping) {
            (None, Some(usable)) => Ok(usable),
            (Some(reason), _) => Err(reason),
            // `body_from_record` returns a mapping exactly when it finds no reason; kept total.
            (None, None) => Err(mapping::MappingError::UnknownKind.to_string()),
        }
    }

    /// The editable geometry (grid + source) of an ACTIVE surface; `None` when inert.
    #[must_use]
    pub fn shape(&self) -> Option<SurfaceShape> {
        self.active_mapping()?;
        let grid = SurfaceGrid::of_rec(&self.mapping)?;
        Some(SurfaceShape { grid, source: self.source.clone()? })
    }

    /// The node `transform` a surface node carries: the centre of the outline's bounds, scale 1, no
    /// rotation (a derived value, never edited directly). `(0, 0)` for an empty outline.
    #[must_use]
    pub fn derived_centre(&self) -> [f32; 2] {
        geometry::polygon_bounds(&self.outline_px).map_or([0.0, 0.0], |(min, max)| [(min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5])
    }
}

/// The mapping mode of a transformation layer (the panel's switch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceMode {
    /// «Перспектива»: the exact 4-point homography (`SurfaceGrid::Quad`).
    Perspective,
    /// «Сетка по прямоугольнику»: the smooth lattice warp (`SurfaceGrid::Mesh`).
    Mesh,
    /// «Сетка по контуру»: the smooth warp through handles on the source contour
    /// (`SurfaceGrid::Contour`).
    Contour,
}

/// The lattice of a grid-mode surface (page px). `points_px` is row-major `cols × rows`
/// (`points_px[row * cols + col]`, `[0]` = image of flat `(0, 0)`); each side in
/// `mesh::MESH_MIN_SIDE..=mesh::MESH_MAX_SIDE`. `interior == false`: the interior handles are derived
/// from the boundary (`mesh::coons_interior`, applied by the model on every write).
#[derive(Debug, Clone, PartialEq)]
pub struct MeshGrid {
    pub cols: usize,
    pub rows: usize,
    pub points_px: Vec<[f32; 2]>,
    pub interior: bool,
}

/// A surface's GRID (the user-edited page-px part of its mapping; `uv_size` is the source's): the
/// perspective quad (clockwise TL, TR, BR, BL; any orientation, a rotated quad included), a mesh
/// lattice, or a contour grid (page handles + their normalized flat layout, `contour::ContourGrid`).
#[derive(Debug, Clone, PartialEq)]
pub enum SurfaceGrid {
    Quad([[f32; 2]; 4]),
    Mesh(MeshGrid),
    Contour(ContourGrid),
}

impl SurfaceGrid {
    /// The grid of an on-disk mapping; `None` for an unknown kind (or a contour record naming both or
    /// neither of `per_side` / `count`).
    #[must_use]
    pub fn of_rec(rec: &SurfaceMappingRec) -> Option<Self> {
        match rec {
            SurfaceMappingRec::Homography(rec) => Some(Self::Quad(rec.quad_px)),
            SurfaceMappingRec::Mesh(rec) => Some(Self::Mesh(MeshGrid { cols: rec.cols, rows: rec.rows, points_px: rec.points_px.clone(), interior: rec.interior })),
            SurfaceMappingRec::Contour(rec) => ContourGrid::of_rec(rec).map(Self::Contour),
            SurfaceMappingRec::Unknown(_) => None,
        }
    }

    /// The on-disk mapping of this grid over a source of box size `uv_size`.
    #[must_use]
    pub fn to_rec(&self, uv_size: [f32; 2]) -> SurfaceMappingRec {
        match self {
            Self::Quad(quad_px) => SurfaceMappingRec::Homography(HomographyRec { quad_px: *quad_px, uv_size }),
            Self::Mesh(grid) => SurfaceMappingRec::Mesh(MeshRec { cols: grid.cols, rows: grid.rows, points_px: grid.points_px.clone(), uv_size, interior: grid.interior }),
            Self::Contour(grid) => SurfaceMappingRec::Contour(grid.to_rec(uv_size)),
        }
    }

    /// Which mode this grid is.
    #[must_use]
    pub fn mode(&self) -> SurfaceMode {
        match self {
            Self::Quad(_) => SurfaceMode::Perspective,
            Self::Mesh(_) => SurfaceMode::Mesh,
            Self::Contour(_) => SurfaceMode::Contour,
        }
    }

    /// Every handle of the grid, page px: the four quad corners, the whole lattice (row-major), or
    /// every contour handle (`ContourGrid::points_px` order; `ContourGrid::handle` gives each role).
    #[must_use]
    pub fn points(&self) -> &[[f32; 2]] {
        match self {
            Self::Quad(quad) => quad,
            Self::Mesh(grid) => &grid.points_px,
            Self::Contour(grid) => &grid.points_px,
        }
    }

    /// This grid with every handle moved by `f` (sizes, the interior flag and a contour grid's flat
    /// layout kept).
    #[must_use]
    pub fn map_points(&self, f: impl Fn([f32; 2]) -> [f32; 2]) -> Self {
        match self {
            Self::Quad(quad) => Self::Quad(quad.map(f)),
            Self::Mesh(grid) => Self::Mesh(MeshGrid { points_px: grid.points_px.iter().map(|p| f(*p)).collect(), ..grid.clone() }),
            Self::Contour(grid) => Self::Contour(ContourGrid { points_px: grid.points_px.iter().map(|p| f(*p)).collect(), ..grid.clone() }),
        }
    }

    /// This grid moved by `delta` page px.
    #[must_use]
    pub fn translated(&self, delta: [f32; 2]) -> Self {
        self.map_points(|p| [p[0] + delta[0], p[1] + delta[1]])
    }

    /// This grid rotated by `angle_rad` (radians, y-down page: positive turns clockwise on screen)
    /// about page point `centre`: the geometry of the rotation handle, written with
    /// `LayerDoc::set_surface_grid` (any orientation is accepted).
    #[must_use]
    pub fn rotated_about(&self, centre: [f32; 2], angle_rad: f32) -> Self {
        let (sin, cos) = angle_rad.sin_cos();
        self.map_points(|p| {
            let (dx, dy) = (p[0] - centre[0], p[1] - centre[1]);
            [centre[0] + dx * cos - dy * sin, centre[1] + dx * sin + dy * cos]
        })
    }

    /// The canonical form the model stores: a mesh with `interior == false` gets its derived
    /// interior (`mesh::coons_interior`); anything else is returned unchanged (a contour grid
    /// without rings stores no interior handle: its interior is the spline's own). Idempotent.
    #[must_use]
    pub fn canonical(self) -> Self {
        match self {
            Self::Mesh(grid) if !grid.interior => Self::Mesh(MeshGrid { points_px: mesh::coons_interior(grid.cols, grid.rows, &grid.points_px), ..grid }),
            other @ (Self::Quad(_) | Self::Mesh(_) | Self::Contour(_)) => other,
        }
    }
}

/// A surface's editable geometry, the before / after of `LayerEditOp::SurfaceGeometry`: the grid
/// (perspective quad, mesh lattice or contour grid, page px; the whole mapping but `uv_size`) and the source
/// (normalized flat shape, polygon or smooth, + its cosmetic display position). Everything else
/// (`uv_size`, the page outline) is derived from it.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceShape {
    pub grid: SurfaceGrid,
    pub source: SurfaceSourceRec,
}

/// A surface's non-geometric parameters (the before / after of `LayerEditOp::SurfaceParams`).
/// `visible` is stored and round-tripped; it does not affect binding or materialization.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceParamsValue {
    pub name: String,
    pub visible: bool,
    pub transform_kind: SurfaceTransformKind,
}

/// Everything needed to create a surface node ([`LayerDoc::add_surface`](super::layer_doc::LayerDoc::add_surface)):
/// its grid (a new layer starts in the perspective mode), its source shape (polygon or smooth; any position: it is normalized, see
/// `source::normalize`) and where the source is drawn (`None` = `source::default_display_px` next to
/// the grid).
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceSpec {
    pub uid: String,
    pub name: String,
    pub quad_px: [[f32; 2]; 4],
    pub source: source::SourceShape,
    pub display_px: Option<[f32; 2]>,
    pub transform_kind: SurfaceTransformKind,
}

/// Whether a stored surface record is inert by the one rule ([`SurfaceBody::inert_reason`]). The
/// save uses it to keep every disk binding to such a surface verbatim.
#[must_use]
pub fn record_is_inert(rec: &SurfaceRec) -> bool {
    source::body_from_record(rec.outline_px.clone(), rec.mapping.clone(), rec.source.clone(), rec.transform_kind.clone()).inert.is_some()
}

/// The on-disk record of a surface node with its unified `z` (the derived outline and `uv_size`
/// written as the body holds them).
#[must_use]
pub fn surface_rec(uid: &str, name: &str, z: u32, visible: bool, body: &SurfaceBody) -> SurfaceRec {
    SurfaceRec {
        uid: uid.to_owned(),
        name: name.to_owned(),
        z,
        visible,
        outline_px: body.outline_px.clone(),
        mapping: body.mapping.clone(),
        transform_kind: body.transform_kind.clone(),
        source: body.source.clone(),
    }
}
