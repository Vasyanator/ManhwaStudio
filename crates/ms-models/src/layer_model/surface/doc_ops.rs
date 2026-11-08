/*
File: crates/ms-models/src/layer_model/surface/doc_ops.rs

Purpose:
The `LayerDoc` operations of transformation layers: the ONE placement entry point of a raster /
text layer (`set_layer_placement`, binding resolved and geometry materialized in the doc), the
warp switch (`set_layer_warp_disabled`), the surface lifecycle and edits (`add_surface`,
`remove_surface`, `set_surface_quad`, `set_surface_source`, `set_surface_source_display`,
`set_surface_params`), the page's persisted surface state
(`SurfacesEdit`) and the internal steps the history ops reuse.

Contracts:
- Every successful mutation bumps the page ONCE and marks it as carrying surface state, so its saves
  write the page's `SurfacesEdit`.
- The doc RECORDS NOTHING. `set_layer_placement` / `set_layer_warp_disabled` return the placement
  they replaced: the tab records `LayerEditOp::Geometry { before, after: node_geometry(..) }` (one
  op carries the binding with its materialized result, so undo restores both). The surface edits
  return the ready `LayerEditOp` to pass to `record_edit`.
- A refused call changes nothing.
- A surface edit re-materializes every layer bound to the surface in the same mutation; it is refused
  when a bound layer would reach beyond the new mapping's horizon. Bindings change only at a
  placement (never because a surface moved).
*/

use std::sync::Arc;

use super::binding::{BindingProbe, SurfaceProbe, bind, footprint_polygon, resolve};
use super::geometry::OutlineError;
use super::mapping::{Homography, MappingError};
use super::materialize::placement_of;
use super::source::{self, SourceError};
use super::{SurfaceBody, SurfaceParamsValue, SurfaceShape, SurfaceSpec, surface_rec};
use crate::layer_model::history::{LayerEditOp, LifecycleDir, NodeGeometry};
use crate::layer_model::layer_doc::{DocPage, LayerDoc, LayerNode, NodeBody, NodeKind};
use crate::layer_model::manifest::{DeformRec, SurfaceBindingRec, SurfaceSourceRec, TransformRec};
use crate::layer_model::persist::SurfacesEdit;
use ms_log::trace::cat;

/// A settled placement of a raster / text layer, handed to [`LayerDoc::set_layer_placement`].
#[derive(Debug, Clone)]
pub enum PlacementIntent {
    /// A move / rotate / scale settled in PAGE space, optionally with the layer's OWN deform mesh
    /// (a layer with its own mesh is never bound). Without a mesh the layer binds to the surface its
    /// footprint intersects (if any), else it is placed flat.
    Affine { transform: TransformRec, deform: Option<DeformRec> },
    /// A move / rotate / scale settled in the FLAT space of the surface the layer is bound to:
    /// `(u, v)` is the centre, `rotation` (radians) and `scale` apply in flat space. Requires a bound
    /// layer; the binding rule still runs at the result's page centre (dragging onto another
    /// surface rebinds, off every surface unbinds).
    Uv { u: f32, v: f32, rotation: f32, scale: f32 },
}

/// Why a placement was refused (nothing changed).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlacementError {
    #[error("layer placement: page {page} is not resident")]
    NotResident { page: usize },
    #[error("layer placement: layer {uid} is not on page {page}")]
    TargetGone { page: usize, uid: String },
    /// The target is a transformation layer (edited with `set_surface_quad` / `set_surface_source`).
    #[error("layer placement: {uid} on page {page} is a transformation layer")]
    NotPlaceable { page: usize, uid: String },
    /// A flat-space intent or a warp switch on a layer that is not bound to an active surface.
    #[error("layer placement: {uid} on page {page} is not bound to a transformation layer")]
    NotBound { page: usize, uid: String },
    /// The placement would put (part of) the layer beyond its surface's horizon.
    #[error("layer placement: {uid} on page {page} would reach beyond the surface horizon")]
    BeyondHorizon { page: usize, uid: String },
    /// The intent holds a NaN or infinite value.
    #[error("layer placement: non-finite value for {uid} on page {page}")]
    NonFinite { page: usize, uid: String },
}

/// Why a surface edit was refused (nothing changed).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SurfaceEditError {
    #[error("transformation layer: page {page} is not resident")]
    NotResident { page: usize },
    #[error("transformation layer: {uid} is not on page {page}")]
    TargetGone { page: usize, uid: String },
    /// The uid names a raster / text layer.
    #[error("transformation layer: {uid} on page {page} is not a transformation layer")]
    NotASurface { page: usize, uid: String },
    /// A node with the new surface's uid is already on the page.
    #[error("transformation layer: {uid} already exists on page {page}")]
    Conflict { page: usize, uid: String },
    /// The surface is inert (unknown mapping kind or unusable outline / quad), so its geometry
    /// cannot be edited by this build.
    #[error("transformation layer: {uid} on page {page} is inert and cannot be edited")]
    Inert { page: usize, uid: String },
    #[error("transformation layer outline: {0}")]
    Outline(OutlineError),
    #[error("transformation layer mapping: {0}")]
    Mapping(MappingError),
    /// A layer bound to the surface would reach beyond the new mapping's horizon.
    #[error("transformation layer: bound layer {layer_uid} on page {page} would reach beyond the horizon")]
    BoundLayerBeyondHorizon { page: usize, layer_uid: String },
}

