/*
File: crates/ms-tab-ps-editor/src/bound_drag.rs

Purpose:
A placement gesture (move / rotate / scale) on a raster or text layer that is BOUND to a
transformation layer, driven in the surface's flat (u, v) space like the typing tab's move session:
the pointer is inverse-mapped through the surface mapping, rotation and scale live in the binding,
and the preview is the binding's materialized placement (`surface::materialize::placement_of`),
recomputed every frame (no re-render).

Key structures:
- `BoundDrag`: the press snapshot (binding, surface mapping, drawn size, pointer in (u, v)) plus the
  last accepted binding; `update` proposes a new one and returns its preview, `intent` is the
  `PlacementIntent::Uv` the release settles.

Notes:
GUI-free and lock-free after `begin` (which reads the doc once at the press). The doc's own
`set_layer_placement` decides the binding at release: a layer dragged off every surface unbinds,
one dropped on another surface rebinds. A proposal whose materialization fails (beyond the
horizon) is rejected and the last accepted one stays, so the layer stops at the horizon.
*/

use ms_models::layer_model::layer_doc::LayerDoc;
use ms_models::layer_model::manifest::{DeformRec, SurfaceBindingRec, TransformRec};
use ms_models::layer_model::surface::PlacementIntent;
use ms_models::layer_model::surface::mapping::SurfaceMapping;
use ms_models::layer_model::surface::materialize::placement_of;

/// One drag of a bound layer, from press to release.
#[derive(Debug, Clone)]
pub(crate) struct BoundDrag {
    /// The dragged node.
    uid: String,
    /// The mapping of the surface the layer is bound to (either mode), as of the press.
    mapping: SurfaceMapping,
    /// The layer's drawn image size (the materialization's footprint).
    size_px: [usize; 2],
    /// The binding at the press.
    start: SurfaceBindingRec,
    /// The press pointer in the surface's flat space (`None` when it had no preimage).
    press_pointer_uv: Option<[f32; 2]>,
    /// The last proposal that materialized (the preview on screen, the release's intent).
    current: SurfaceBindingRec,
    /// The page centre of the last adopted preview (`None` until one was adopted).
    preview_center: Option<[f32; 2]>,
}

impl BoundDrag {
    /// Starts a drag of node `uid` on `page_idx` with the pointer at page point `press_pointer`.
    /// `None` when the node is not bound to an ACTIVE transformation layer (unbound, or its surface
    /// is missing or inert): such a layer is moved by its page placement instead.
    #[must_use]
    pub(crate) fn begin(doc: &LayerDoc, page_idx: usize, uid: &str, press_pointer: [f32; 2]) -> Option<Self> {
        let page = doc.page(page_idx)?;
        let node = page.nodes.iter().find(|n| n.uid == uid)?;
        let binding = node.surface_binding.clone()?;
        let size_px = node.drawn_size()?;
        let mapping = page
            .nodes
            .iter()
            .find(|n| n.uid == binding.surface_uid)?
            .surface_body()?
            .active_mapping()?;
        Some(Self {
            uid: uid.to_owned(),
            press_pointer_uv: mapping.inverse(press_pointer),
            mapping,
            size_px,
            current: binding.clone(),
            start: binding,
            preview_center: None,
        })
    }

    /// The dragged node's uid.
    #[must_use]
    pub(crate) fn uid(&self) -> &str {
        &self.uid
    }

    /// Proposes a placement from the press state: the flat point moves by the pointer's travel in
    /// (u, v) (`pointer` = the current page pointer for a MOVE, `None` to keep the press position),
    /// the rotation by `rotation_delta` radians and the scale by `scale_factor`. Returns the
    /// proposal's page preview `(transform, mesh)` (`None` mesh when the layer's warp is disabled)
    /// and adopts it; `None` (nothing adopted) when it cannot be materialized — beyond the horizon,
    /// or a pointer without a preimage — so the previous preview stays.
    pub(crate) fn update(&mut self, pointer: Option<[f32; 2]>, rotation_delta: f32, scale_factor: f32) -> Option<(TransformRec, Option<DeformRec>)> {
        let [u, v] = match pointer {
            None => [self.start.u, self.start.v],
            Some(pointer) => {
                let now = self.mapping.inverse(pointer)?;
                let press = self.press_pointer_uv?;
                [self.start.u + (now[0] - press[0]), self.start.v + (now[1] - press[1])]
            }
        };
        let candidate = SurfaceBindingRec {
            u,
            v,
            rotation: self.start.rotation + rotation_delta,
            scale: self.start.scale * scale_factor,
            ..self.start.clone()
        };
        // The doc's own rule for a bound layer's page placement (flat when its warp is disabled, else
        // warped), so the preview is exactly what the release will write.
        let preview = placement_of(&candidate, &self.mapping, self.size_px).ok()?;
        self.current = candidate;
        self.preview_center = Some([preview.0.cx, preview.0.cy]);
        Some(preview)
    }

    /// The page centre of the last adopted preview, `None` before the first one. A caller that
    /// writes the preview into a runtime the gesture also edits (the transform tool) compares
    /// against it to tell a move from a rotation / scale, which leave the centre where it was put.
    #[must_use]
    pub(crate) fn preview_center(&self) -> Option<[f32; 2]> {
        self.preview_center
    }

    /// The adopted rotation relative to the press, in radians.
    #[must_use]
    pub(crate) fn rotation_delta(&self) -> f32 {
        self.current.rotation - self.start.rotation
    }

    /// The adopted scale relative to the press (1 when the press scale is degenerate).
    #[must_use]
    pub(crate) fn scale_factor(&self) -> f32 {
        if self.start.scale.abs() > f32::EPSILON { self.current.scale / self.start.scale } else { 1.0 }
    }

    /// Whether an adopted proposal differs from the press binding.
    #[must_use]
    pub(crate) fn changed(&self) -> bool {
        self.current != self.start
    }

    /// The placement the release settles: the last adopted proposal in the surface's flat space.
    #[must_use]
    pub(crate) fn intent(&self) -> PlacementIntent {
        PlacementIntent::Uv { u: self.current.u, v: self.current.v, rotation: self.current.rotation, scale: self.current.scale }
    }
}
