/*
File: crates/ms-models/src/layer_model/surface/mod.rs

Purpose:
Transformation layers («Слой трансформации», internally "surfaces"): a layer node that renders
nothing itself but warps the raster / text layers bound to it. This module owns everything about
them that is not drawing: the in-memory body, the flat-space mapping math, the binding rule, the
materialization of a bound layer's page geometry, the outline clip coverage and the `LayerDoc`
operations that keep bindings and materialized geometry consistent.

Main responsibilities (one file each):
- `mapping`  — `Homography` (flat `(u, v)` <-> page px, Jacobian) over `geometry::QuadHomography`.
- `source`   — the flat SOURCE polygon: normalization, presets, derived page outline, relative
  re-placement of bindings when its box changes, building a body from grid + source.
- `geometry` — outline polygon rules (validity, point-in-polygon, segment crossing, bounds).
- `binding`  — which surface a layer binds to (`resolve`) and its flat placement (`bind`).
- `materialize` — a binding -> the layer's page `TransformRec` + adaptive deform mesh.
- `clip`     — anti-aliased outline coverage for the consumers' outline clip.
- `doc_ops`  — `LayerDoc` mutators: `set_layer_placement`, `set_layer_warp_disabled`, the refits,
  `add_surface`, `remove_surface`, `set_surface_quad`, `set_surface_source`,
  `set_surface_source_display`, `set_surface_params`, the page's persisted surface state
  (`SurfacesEdit`).

Key types: `SurfaceBody`, `SurfaceShape`, `SurfaceParamsValue`, `SurfaceSpec`, `PlacementIntent`,
`PlacementError`, `SurfaceEditError`.

Notes:
On disk a surface is a side table (`PageLayers.surfaces`), in memory a `LayerNode` of kind
`NodeKind::Surface`, so every Z-axis owner treats it as a node. A bound layer's `transform` /
`deform` are a cache materialized here; canvas, export, PS composite and page ops render them with
no knowledge of surfaces. Drawing consumers never draw a surface node.
*/

pub mod binding;
pub mod clip;
mod doc_ops;
pub mod geometry;
pub mod mapping;
pub mod materialize;
pub mod source;
#[cfg(test)]
mod tests;

pub use doc_ops::{BoundGeometry, PlacementError, PlacementIntent, SurfaceEditError};
pub(in crate::layer_model) use doc_ops::unbind_all_from;

use super::manifest::{SurfaceMappingRec, SurfaceRec, SurfaceSourceRec, SurfaceTransformKind};

/// The kind-specific data of a surface node (`NodeBody::Surface`).
///
/// An ACTIVE surface is its grid (`mapping`: the quad, with `uv_size` always the source's box size)
/// and its flat `source` polygon; `outline_px` is DERIVED from them (the page image of the source,
/// `source::derived_outline`) and kept in sync by every edit, never edited directly. `mapping` stays
/// in its on-disk form, so an unknown kind is written back verbatim. A body whose mapping does not
/// resolve, that has no source (an inert record read without one) or whose outline is invalid is
/// INERT: it binds nothing (see [`SurfaceBody::active_homography`]) and is round-tripped as read.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceBody {
    pub outline_px: Vec<[f32; 2]>,
    pub mapping: SurfaceMappingRec,
    pub source: Option<SurfaceSourceRec>,
    pub transform_kind: SurfaceTransformKind,
}

impl SurfaceBody {
    /// The usable homography of this surface, or `None` when the surface is inert (unknown mapping
    /// kind, degenerate / non-convex quad, no source, or invalid outline).
    #[must_use]
    pub fn active_homography(&self) -> Option<mapping::Homography> {
        if self.source.is_none() || geometry::validate_outline(&self.outline_px).is_err() {
            return None;
        }
        mapping::Homography::from_rec(&self.mapping).ok()
    }

    /// The editable geometry (grid + source) of an ACTIVE surface; `None` when inert.
    #[must_use]
    pub fn shape(&self) -> Option<SurfaceShape> {
        self.active_homography()?;
        let (SurfaceMappingRec::Homography(rec), Some(source)) = (&self.mapping, &self.source) else {
            return None;
        };
        Some(SurfaceShape { quad_px: rec.quad_px, source: source.clone() })
    }

    /// The node `transform` a surface node carries: the centre of the outline's bounds, scale 1, no
    /// rotation (a derived value, never edited directly). `(0, 0)` for an empty outline.
    #[must_use]
    pub fn derived_centre(&self) -> [f32; 2] {
        geometry::polygon_bounds(&self.outline_px).map_or([0.0, 0.0], |(min, max)| [(min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5])
    }
}

/// A surface's editable geometry, the before / after of `LayerEditOp::SurfaceGeometry`: the grid
/// (page-px quad, clockwise TL, TR, BR, BL) and the source (normalized flat polygon + its cosmetic
/// display position). Everything else (`uv_size`, the page outline) is derived from it.
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceShape {
    pub quad_px: [[f32; 2]; 4],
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
/// its grid, its source polygon (any position: it is normalized, see `source::normalize`) and where
/// the source is drawn (`None` = `source::default_display_px` next to the grid).
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceSpec {
    pub uid: String,
    pub name: String,
    pub quad_px: [[f32; 2]; 4],
    pub source_points: Vec<[f32; 2]>,
    pub display_px: Option<[f32; 2]>,
    pub transform_kind: SurfaceTransformKind,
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