/// How a shape edit treats the layers bound to the surface.
#[derive(Debug, Clone, Copy)]
enum BoundUpdate {
    /// Display move: the warp is unchanged, bound layers are not touched (and not listed).
    None,
    /// Grid move: bindings kept, geometry re-materialized.
    Rematerialize,
    /// Source change: `(u, v)` rescaled with the source box, then re-materialized.
    RescaleAndRematerialize,
}

/// Maps a source / grid refusal onto the edit error vocabulary.
fn source_error(err: SourceError) -> SurfaceEditError {
    match err {
        SourceError::Outline(err) => SurfaceEditError::Outline(err),
        SourceError::Mapping(err) => SurfaceEditError::Mapping(err),
    }
}

/// The placement of one layer bound to a surface, kept by a surface deletion so its undo rebinds the
/// layer exactly as it was (`LayerEditOp::SurfaceLifecycle`).
#[derive(Debug, Clone)]
pub struct BoundGeometry {
    pub uid: String,
    pub geometry: NodeGeometry,
}

/// The active surfaces of a page as binding candidates: `(probe data, homography)`.
struct ActiveSurface {
    uid: String,
    z: u32,
    outline: Vec<[f32; 2]>,
    homography: Homography,
}

/// Every ACTIVE surface of `page` (usable mapping and outline).
fn active_surfaces(page: &DocPage) -> Vec<ActiveSurface> {
    page.nodes
        .iter()
        .filter_map(|node| {
            let body = node.surface_body()?;
            let homography = body.active_homography()?;
            Some(ActiveSurface { uid: node.uid.clone(), z: node.z, outline: body.outline_px.clone(), homography })
        })
        .collect()
}

/// Unbinds every node of `page` bound to `surface_uid`: each keeps its `transform` (the flat
/// placement a materialization puts there) and drops its materialized mesh. Returns each unbound
/// node's placement as it was BEFORE (for an undo). Does not bump.
pub(in crate::layer_model) fn unbind_all_from(page: &mut DocPage, surface_uid: &str) -> Vec<BoundGeometry> {
    let mut unbound = Vec::new();
    for node in &mut page.nodes {
        if node.surface_binding.as_ref().is_some_and(|b| b.surface_uid == surface_uid) {
            unbound.push(BoundGeometry {
                uid: node.uid.clone(),
                geometry: NodeGeometry::new(node.transform, node.deform.take()).with_surface_binding(node.surface_binding.take()),
            });
        }
    }
    unbound
}

/// The page's full transformation-layer state: every surface record with its unified Z and the
/// binding of every raster / text node.
fn surfaces_edit_of(page: &DocPage) -> SurfacesEdit {
    let mut edit = SurfacesEdit::default();
    for node in &page.nodes {
        match &node.body {
            NodeBody::Surface(body) => edit.surfaces.push(surface_rec(&node.uid, &node.name, node.z, node.visible, body)),
            NodeBody::Raster { .. } | NodeBody::Text { .. } => edit.bindings.push((node.uid.clone(), node.surface_binding.clone())),
        }
    }
    edit
}

