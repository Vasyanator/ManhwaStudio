/*
File: crates/ms-models/src/layer_model/surface/binding.rs

Purpose:
The ONE rule deciding which transformation layer a raster / text layer binds to, and the layer's
flat placement on it. Pure: the caller (`LayerDoc::set_layer_placement`) supplies the probes.

Rule:
- candidates are the page's ACTIVE surfaces (usable mapping and outline) whose outline intersects
  the layer's VISIBLE footprint (`footprint_intersects_outline`: a vertex of either inside the
  other, or an edge pair meeting). The visible footprint (`probe_footprint`) is what the user sees:
  for a layer currently bound and warped, the page image of its flat footprint on that surface
  (`visible_footprint`); for an unbound or warp-disabled layer, its plain affine footprint. So a
  nudge never binds to a surface the layer does not visibly touch, and a layer dragged visibly off
  its surface unbinds (instead of staying bound and being clipped away);
- among them the one nearest in Z (`|z_surface - z_layer|` smallest) wins, both below and above the
  layer; on a tie the one ABOVE the layer wins;
- a layer with its own deform mesh is never bound (enforced by the caller, not here).

Key items: `SurfaceProbe`, `BindingProbe`, `footprint_polygon`, `visible_footprint`,
`probe_footprint`, `footprint_intersects_outline`, `resolve`, `bind`; the size-keeping conversion
between a page placement and a flat binding (`local_similarity`, `visible_placement`,
`bind_keeping_visible`), used on every bind / unbind transition so a layer never jumps.
*/

use super::geometry::{point_in_polygon, segments_intersect};
use super::mapping::SurfaceMapping;
use super::materialize::footprint_uv;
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

/// The layer being placed: its unified Z and its VISIBLE footprint polygon (page px, cyclic, from
/// [`probe_footprint`]).
#[derive(Debug, Clone)]
pub struct BindingProbe {
    pub z: u32,
    pub footprint: Vec<[f32; 2]>,
}

/// Points sampled per edge of a [`visible_footprint`]: a warped edge is a curve, and 16 chords keep
/// it within a fraction of a pixel of the exact image for the footprints a page holds.
const VISIBLE_EDGE_SAMPLES: usize = 16;

/// The unwarped affine footprint of an image of `size_px` placed by `transform`, as a CYCLIC polygon
/// (TL, TR, BR, BL; `geometry::affine_footprint_quad` reordered from its row-major order).
#[must_use]
pub fn footprint_polygon(transform: &TransformRec, size_px: [usize; 2]) -> [[f32; 2]; 4] {
    let [tl, tr, bl, br] = affine_footprint_quad(transform, size_px);
    [tl, tr, br, bl]
}

/// The page image of the flat footprint of an image of `size_px` bound by `binding` to `mapping`
/// (what a warped bound layer shows): every edge of [`footprint_uv`] sampled at
/// [`VISIBLE_EDGE_SAMPLES`] points and mapped forward, as a cyclic polygon. `None` when a sample has
/// no page image (beyond the horizon). `binding.warp_disabled` is NOT consulted (see
/// [`probe_footprint`]).
#[must_use]
pub fn visible_footprint(binding: &SurfaceBindingRec, mapping: &SurfaceMapping, size_px: [usize; 2]) -> Option<Vec<[f32; 2]>> {
    let quad = footprint_uv(binding, size_px);
    let mut ring = Vec::with_capacity(4 * VISIBLE_EDGE_SAMPLES);
    for (i, a) in quad.iter().enumerate() {
        let b = quad[(i + 1) % 4];
        for k in 0..VISIBLE_EDGE_SAMPLES {
            // `k` and the sample count are tiny, so both conversions are exact.
            let t = k as f32 / VISIBLE_EDGE_SAMPLES as f32;
            ring.push(mapping.forward([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t])?);
        }
    }
    Some(ring)
}

