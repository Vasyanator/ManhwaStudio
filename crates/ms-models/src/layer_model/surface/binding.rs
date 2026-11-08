/*
File: crates/ms-models/src/layer_model/surface/binding.rs

Purpose:
The ONE rule deciding which transformation layer a raster / text layer binds to, and the layer's
flat placement on it. Pure: the caller (`LayerDoc::set_layer_placement`) supplies the probes.

Rule:
- candidates are the page's ACTIVE surfaces (usable mapping and outline) whose outline intersects
  the layer's UNWARPED affine footprint (`footprint_intersects_outline`: a vertex of either inside
  the other, or an edge pair meeting);
- among them the one nearest in Z (`|z_surface - z_layer|` smallest) wins, both below and above the
  layer; on a tie the one ABOVE the layer wins;
- a layer with its own deform mesh is never bound (enforced by the caller, not here).

Key items: `SurfaceProbe`, `BindingProbe`, `footprint_polygon`, `footprint_intersects_outline`,
`resolve`, `bind`.
*/

use super::geometry::{point_in_polygon, segments_intersect};
use super::mapping::Homography;
use crate::layer_model::geometry::affine_footprint_quad;
use crate::layer_model::manifest::{SurfaceBindingRec, TransformRec};

/// One candidate surface of a page, as the binding rule sees it (only ACTIVE surfaces are passed).
#[derive(Debug, Clone, Copy)]
pub struct SurfaceProbe<'a> {
    pub uid: &'a str,
    /// The surface node's unified Z.
    pub z: u32,
    /// The outline polygon, page px.
    pub outline_px: &'a [[f32; 2]],
}

/// The layer being placed: its unified Z and its unwarped footprint polygon (page px, from
/// [`footprint_polygon`]).
#[derive(Debug, Clone, Copy)]
pub struct BindingProbe {
    pub z: u32,
    pub footprint: [[f32; 2]; 4],
}

/// The unwarped affine footprint of an image of `size_px` placed by `transform`, as a CYCLIC polygon
/// (TL, TR, BR, BL; `geometry::affine_footprint_quad` reordered from its row-major order).
#[must_use]
pub fn footprint_polygon(transform: &TransformRec, size_px: [usize; 2]) -> [[f32; 2]; 4] {
    let [tl, tr, bl, br] = affine_footprint_quad(transform, size_px);
    [tl, tr, br, bl]
}

/// Whether the cyclic footprint quad and the outline polygon overlap: a vertex of either lies inside
/// the other, or an edge of one meets an edge of the other. Touching counts as overlapping.
#[must_use]
pub fn footprint_intersects_outline(footprint: &[[f32; 2]; 4], outline: &[[f32; 2]]) -> bool {
    if outline.len() < 3 {
        return false;
    }
    if footprint.iter().any(|p| point_in_polygon(*p, outline)) || outline.iter().any(|p| point_in_polygon(*p, footprint)) {
        return true;
    }
    let n = outline.len();
    (0..4).any(|i| {
        let (a0, a1) = (footprint[i], footprint[(i + 1) % 4]);
        (0..n).any(|j| segments_intersect(a0, a1, outline[j], outline[(j + 1) % n]))
    })
}

/// The uid of the surface `layer` binds to among `surfaces`, by the module rule (intersection,
/// nearest Z, tie -> above). `None` when no surface intersects the layer.
#[must_use]
pub fn resolve<'a>(layer: &BindingProbe, surfaces: &[SurfaceProbe<'a>]) -> Option<&'a str> {
    surfaces
        .iter()
        .filter(|surface| footprint_intersects_outline(&layer.footprint, surface.outline_px))
        // Smaller key wins: distance first, then "above" (`false` sorts before `true`).
        .min_by_key(|surface| (surface.z.abs_diff(layer.z), surface.z < layer.z))
        .map(|surface| surface.uid)
}

/// The binding of a layer placed by `transform` onto the surface `surface_uid` with `mapping`: its
/// centre's flat point, with the rotation and scale copied. `None` when the centre has no preimage
/// on the surface (beyond its horizon).
#[must_use]
pub fn bind(mapping: &Homography, surface_uid: &str, transform: &TransformRec, warp_disabled: bool) -> Option<SurfaceBindingRec> {
    let [u, v] = mapping.inverse([transform.cx, transform.cy])?;
    Some(SurfaceBindingRec {
        surface_uid: surface_uid.to_owned(),
        u,
        v,
        rotation: transform.rotation,
        scale: transform.scale,
        warp_disabled,
    })
}