impl LayerDoc {
    /// Places raster / text layer `uid` on `page_idx` (the ONE placement entry point of both tabs) and
    /// returns the placement it replaced. Rules, in order:
    /// - `Affine` with an own deform mesh: placed as given, never bound;
    /// - otherwise the page transform of the intent (for `Uv`: the bound surface's image of `(u, v)`,
    ///   rotation and scale as given) is probed against the page's active surfaces
    ///   (`surface::binding::resolve`: footprint intersection, nearest Z, tie -> above);
    /// - no surface: placed flat at that transform, unbound;
    /// - the surface it is bound to already: the binding keeps its `warp_disabled` and takes the new
    ///   `(u, v)` (the intent's own for `Uv`, the preimage of the centre for `Affine`), rotation and
    ///   scale; another surface: a fresh binding (`warp_disabled` false);
    /// - the binding is materialized (`surface::materialize`) into `transform` / `deform`. If the
    ///   layer would reach beyond the surface's horizon, an `Affine` intent is placed flat and
    ///   unbound (logged), a `Uv` intent is refused.
    ///
    /// The doc records nothing: the tab records `LayerEditOp::Geometry { before: <returned>, after:
    /// node_geometry(..) }` (or its own gesture base as `before`).
    ///
    /// # Errors
    /// [`PlacementError`]; nothing changed.
    pub fn set_layer_placement(&mut self, page_idx: usize, uid: &str, intent: PlacementIntent) -> Result<NodeGeometry, PlacementError> {
        let err_gone = || PlacementError::TargetGone { page: page_idx, uid: uid.to_owned() };
        let page = self.page(page_idx).ok_or(PlacementError::NotResident { page: page_idx })?;
        let node = page.nodes.iter().find(|n| n.uid == uid).ok_or_else(err_gone)?;
        let size = node.drawn_size().ok_or_else(|| PlacementError::NotPlaceable { page: page_idx, uid: uid.to_owned() })?;
        let surfaces = active_surfaces(page);
        let previous = node.surface_binding.clone();
        let previous_surface = previous.as_ref().and_then(|b| surfaces.iter().find(|s| s.uid == b.surface_uid));
        let non_finite = || PlacementError::NonFinite { page: page_idx, uid: uid.to_owned() };
        let beyond = || PlacementError::BeyondHorizon { page: page_idx, uid: uid.to_owned() };

        // The page transform of the intent, its own mesh, and (for `Uv`) the flat placement it names.
        let (page_transform, own_mesh, flat) = match intent {
            PlacementIntent::Affine { transform, deform } => {
                if ![transform.cx, transform.cy, transform.rotation, transform.scale].iter().all(|v| v.is_finite()) {
                    return Err(non_finite());
                }
                (transform, deform, None)
            }
            PlacementIntent::Uv { u, v, rotation, scale } => {
                if ![u, v, rotation, scale].iter().all(|x| x.is_finite()) {
                    return Err(non_finite());
                }
                let surface = previous_surface.ok_or_else(|| PlacementError::NotBound { page: page_idx, uid: uid.to_owned() })?;
                let [cx, cy] = surface.homography.forward([u, v]).ok_or_else(beyond)?;
                (TransformRec { cx, cy, rotation, scale }, None, Some((surface.uid.clone(), [u, v])))
            }
        };

        let (transform, deform, binding) = if own_mesh.is_some() {
            (page_transform, own_mesh, None)
        } else {
            let probes: Vec<SurfaceProbe<'_>> = surfaces.iter().map(|s| SurfaceProbe { uid: &s.uid, z: s.z, outline_px: &s.outline }).collect();
            let probe = BindingProbe { z: node.z, footprint: footprint_polygon(&page_transform, size) };
            match resolve(&probe, &probes).and_then(|chosen| surfaces.iter().find(|s| s.uid == chosen)) {
                None => (page_transform, None, None),
                Some(surface) => {
                    let same_surface = previous.as_ref().is_some_and(|b| b.surface_uid == surface.uid);
                    let warp_disabled = same_surface && previous.as_ref().is_some_and(|b| b.warp_disabled);
                    let binding = match &flat {
                        Some((flat_uid, [u, v])) if *flat_uid == surface.uid => Some(SurfaceBindingRec {
                            surface_uid: surface.uid.clone(),
                            u: *u,
                            v: *v,
                            rotation: page_transform.rotation,
                            scale: page_transform.scale,
                            warp_disabled,
                        }),
                        Some(_) | None => bind(&surface.homography, &surface.uid, &page_transform, warp_disabled),
                    };
                    match binding.map(|b| placement_of(&b, &surface.homography, size).map(|(t, d)| (t, d, b))) {
                        Some(Ok((t, d, b))) => (t, d, Some(b)),
                        // The flat intent named this very surface: the tab must keep the layer inside
                        // the horizon (it clamps); refuse rather than silently unbinding.
                        Some(Err(_)) | None if flat.as_ref().is_some_and(|(flat_uid, _)| *flat_uid == surface.uid) => return Err(beyond()),
                        Some(Err(_)) | None => {
                            ms_log::runtime_log::log_warn(format!(
                                "[layer_doc] page {page_idx}: layer '{uid}' reaches beyond the horizon of transformation layer '{}'; placed unbound",
                                surface.uid
                            ));
                            (page_transform, None, None)
                        }
                    }
                }
            }
        };

        let geometry = NodeGeometry::new(transform, deform).with_surface_binding(binding);
        ms_log::trace_log!(
            cat::LAYER_MODEL,
            "set_layer_placement page={} uid={} bound_to={:?}",
            page_idx,
            uid,
            geometry.surface_binding.as_ref().map(|b| b.surface_uid.as_str())
        );
        self.write_node_geometry(page_idx, uid, geometry).ok_or_else(err_gone)
    }

    /// Switches the warp of bound layer `uid` («Отключить искривление»): disabled, the layer keeps
    /// its binding but ignores the surface (placed flat at the surface image of its `(u, v)`, no
    /// mesh, no outline clip); enabled, it is materialized again. Returns the placement it replaced;
    /// the tab records the `Geometry` op as for [`Self::set_layer_placement`]. Setting the current
    /// value re-materializes and still succeeds.
    ///
    /// # Errors
    /// [`PlacementError::NotBound`] for a layer not bound to an active surface,
    /// [`PlacementError::BeyondHorizon`] when enabling would reach beyond the horizon, and the
    /// residency / target errors; nothing changed.
    pub fn set_layer_warp_disabled(&mut self, page_idx: usize, uid: &str, disabled: bool) -> Result<NodeGeometry, PlacementError> {
        self.refit_with(page_idx, uid, |binding| binding.warp_disabled = disabled)
    }