/// The footprint the binding rule probes for a layer of `size_px` whose page placement is
/// `page_transform`: when `warped_on` names the flat placement the layer keeps on the surface it is
/// bound to (and that binding is not `warp_disabled`), its [`visible_footprint`] there; otherwise —
/// an unbound or warp-disabled layer, or a warped footprint beyond the horizon — the plain affine
/// [`footprint_polygon`] (which is then exactly what is drawn).
#[must_use]
pub fn probe_footprint(page_transform: &TransformRec, size_px: [usize; 2], warped_on: Option<(&SurfaceBindingRec, &SurfaceMapping)>) -> Vec<[f32; 2]> {
    warped_on
        .filter(|(binding, _)| !binding.warp_disabled)
        .and_then(|(binding, mapping)| visible_footprint(binding, mapping, size_px))
        .unwrap_or_else(|| footprint_polygon(page_transform, size_px).to_vec())
}

/// Whether the cyclic footprint polygon and the outline polygon overlap: a vertex of either lies
/// inside the other, or an edge of one meets an edge of the other. Touching counts as overlapping.
/// A polygon of fewer than 3 points overlaps nothing.
#[must_use]
pub fn footprint_intersects_outline(footprint: &[[f32; 2]], outline: &[[f32; 2]]) -> bool {
    if outline.len() < 3 || footprint.len() < 3 {
        return false;
    }
    if footprint.iter().any(|p| point_in_polygon(*p, outline)) || outline.iter().any(|p| point_in_polygon(*p, footprint)) {
        return true;
    }
    let (m, n) = (footprint.len(), outline.len());
    (0..m).any(|i| {
        let (a0, a1) = (footprint[i], footprint[(i + 1) % m]);
        (0..n).any(|j| segments_intersect(a0, a1, outline[j], outline[(j + 1) % n]))
    })
}

/// The uid of the surface `layer` binds to among `surfaces`, by the module rule (visible-footprint
/// intersection, nearest Z, tie -> above). `None` when no surface intersects the layer.
#[must_use]
pub fn resolve<'a>(layer: &BindingProbe, surfaces: &[SurfaceProbe<'a>]) -> Option<&'a str> {
    surfaces
        .iter()
        .filter(|surface| footprint_intersects_outline(&layer.footprint, surface.outline_px))
        // Smaller key wins: distance first, then "above" (`false` sorts before `true`).
        .min_by_key(|surface| (surface.z.abs_diff(layer.z), surface.z < layer.z))
        .map(|surface| surface.uid)
}

/// The similarity that best describes a mapping near one flat point ([`local_similarity`]).
///
/// With `J` the Jacobian there, `J = R(rotation) · S · Fᵏ`: `S` symmetric positive (the stretch),
/// `F = diag(1, -1)` the reflection of the FLAT v axis, applied first, present (`k = 1`,
/// `mirrored`) exactly when `det J < 0` — a mirrored grid stays legal. `scale = sqrt(|det J|)` is the
/// area-preserving uniform scale (a layer keeps its visible AREA when the warp is dropped: the
/// geometric mean of an anisotropic stretch). `rotation` (radians, y-down) is the angle of the polar
/// rotation factor of `J · Fᵏ`: `atan2(J10 - J01, J00 + J11)` when not mirrored,
/// `atan2(J10 + J01, J00 - J11)` when mirrored. Under a mirrored mapping a flat rotation turns the
/// other way on the page (`R F R(r) = R R(-r) F`), see [`Self::page_rotation`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LocalSimilarity {
    /// Page px per flat unit.
    pub scale: f32,
    /// Radians, y-down.
    pub rotation: f32,
    /// Whether the mapping reverses orientation there (`det J < 0`).
    pub mirrored: bool,
}

impl LocalSimilarity {
    /// The page rotation a layer of FLAT rotation `flat` shows: `rotation + flat`, or
    /// `rotation - flat` on a mirrored mapping (the image itself is then drawn mirrored).
    #[must_use]
    pub fn page_rotation(self, flat: f32) -> f32 {
        if self.mirrored { self.rotation - flat } else { self.rotation + flat }
    }