    /// Re-fits bound layer `uid` to its CURRENT drawn size (after a re-render) on the surface it is
    /// bound to: the binding is kept exactly (`surface_uid`, `(u, v)`, rotation, scale,
    /// `warp_disabled`), the geometry is materialized again, and the binding rule is NEVER re-run
    /// (no unbind / rebind, whatever the outline or the Z order now say). Returns the placement it
    /// replaced (unchanged values if nothing moved); records nothing.
    ///
    /// # Errors
    /// [`PlacementError::NotBound`] for a layer not bound to an active surface,
    /// [`PlacementError::BeyondHorizon`] when the new footprint would cross the horizon, and the
    /// residency / target errors; nothing changed in each case (the caller keeps the old geometry
    /// and logs).
    pub fn refit_bound_layer(&mut self, page_idx: usize, uid: &str) -> Result<NodeGeometry, PlacementError> {
        self.refit_bound_layer_with(page_idx, uid, None, None)
    }

    /// [`Self::refit_bound_layer`] that also sets the binding's flat `rotation` (radians) and / or
    /// `scale` when given (a panel slider edit of a bound layer): `surface_uid`, `(u, v)` and
    /// `warp_disabled` are kept, the binding rule is NEVER re-run, the geometry is re-materialized
    /// through `materialize::placement_of`. Returns the placement it replaced; records nothing.
    ///
    /// # Errors
    /// As [`Self::refit_bound_layer`], plus [`PlacementError::NonFinite`] for a non-finite rotation or
    /// scale; nothing changed in each case.
    pub fn refit_bound_layer_with(&mut self, page_idx: usize, uid: &str, rotation: Option<f32>, scale: Option<f32>) -> Result<NodeGeometry, PlacementError> {
        if rotation.into_iter().chain(scale).any(|value| !value.is_finite()) {
            return Err(PlacementError::NonFinite { page: page_idx, uid: uid.to_owned() });
        }
        self.refit_with(page_idx, uid, |binding| {
            if let Some(rotation) = rotation {
                binding.rotation = rotation;
            }
            if let Some(scale) = scale {
                binding.scale = scale;
            }
        })
    }

    /// Re-materializes bound layer `uid` after `adjust` changed its binding (shared by the warp switch
    /// and the refit). Nothing changes on an error.
    fn refit_with(&mut self, page_idx: usize, uid: &str, adjust: impl FnOnce(&mut SurfaceBindingRec)) -> Result<NodeGeometry, PlacementError> {
        let page = self.page(page_idx).ok_or(PlacementError::NotResident { page: page_idx })?;
        let node = page.nodes.iter().find(|n| n.uid == uid).ok_or_else(|| PlacementError::TargetGone { page: page_idx, uid: uid.to_owned() })?;
        let size = node.drawn_size().ok_or_else(|| PlacementError::NotPlaceable { page: page_idx, uid: uid.to_owned() })?;
        let not_bound = || PlacementError::NotBound { page: page_idx, uid: uid.to_owned() };
        let mut binding = node.surface_binding.clone().ok_or_else(not_bound)?;
        let surfaces = active_surfaces(page);
        let surface = surfaces.iter().find(|s| s.uid == binding.surface_uid).ok_or_else(not_bound)?;
        adjust(&mut binding);
        let (transform, deform) = placement_of(&binding, &surface.homography, size)
            .map_err(|_| PlacementError::BeyondHorizon { page: page_idx, uid: uid.to_owned() })?;
        let geometry = NodeGeometry::new(transform, deform).with_surface_binding(Some(binding));
        self.write_node_geometry(page_idx, uid, geometry).ok_or_else(|| PlacementError::TargetGone { page: page_idx, uid: uid.to_owned() })
    }

    /// Writes a raster / text node's whole placement (one bump, surface page marked) and returns the
    /// one it replaced; `None` if the page or node is absent. Internal: the callers validated.
    fn write_node_geometry(&mut self, page_idx: usize, uid: &str, geometry: NodeGeometry) -> Option<NodeGeometry> {
        let node = self.page_mut(page_idx)?.nodes.iter_mut().find(|n| n.uid == uid)?;
        let before = NodeGeometry::new(node.transform, node.deform.take()).with_surface_binding(node.surface_binding.take());
        node.transform = geometry.transform;
        node.deform = geometry.deform;
        node.surface_binding = geometry.surface_binding;
        self.mark_surface_page(page_idx);
        self.bump_page(page_idx);
        Some(before)
    }

    /// Re-materializes node `uid` after its drawn image changed size (`old_size`), when it is bound to
    /// an active surface: the mesh follows the new image. Does NOT bump (the calling mutator already
    /// did, in the same operation). A materialization beyond the horizon keeps the old geometry
    /// (logged).
    pub(in crate::layer_model) fn rematerialize_if_resized(&mut self, page_idx: usize, uid: &str, old_size: Option<[usize; 2]>) {
        let Some(page) = self.page(page_idx) else {
            return;
        };
        let Some(node) = page.nodes.iter().find(|n| n.uid == uid) else {
            return;
        };
        let (Some(binding), Some(size)) = (node.surface_binding.clone(), node.drawn_size()) else {
            return;
        };
        if Some(size) == old_size {
            return;
        }
        let surfaces = active_surfaces(page);
        let Some(surface) = surfaces.iter().find(|s| s.uid == binding.surface_uid) else {
            return;
        };
        match placement_of(&binding, &surface.homography, size) {
            Ok((transform, deform)) => {
                if let Some(node) = self.page_mut(page_idx).and_then(|p| p.nodes.iter_mut().find(|n| n.uid == uid)) {
                    node.transform = transform;
                    node.deform = deform;
                }
            }
            Err(err) => ms_log::runtime_log::log_warn(format!(
                "[layer_doc] page {page_idx}: re-materializing resized layer '{uid}' on '{}' failed: {err}; geometry kept",
                binding.surface_uid
            )),
        }
    }

    /// Adds a transformation layer on top of the page's stack and returns the
    /// `LayerEditOp::SurfaceLifecycle` (added) to record. The source polygon is normalized (box at
    /// `(0, 0)`), `uv_size` becomes its box size and the page outline is derived. Binds nothing:
    /// layers bind at their next placement.
    ///
    /// # Errors
    /// `NotResident`; `Conflict` when the uid is taken; `Outline` for an unusable source polygon (or
    /// derived outline), `Mapping` for an unusable grid. Nothing changed.
    pub fn add_surface(&mut self, page_idx: usize, spec: SurfaceSpec) -> Result<LayerEditOp, SurfaceEditError> {
        let page = self.page(page_idx).ok_or(SurfaceEditError::NotResident { page: page_idx })?;
        if page.nodes.iter().any(|n| n.uid == spec.uid) {
            return Err(SurfaceEditError::Conflict { page: page_idx, uid: spec.uid });
        }
        let SurfaceSpec { uid, name, quad_px, source_points, display_px, transform_kind } = spec;
        let (points, _min, _size) = source::normalize(&source_points).map_err(source_error)?;
        let display_px = display_px.unwrap_or_else(|| source::default_display_px(&quad_px));
        let (body, _homography) = source::active_body(quad_px, SurfaceSourceRec { points, display_px }, transform_kind).map_err(source_error)?;
        let node = LayerNode::new_surface(&uid, &name, true, body);
        if !self.add_node(page_idx, node) {
            return Err(SurfaceEditError::NotResident { page: page_idx });
        }
        let snapshot = self.node_snapshot(page_idx, &uid).ok_or(SurfaceEditError::TargetGone { page: page_idx, uid: uid.clone() })?;
        ms_log::trace_log!(cat::LAYER_MODEL, "add_surface page={} uid={} z={}", page_idx, uid, snapshot.z);
        Ok(LayerEditOp::surface_lifecycle(page_idx, snapshot, Vec::new(), LifecycleDir::Added))
    }

    /// Removes transformation layer `uid`, unbinding every layer bound to it (each keeps its flat
    /// placement and drops its materialized mesh), and returns the `LayerEditOp::SurfaceLifecycle`
    /// (removed) to record; its undo restores the surface and every binding.
    ///
    /// # Errors
    /// `NotResident`, `TargetGone`, `NotASurface`; nothing changed.
    pub fn remove_surface(&mut self, page_idx: usize, uid: &str) -> Result<LayerEditOp, SurfaceEditError> {
        let (snapshot, bound) = self.remove_surface_step(page_idx, uid)?;
        ms_log::runtime_log::log_info(format!(
            "[layer_doc] page {page_idx}: transformation layer '{uid}' removed; {} bound layer(s) unbound",
            bound.len()
        ));
        Ok(LayerEditOp::surface_lifecycle(page_idx, snapshot, bound, LifecycleDir::Removed))
    }

    /// The removal itself (shared with the history apply): returns the removed node and the bound
    /// placements it unbound. One bump.
    pub(in crate::layer_model) fn remove_surface_step(&mut self, page_idx: usize, uid: &str) -> Result<(LayerNode, Vec<BoundGeometry>), SurfaceEditError> {
        let page = self.page_mut(page_idx).ok_or(SurfaceEditError::NotResident { page: page_idx })?;
        let position = page
            .nodes
            .iter()
            .position(|n| n.uid == uid)
            .ok_or_else(|| SurfaceEditError::TargetGone { page: page_idx, uid: uid.to_owned() })?;
        if !matches!(page.nodes[position].kind, NodeKind::Surface) {
            return Err(SurfaceEditError::NotASurface { page: page_idx, uid: uid.to_owned() });
        }
        let node = page.nodes.remove(position);
        let bound = unbind_all_from(page, uid);
        self.mark_surface_page(page_idx);
        self.bump_page(page_idx);
        Ok((node, bound))
    }