    /// The flat rotation that shows page rotation `page` (the inverse of [`Self::page_rotation`]).
    #[must_use]
    pub fn flat_rotation(self, page: f32) -> f32 {
        if self.mirrored { self.rotation - page } else { page - self.rotation }
    }
}

/// The [`LocalSimilarity`] of `mapping` at flat point `uv`. `None` where the mapping has no image or
/// `|det J|` is at most `f32::EPSILON` (collapsed: no similarity describes it); a negative
/// determinant is a MIRRORED similarity, never `None`.
#[must_use]
pub fn local_similarity(mapping: &SurfaceMapping, uv: [f32; 2]) -> Option<LocalSimilarity> {
    let [[a, b], [c, d]] = mapping.jacobian(uv)?;
    let det = a * d - b * c;
    if !det.is_finite() || det.abs() <= f32::EPSILON {
        return None;
    }
    let mirrored = det < 0.0;
    // `J · F` flips the sign of J's second column, making the factor proper.
    let rotation = if mirrored { (c + b).atan2(a - d) } else { (c - b).atan2(a + d) };
    Some(LocalSimilarity { scale: det.abs().sqrt(), rotation, mirrored })
}

/// What a layer bound by `binding` to `mapping` SHOWS, as a flat page placement: centre = the
/// surface image of `(u, v)`; for a warped binding, scale = `binding.scale` × the local scale and
/// the page rotation of `binding.rotation` ([`LocalSimilarity::page_rotation`]); for a
/// `warp_disabled` binding, the flat placement it is drawn with (`materialize::flat_transform`:
/// scale and rotation as stored). The placement a layer keeps when it unbinds, so only the warp (and
/// a mirrored surface's reflection, which a flat placement cannot hold) disappears. `None` beyond the
/// horizon or where the mapping has no local similarity (collapsed).
#[must_use]
pub fn visible_placement(binding: &SurfaceBindingRec, mapping: &SurfaceMapping) -> Option<TransformRec> {
    let [cx, cy] = mapping.forward([binding.u, binding.v])?;
    if binding.warp_disabled {
        return Some(TransformRec { cx, cy, rotation: binding.rotation, scale: binding.scale });
    }
    let local = local_similarity(mapping, [binding.u, binding.v])?;
    Some(TransformRec { cx, cy, rotation: local.page_rotation(binding.rotation), scale: binding.scale * local.scale })
}

/// The binding of a layer shown by page placement `transform` onto surface `surface_uid` with
/// `mapping`, chosen so that it keeps what it shows: `(u, v)` = the preimage of its centre, flat
/// scale = page scale / local scale, flat rotation = [`LocalSimilarity::flat_rotation`] of the page
/// rotation, warp enabled — the inverse of [`visible_placement`]. `None` when the centre has no
/// preimage or the mapping is collapsed there (the caller then falls back to [`bind`]).
#[must_use]
pub fn bind_keeping_visible(mapping: &SurfaceMapping, surface_uid: &str, transform: &TransformRec) -> Option<SurfaceBindingRec> {
    let [u, v] = mapping.inverse([transform.cx, transform.cy])?;
    let local = local_similarity(mapping, [u, v])?;
    Some(SurfaceBindingRec {
        surface_uid: surface_uid.to_owned(),
        u,
        v,
        rotation: local.flat_rotation(transform.rotation),
        scale: transform.scale / local.scale,
        warp_disabled: false,
    })
}

/// The binding of a layer placed by `transform` onto the surface `surface_uid` with `mapping`: its
/// centre's flat point, with the rotation and scale copied (the CACHE convention: a bound layer's
/// `transform` holds its flat rotation and scale). Used for a layer re-placed on the surface it is
/// already bound to; a layer that newly binds uses [`bind_keeping_visible`]. `None` when the centre
/// has no preimage on the surface (beyond its horizon).
#[must_use]
pub fn bind(mapping: &SurfaceMapping, surface_uid: &str, transform: &TransformRec, warp_disabled: bool) -> Option<SurfaceBindingRec> {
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