    /// Re-adds a removed surface node at `z` and restores the recorded placements of the layers it
    /// had bound (shared with the history apply). One bump. A recorded layer no longer on the page
    /// is skipped (logged).
    ///
    /// # Errors
    /// `NotResident`; `Conflict` when the uid is on the page or the stack cannot make room at `z`.
    pub(in crate::layer_model) fn restore_surface_step(&mut self, page_idx: usize, node: &LayerNode, z: u32, bound: &[BoundGeometry]) -> Result<(), SurfaceEditError> {
        let page = self.page(page_idx).ok_or(SurfaceEditError::NotResident { page: page_idx })?;
        if page.nodes.iter().any(|n| n.uid == node.uid) {
            return Err(SurfaceEditError::Conflict { page: page_idx, uid: node.uid.clone() });
        }
        if page.nodes.iter().any(|n| n.z == z) && !self.make_room_at_z(page_idx, z) {
            return Err(SurfaceEditError::Conflict { page: page_idx, uid: node.uid.clone() });
        }
        let page = self.page_mut(page_idx).ok_or(SurfaceEditError::NotResident { page: page_idx })?;
        let mut fresh = node.clone();
        fresh.z = z;
        page.nodes.push(fresh);
        page.nodes.sort_by_key(|n| n.z);
        for entry in bound {
            match page.nodes.iter_mut().find(|n| n.uid == entry.uid && !matches!(n.kind, NodeKind::Surface)) {
                Some(layer) => {
                    layer.transform = entry.geometry.transform;
                    layer.deform.clone_from(&entry.geometry.deform);
                    layer.surface_binding.clone_from(&entry.geometry.surface_binding);
                }
                None => ms_log::runtime_log::log_warn(format!(
                    "[layer_doc] page {page_idx}: layer '{}' bound to transformation layer '{}' is gone; not rebound",
                    entry.uid, node.uid
                )),
            }
        }
        self.mark_surface_page(page_idx);
        self.bump_page(page_idx);
        Ok(())
    }

    /// Moves the GRID of transformation layer `uid` (`quad_px`, page px, clockwise TL, TR, BR, BL):
    /// the source and `uv_size` are unchanged, the page outline is re-derived and every bound layer
    /// re-materialized, in one mutation. Returns the `LayerEditOp::SurfaceGeometry` to record.
    /// Bindings do not change (a layer stays bound even when the outline no longer covers it; the
    /// clip then hides it).
    ///
    /// # Errors
    /// `NotResident`, `TargetGone`, `NotASurface`, `Inert`; `Mapping` / `Outline` for an unusable
    /// grid; `BoundLayerBeyondHorizon` when a bound layer would reach beyond the new horizon.
    /// Nothing changed.
    pub fn set_surface_quad(&mut self, page_idx: usize, uid: &str, quad_px: [[f32; 2]; 4]) -> Result<LayerEditOp, SurfaceEditError> {
        let before = self.surface_shape(page_idx, uid)?;
        let after = SurfaceShape { quad_px, ..before.clone() };
        self.edit_surface_shape(page_idx, uid, before, after, BoundUpdate::Rematerialize)
    }

    /// Replaces the SOURCE polygon of transformation layer `uid` (shape and / or size; any position:
    /// it is re-normalized so its box starts at `(0, 0)`, and the display position moves by the box's
    /// former top-left so the drawn polygon stays in place). `uv_size` becomes the new box size, the
    /// page outline is re-derived, and every bound layer keeps its RELATIVE position in the box
    /// (`source::rescale_binding`; rotation and scale unchanged, so a bigger source shows it smaller)
    /// and is re-materialized, in one mutation. Returns the `LayerEditOp::SurfaceGeometry` to record.
    ///
    /// # Errors
    /// As [`Self::set_surface_quad`], `Outline` for an unusable polygon. Nothing changed.
    pub fn set_surface_source(&mut self, page_idx: usize, uid: &str, points: &[[f32; 2]]) -> Result<LayerEditOp, SurfaceEditError> {
        let before = self.surface_shape(page_idx, uid)?;
        let (points, min, _size) = source::normalize(points).map_err(source_error)?;
        let display_px = [before.source.display_px[0] + min[0], before.source.display_px[1] + min[1]];
        let after = SurfaceShape { quad_px: before.quad_px, source: SurfaceSourceRec { points, display_px } };
        self.edit_surface_shape(page_idx, uid, before, after, BoundUpdate::RescaleAndRematerialize)
    }

    /// Moves where the source of transformation layer `uid` is DRAWN (`display_px`, page px of its
    /// box's top-left). Cosmetic: the warp, the outline and every bound layer are unchanged. Still an
    /// undo step (returned `LayerEditOp::SurfaceGeometry`, cheap: it lists no bound layer), so undo
    /// puts the drawn source back where it was.
    ///
    /// # Errors
    /// `NotResident`, `TargetGone`, `NotASurface`, `Inert`, and `Mapping` for a non-finite position.
    /// Nothing changed.
    pub fn set_surface_source_display(&mut self, page_idx: usize, uid: &str, display_px: [f32; 2]) -> Result<LayerEditOp, SurfaceEditError> {
        if !display_px.iter().all(|v| v.is_finite()) {
            return Err(SurfaceEditError::Mapping(MappingError::NonFinite));
        }
        let before = self.surface_shape(page_idx, uid)?;
        let after = SurfaceShape { source: SurfaceSourceRec { display_px, ..before.source.clone() }, ..before.clone() };
        self.edit_surface_shape(page_idx, uid, before, after, BoundUpdate::None)
    }

    /// The current shape of ACTIVE surface `uid`.
    fn surface_shape(&self, page_idx: usize, uid: &str) -> Result<SurfaceShape, SurfaceEditError> {
        let page = self.page(page_idx).ok_or(SurfaceEditError::NotResident { page: page_idx })?;
        let node = page.nodes.iter().find(|n| n.uid == uid).ok_or_else(|| SurfaceEditError::TargetGone { page: page_idx, uid: uid.to_owned() })?;
        let body = node.surface_body().ok_or_else(|| SurfaceEditError::NotASurface { page: page_idx, uid: uid.to_owned() })?;
        body.shape().ok_or_else(|| SurfaceEditError::Inert { page: page_idx, uid: uid.to_owned() })
    }

    /// The live edit shared by the three shape setters: computes every bound layer's new placement
    /// first (a refusal changes nothing), then writes the shape and the layers in one bump, and
    /// returns the op carrying both shapes and the bound layers' placements before / after.
    fn edit_surface_shape(&mut self, page_idx: usize, uid: &str, before: SurfaceShape, after: SurfaceShape, update: BoundUpdate) -> Result<LayerEditOp, SurfaceEditError> {
        let old_size = source::source_size(&before.source.points);
        let page = self.page(page_idx).ok_or(SurfaceEditError::NotResident { page: page_idx })?;
        let kind = page
            .nodes
            .iter()
            .find(|n| n.uid == uid)
            .and_then(LayerNode::surface_body)
            .map(|b| b.transform_kind.clone())
            .ok_or_else(|| SurfaceEditError::TargetGone { page: page_idx, uid: uid.to_owned() })?;
        let (body, homography) = source::active_body(after.quad_px, after.source.clone(), kind).map_err(source_error)?;
        let new_size = source::source_size(&after.source.points);
        let mut bound_before = Vec::new();
        let mut bound_after = Vec::new();
        if !matches!(update, BoundUpdate::None) {
            for node in &page.nodes {
                let (Some(binding), Some(size)) = (&node.surface_binding, node.drawn_size()) else {
                    continue;
                };
                if binding.surface_uid != uid {
                    continue;
                }
                let binding = match update {
                    BoundUpdate::RescaleAndRematerialize => source::rescale_binding(binding, old_size, new_size),
                    BoundUpdate::Rematerialize | BoundUpdate::None => binding.clone(),
                };
                let (transform, deform) = placement_of(&binding, &homography, size)
                    .map_err(|_| SurfaceEditError::BoundLayerBeyondHorizon { page: page_idx, layer_uid: node.uid.clone() })?;
                bound_before.push(BoundGeometry {
                    uid: node.uid.clone(),
                    geometry: NodeGeometry::new(node.transform, node.deform.clone()).with_surface_binding(node.surface_binding.clone()),
                });
                bound_after.push(BoundGeometry { uid: node.uid.clone(), geometry: NodeGeometry::new(transform, deform).with_surface_binding(Some(binding)) });
            }
        }
        self.write_surface_shape(page_idx, uid, body, &bound_after)?;
        ms_log::trace_log!(cat::LAYER_MODEL, "surface shape edit page={} uid={} bound={}", page_idx, uid, bound_after.len());
        Ok(LayerEditOp::SurfaceGeometry { page: page_idx, uid: uid.to_owned(), before, after, bound_before: bound_before.into(), bound_after: bound_after.into() })
    }

    /// Writes surface `uid`'s new body and the listed bound layers' placements (verbatim), one bump.
    fn write_surface_shape(&mut self, page_idx: usize, uid: &str, body: SurfaceBody, bound: &[BoundGeometry]) -> Result<(), SurfaceEditError> {
        let page = self.page_mut(page_idx).ok_or(SurfaceEditError::NotResident { page: page_idx })?;
        let mut found = false;
        for node in &mut page.nodes {
            if node.uid == uid
                && let NodeBody::Surface(slot) = &mut node.body
            {
                *slot = body.clone();
                let [cx, cy] = slot.derived_centre();
                node.transform = TransformRec { cx, cy, rotation: 0.0, scale: 1.0 };
                found = true;
            } else if let Some(entry) = bound.iter().find(|b| b.uid == node.uid && !matches!(node.kind, NodeKind::Surface)) {
                node.transform = entry.geometry.transform;
                node.deform.clone_from(&entry.geometry.deform);
                node.surface_binding.clone_from(&entry.geometry.surface_binding);
            }
        }
        if !found {
            return Err(SurfaceEditError::TargetGone { page: page_idx, uid: uid.to_owned() });
        }
        self.mark_surface_page(page_idx);
        self.bump_page(page_idx);
        Ok(())
    }

    /// The history apply of `LayerEditOp::SurfaceGeometry`: sets `shape` and gives every listed
    /// layer its recorded binding, re-materialized for its CURRENT drawn size (exactly the recorded
    /// geometry when the size did not change); a layer whose re-materialization fails keeps the
    /// recorded geometry (logged), and a listed layer no longer on the page is skipped. Never refused
    /// because of a bound layer, so an undo cannot be blocked by an unrecorded re-render. One bump.
    pub(in crate::layer_model) fn apply_surface_shape_step(&mut self, page_idx: usize, uid: &str, shape: &SurfaceShape, bound: &[BoundGeometry]) -> Result<(), SurfaceEditError> {
        let page = self.page(page_idx).ok_or(SurfaceEditError::NotResident { page: page_idx })?;
        let node = page.nodes.iter().find(|n| n.uid == uid).ok_or_else(|| SurfaceEditError::TargetGone { page: page_idx, uid: uid.to_owned() })?;
        let kind = node.surface_body().map(|b| b.transform_kind.clone()).ok_or_else(|| SurfaceEditError::NotASurface { page: page_idx, uid: uid.to_owned() })?;
        let (body, homography) = source::active_body(shape.quad_px, shape.source.clone(), kind).map_err(source_error)?;
        let refitted: Vec<BoundGeometry> = bound
            .iter()
            .filter_map(|entry| {
                let layer = page.nodes.iter().find(|n| n.uid == entry.uid && !matches!(n.kind, NodeKind::Surface))?;
                let geometry = match (&entry.geometry.surface_binding, layer.drawn_size()) {
                    (Some(binding), Some(size)) => match placement_of(binding, &homography, size) {
                        Ok((transform, deform)) => NodeGeometry::new(transform, deform).with_surface_binding(Some(binding.clone())),
                        Err(err) => {
                            ms_log::runtime_log::log_warn(format!(
                                "[layer_doc] page {page_idx}: restoring layer '{}' on transformation layer '{uid}': {err}; recorded geometry kept",
                                entry.uid
                            ));
                            entry.geometry.clone()
                        }
                    },
                    (None, _) | (Some(_), None) => entry.geometry.clone(),
                };
                Some(BoundGeometry { uid: entry.uid.clone(), geometry })
            })
            .collect();
        self.write_surface_shape(page_idx, uid, body, &refitted)
    }

    /// Sets the name, visibility and transform kind of transformation layer `uid` and returns the
    /// `LayerEditOp::SurfaceParams` to record. Bumps only on a change (the op is returned either
    /// way; recording an unchanged one is harmless).
    ///
    /// # Errors
    /// `NotResident`, `TargetGone`, `NotASurface`; nothing changed.
    pub fn set_surface_params(&mut self, page_idx: usize, uid: &str, params: SurfaceParamsValue) -> Result<LayerEditOp, SurfaceEditError> {
        let before = self.set_surface_params_step(page_idx, uid, params.clone())?;
        Ok(LayerEditOp::SurfaceParams { page: page_idx, uid: uid.to_owned(), before, after: params })
    }

    /// The edit of [`Self::set_surface_params`] (shared with the history apply); returns the
    /// parameters it replaced.
    pub(in crate::layer_model) fn set_surface_params_step(&mut self, page_idx: usize, uid: &str, params: SurfaceParamsValue) -> Result<SurfaceParamsValue, SurfaceEditError> {
        let page = self.page_mut(page_idx).ok_or(SurfaceEditError::NotResident { page: page_idx })?;
        let node = page.nodes.iter_mut().find(|n| n.uid == uid).ok_or_else(|| SurfaceEditError::TargetGone { page: page_idx, uid: uid.to_owned() })?;
        let NodeBody::Surface(body) = &mut node.body else {
            return Err(SurfaceEditError::NotASurface { page: page_idx, uid: uid.to_owned() });
        };
        let before = SurfaceParamsValue { name: node.name.clone(), visible: node.visible, transform_kind: body.transform_kind.clone() };
        if before == params {
            return Ok(before);
        }
        node.name = params.name;
        node.visible = params.visible;
        body.transform_kind = params.transform_kind;
        self.mark_surface_page(page_idx);
        self.bump_page(page_idx);
        Ok(before)
    }

    /// The page's full transformation-layer state as its saves write it, or `None` when the page is
    /// not resident or carries no surface state (see the `surface_pages` field of `LayerDoc`).
    #[must_use]
    pub fn page_surfaces_edit(&self, page_idx: usize) -> Option<SurfacesEdit> {
        if !self.surface_pages.contains(&page_idx) {
            return None;
        }
        self.page(page_idx).map(surfaces_edit_of)
    }
}

impl LayerEditOp {
    /// A surface lifecycle op: `node` is the surface node (snapshot right after the add, or as it was
    /// removed), re-added at its own `z`; `bound` are the placements of the layers it had bound
    /// (empty for an add).
    #[must_use]
    pub fn surface_lifecycle(page: usize, node: LayerNode, bound: Vec<BoundGeometry>, dir: LifecycleDir) -> Self {
        let z = node.z;
        LayerEditOp::SurfaceLifecycle { page, node: Arc::new(node), z, bound: bound.into(), dir }
    }
}
