/*
File: tab/transform_layer/mod.rs

Purpose:
The typing tab's side of transformation layers («Слой трансформации», `surface` in the model): a
layer of the hierarchy that renders nothing itself and warps the text and raster layers bound to it
(model, math and doc operations: `ms_models::layer_model::surface`). This module owns the tab's
projection of a page's transformation layers, the edit mode and its selection, the binding-aware
placement of a layer (the intent a settle hands to `LayerDoc::set_layer_placement`), the live
preview of a bound layer while it is moved, rotated or scaled, the warp switch of the layer menus,
the one funnel every transformation-layer doc edit goes through, and the per-frame settle of an
editor drag.

Main responsibilities:
- `TypingTransformLayerState`: per-page `ProjectedSurface`s (rebuilt by `sync_from_doc`), the edit
  mode flag, the selected transformation layer, the open editor drag, the queued page-menu requests;
- `placement_intent` / `warp_active` / `flat_delta`: the pure placement rules of a bound layer (the
  warp-disabled / warped split itself is `surface::materialize::placement_of`);
- `TypingTextOverlayLayer::{refresh_bound_layer_previews, settle_surface_layer_move,
  toggle_layer_warp, with_surface_doc, drive_transform_layer_drag_settle}`.

Submodules: `editor` (canvas pass: page menu, derived outlines, grid and source with their handles,
drags), `create` (new layer at a click, geometry writes, source presets), `panel` (the «Слой
трансформации» dock tab body), `clip` (outline clip
of bound layers on the canvas and in export), `vector` (the «Векторный» kind: route owner, page
mesh, derived page-vector renders of bound texts for the canvas and the exports).

Notes:
- A bound, warp-enabled layer's `deform` is the MATERIALIZED mesh of its binding (never an own
  mesh): its geometry reaches the doc only through `set_layer_placement` (a settle), never through
  the raw reconcile funnels, which skip bound layers.
- `use super::*;` pulls in the parent module's types; methods are `pub(super)` for the siblings.
*/

use super::*;
use ms_models::layer_model::history::NodeGeometry;
use ms_models::layer_model::layer_doc::{LayerDoc, LayerNode};
use ms_models::layer_model::manifest::{SurfaceBindingRec, SurfaceMappingRec, SurfaceSourceRec, SurfaceTransformKind};
use ms_models::layer_model::surface::mapping::SurfaceMapping;
use ms_models::layer_model::surface::materialize::placement_of;
use ms_models::layer_model::surface::{PlacementError, PlacementIntent, SurfaceGrid};

pub(super) mod clip;
mod create;
mod editor;
mod panel;
#[cfg(test)]
mod tests;
pub(super) mod vector;

/// One transformation layer of a page as the tab projected it from the doc.
#[derive(Debug, Clone)]
pub(super) struct ProjectedSurface {
    pub(super) uid: String,
    pub(super) name: String,
    /// Unified Z of the node (shared with text and raster layers).
    pub(super) z: u32,
    pub(super) visible: bool,
    /// The DERIVED page outline (forward image of the source; clip and hit test), page px. Never
    /// edited directly.
    pub(super) outline_px: Vec<[f32; 2]>,
    /// The on-disk mapping (an unknown kind kept verbatim): the grid (perspective quad or mesh
    /// lattice) over the source box.
    pub(super) mapping: SurfaceMappingRec,
    /// The flat source (normalized points in real units, and where its box is drawn); `None` only
    /// for an inert record.
    pub(super) source: Option<SurfaceSourceRec>,
    pub(super) transform_kind: SurfaceTransformKind,
    /// The usable mapping (either mode), `None` for an INERT layer (unknown mapping kind, unusable
    /// grid or source): it binds nothing, cannot be edited and draws dimmed.
    pub(super) active_mapping: Option<SurfaceMapping>,
}

impl ProjectedSurface {
    /// The projection of a doc surface node, `None` for a raster / text node.
    fn of_node(node: &LayerNode) -> Option<Self> {
        let body = node.surface_body()?;
        Some(Self {
            uid: node.uid.clone(),
            name: node.name.clone(),
            z: node.z,
            visible: node.visible,
            outline_px: body.outline_px.clone(),
            mapping: body.mapping.clone(),
            source: body.source.clone(),
            transform_kind: body.transform_kind.clone(),
            active_mapping: body.active_mapping(),
        })
    }

    /// The grid (perspective quad, clockwise TL, TR, BR, BL, or mesh lattice; page px) and the
    /// source of an ACTIVE layer (`None` for an inert one: not editable).
    #[must_use]
    pub(super) fn editable(&self) -> Option<(SurfaceGrid, &SurfaceSourceRec)> {
        self.active_mapping.as_ref()?;
        Some((SurfaceGrid::of_rec(&self.mapping)?, self.source.as_ref()?))
    }
}

/// Which part of a transformation layer an editor drag moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SurfaceDragKind {
    /// One grid handle: a quad corner (0..4, clockwise from top-left: the perspective), a lattice
    /// point (row-major index) of a rectangle-grid layer (boundary points always, interior ones only
    /// while the lattice's interior handles are free), or a contour-grid handle (its
    /// `ContourGrid::points_px` index: boundary, inner rings, centre).
    GridCorner(usize),
    /// The whole grid (dragged inside the derived outline).
    Grid,
    /// The rotation handle above the grid's top edge: turns the whole grid about its centre
    /// (`editor::grid_centre`) by the pointer's angle change around it (the source is not turned).
    GridRotate,
    /// The drawn source: only where it is drawn (`display_px`), never the warp.
    SourceBody,
    /// One source vertex (its shape).
    SourceVertex(usize),
    /// One corner of the source box (0..4 clockwise from top-left): scales the source, the opposite
    /// corner fixed (its size; non-uniform).
    SourceCorner(usize),
    /// The middle of one source box side (0..4: top, right, bottom, left): stretches the source
    /// along that side's normal only, the opposite side fixed.
    SourceSide(usize),
}

/// An open editor drag of a transformation layer (`editor.rs`). The working copy is always rebuilt
/// from the BASE plus the total pointer delta, so a drag back to the press point restores it.
#[derive(Debug, Clone)]
pub(super) struct SurfaceDrag {
    pub(super) page_idx: usize,
    pub(super) uid: String,
    pub(super) kind: SurfaceDragKind,
    /// The grid at the press (either mode).
    pub(super) base_grid: SurfaceGrid,
    /// The source's normalized points at the press (flat units; control points of a smooth source).
    pub(super) base_source: Vec<[f32; 2]>,
    /// Whether the source is smooth (kept by every source drag).
    pub(super) smooth: bool,
    /// Where the source box was drawn at the press (page px).
    pub(super) base_display: [f32; 2],
    /// Page point of the press.
    pub(super) press_page_px: [f32; 2],
    /// The last VALID working copy (an invalid frame keeps the previous one): the grid, the source
    /// points (flat units relative to `base_display`, possibly not normalized yet) and the drawn
    /// position.
    pub(super) grid: SurfaceGrid,
    pub(super) source: Vec<[f32; 2]>,
    pub(super) display: [f32; 2],
    /// The derived outline and the mapping of the working copy, built ONCE per working-copy change
    /// (`update_surface_drag`; a contour mapping is a costly solve) and read by the frame's drawing
    /// and preview; at the press, the projection's cached ones.
    pub(super) working_outline: Vec<[f32; 2]>,
    pub(super) working_mapping: SurfaceMapping,
    /// The doc's mapping at the press: what a contour-mode source edit is re-laid out against
    /// (`surface::grid_after_source_edit`, the release's own rule).
    pub(super) base_mapping: SurfaceMapping,
    /// The pointer's latest source shape is one the release would refuse (a contour-mode source
    /// that is not star-shaped): the last valid copy stays and the outline is drawn refused.
    pub(super) refused: bool,
    /// Whether the working copy moved off the base at all (a bare click records nothing).
    pub(super) changed: bool,
}

/// The tab's transformation-layer state (one field of `TypingTextOverlayLayer`).
#[derive(Debug, Default)]
pub(super) struct TypingTransformLayerState {
    /// Projected transformation layers per page, bottom-to-top by Z. Rewritten by every doc
    /// projection of the page (`sync_from_doc`).
    surfaces_by_page: HashMap<usize, Vec<ProjectedSurface>>,
    /// The edit mode (Actions panel «Слои трансформации»): transformation layers are drawn,
    /// hit-tested and edited only while it is on.
    mode_open: bool,
    /// The selected transformation layer `(page, uid)`; its dock tab shows while the mode is on.
    selected: Option<(usize, String)>,
    /// The open editor drag, if any (an undo blocker).
    drag: Option<SurfaceDrag>,
    /// «Создать текст» asked for a create editor centred on this page point (applied by the
    /// tab's top-left hook, which has the canvas).
    pending_create_text_at: Option<(usize, [f32; 2])>,
    /// A create from the page menu asked to switch the edit mode on (the panel owns the flag).
    mode_on_request: bool,
    /// The «Имя» field being edited: `(page, uid, text)`.
    name_edit: Option<(usize, String, String)>,
    /// What the page widget's popup of a page shows (set by the click that opened it).
    page_menu: Option<(usize, editor::PageMenuTarget)>,
    /// Outline coverage of the bound layers' clip on the canvas (`clip.rs`).
    pub(super) coverage: clip::CoverageCache,
    /// View preferences of the panel («Видимость сетки» / «Видимость исходника»), stored inverted so
    /// the default is "shown"; persisted at exit (`TextTab.transform_layer_grid_visible` /
    /// `transform_layer_source_visible`, `tab/studio_tab.rs`). Not doc data.
    grid_hidden: bool,
    source_hidden: bool,
    /// Shorter side of the visible canvas area in page px (screen size / zoom), measured every
    /// frame; sizes a new layer (`create::default_quad_side`). `None` before the first frame.
    viewport_min_side_px: Option<f32>,
    /// An explicit selection asked for the «Слой трансформации» dock tab to be brought to the
    /// front; held until the dock confirms it (`TypingTabState::draw`), dropped with the selection.
    panel_focus_request: bool,
    /// The panel's remembered ellipse handle count (`None` = `create::ELLIPSE_HANDLES_DEFAULT`) and
    /// rotation (degrees, within `create::ellipse_rotation_max_deg`): what the next «Эллипс» press and
    /// a regeneration use. Tab state, not doc data (a source stores no rotation).
    ellipse_handles: Option<usize>,
    ellipse_rotation_deg: f32,
    /// The smooth source whose ellipse parameters changed and were not written yet (`(page, uid)`):
    /// the panel writes it once the widget interaction ends (released, unfocused).
    ellipse_commit_pending: Option<(usize, String)>,
    /// The lattice size the panel's «Ручек по горизонтали» / «Ручек по вертикали» were set to and
    /// not written yet (`(page, uid, cols, rows)`): shown instead of the doc's size and written as
    /// ONE step once the widget interaction ends, like the ellipse parameters.
    mesh_size_pending: Option<(usize, String, usize, usize)>,
    /// The contour counts the panel's density field («Ручек на сторону» / «Ручек по контуру») and
    /// «Внутренние кольца» were set to and not written yet (`(page, uid, density, rings)`): shown
    /// instead of the doc's counts and written as ONE step once the widget interaction ends.
    contour_counts_pending: Option<(usize, String, usize, usize)>,
    /// Where the last canvas select click of a transformation layer landed (`(page, page px)`): a
    /// click near it again cycles to the next overlapping layer below (`editor::pick_on_click`).
    last_select_click: Option<(usize, [f32; 2])>,
    /// The derived vector products of the texts bound to «Векторный» layers (`vector.rs`): never
    /// persisted, rebuilt on worker threads when their key moves.
    pub(super) vector: vector::SurfaceVectorRenders,
}

impl TypingTransformLayerState {
    /// The remembered ellipse handle count.
    #[must_use]
    pub(super) fn ellipse_handles(&self) -> usize {
        self.ellipse_handles.unwrap_or(create::ELLIPSE_HANDLES_DEFAULT)
    }

    /// The remembered ellipse rotation, degrees.
    #[must_use]
    pub(super) fn ellipse_rotation_deg(&self) -> f32 {
        self.ellipse_rotation_deg
    }

    /// Remembers the ellipse parameters: the count clamped into
    /// `ELLIPSE_HANDLES_MIN..=ELLIPSE_HANDLES_MAX`, the rotation clamped into that count's range (so a
    /// count change clamps the remembered rotation).
    pub(super) fn set_ellipse_params(&mut self, handles: usize, rotation_deg: f32) {
        let handles = handles.clamp(create::ELLIPSE_HANDLES_MIN, create::ELLIPSE_HANDLES_MAX);
        self.ellipse_handles = Some(handles);
        self.ellipse_rotation_deg = create::clamp_ellipse_rotation(rotation_deg, handles);
    }

    /// The page point of the last canvas select click on `page_idx` (`None`: none, or on another
    /// page).
    #[must_use]
    pub(super) fn last_select_click(&self, page_idx: usize) -> Option<[f32; 2]> {
        self.last_select_click.filter(|(page, _)| *page == page_idx).map(|(_, point)| point)
    }

    /// Records a canvas select click at `point` on `page_idx` (`None`: no point known, forgets it).
    pub(super) fn set_last_select_click(&mut self, page_idx: usize, point: Option<[f32; 2]>) {
        self.last_select_click = point.map(|point| (page_idx, point));
    }

    /// Whether the edit mode is on.
    #[must_use]
    pub(super) fn mode_open(&self) -> bool {
        self.mode_open
    }

    /// Shorter side of the visible canvas area in page px, if measured.
    #[must_use]
    pub(super) fn viewport_min_side_px(&self) -> Option<f32> {
        self.viewport_min_side_px
    }

    /// Records the visible canvas area's shorter side in page px (`None` when unknown).
    pub(super) fn set_viewport_min_side_px(&mut self, side: Option<f32>) {
        self.viewport_min_side_px = side;
    }

    /// Mirrors the panel's mode flag. Leaving the mode drops the selection, the name edit and an
    /// open drag WITHOUT settling it (the shape the user saw last frame is the doc's again on the
    /// next projection).
    pub(super) fn set_mode_open(&mut self, open: bool) {
        if self.mode_open == open {
            return;
        }
        ms_log::trace_log!(cat::TYPING, "transform_layers mode open={}", open);
        self.mode_open = open;
        if !open {
            self.selected = None;
            self.panel_focus_request = false;
            self.drag = None;
            self.name_edit = None;
        }
    }

    /// Whether the selected layer's grid (lines, grid handles and the rotation handle) is drawn and
    /// editable.
    #[must_use]
    pub(in crate::tab) fn grid_visible(&self) -> bool {
        !self.grid_hidden
    }

    /// Whether the selected layer's source is drawn and editable.
    #[must_use]
    pub(in crate::tab) fn source_visible(&self) -> bool {
        !self.source_hidden
    }

    /// Sets the two view preferences (the panel checkboxes; the exit settings seed them once).
    pub(in crate::tab) fn set_view(&mut self, grid_visible: bool, source_visible: bool) {
        self.grid_hidden = !grid_visible;
        self.source_hidden = !source_visible;
    }

    /// Takes a pending request of the page menu to switch the edit mode on.
    #[must_use]
    pub(super) fn take_mode_on_request(&mut self) -> bool {
        std::mem::take(&mut self.mode_on_request)
    }

    /// Takes a pending «Создать текст» request: `(page, centre in page px)`.
    #[must_use]
    pub(super) fn take_create_text_request(&mut self) -> Option<(usize, [f32; 2])> {
        self.pending_create_text_at.take()
    }

    /// The projected transformation layers of `page_idx`, bottom-to-top (empty when none).
    #[must_use]
    pub(super) fn page_surfaces(&self, page_idx: usize) -> &[ProjectedSurface] {
        self.surfaces_by_page.get(&page_idx).map_or(&[], Vec::as_slice)
    }

    /// The projected transformation layer `uid` of `page_idx`.
    #[must_use]
    pub(super) fn surface(&self, page_idx: usize, uid: &str) -> Option<&ProjectedSurface> {
        self.page_surfaces(page_idx).iter().find(|surface| surface.uid == uid)
    }

    /// The usable mapping (either mode; a cheap clone) of transformation layer `uid` (`None`:
    /// absent or inert).
    #[must_use]
    pub(super) fn mapping(&self, page_idx: usize, uid: &str) -> Option<SurfaceMapping> {
        self.surface(page_idx, uid).and_then(|surface| surface.active_mapping.clone())
    }

    /// The selected transformation layer `(page, uid)`, if any.
    #[must_use]
    pub(super) fn selected(&self) -> Option<(usize, &str)> {
        self.selected.as_ref().map(|(page, uid)| (*page, uid.as_str()))
    }

    /// Selects transformation layer `uid` of `page_idx` (`None` clears the selection).
    /// Any `Some` (even the already selected layer) requests the panel's dock tab be brought to
    /// the front, so re-selecting after switching to another tab of that panel shows it again.
    pub(super) fn select(&mut self, selection: Option<(usize, String)>) {
        if self.selected != selection {
            self.name_edit = None;
        }
        self.panel_focus_request = selection.is_some();
        self.selected = selection;
    }

    /// Whether a selection is waiting for its dock tab to be brought to the front.
    #[must_use]
    pub(in crate::tab) fn panel_focus_requested(&self) -> bool {
        self.panel_focus_request
    }

    /// Drops the focus request once the dock brought the tab to the front.
    pub(in crate::tab) fn clear_panel_focus_request(&mut self) {
        self.panel_focus_request = false;
    }

    /// Whether an editor drag is open.
    #[must_use]
    pub(super) fn drag_open(&self) -> bool {
        self.drag.is_some()
    }

    /// Drops an open editor drag without writing it (the DISCARD path).
    pub(super) fn discard_drag(&mut self) {
        self.drag = None;
    }

    /// Rebuilds the projection of `page_idx` from the doc page's nodes and returns the uids of the
    /// transformation layers whose shape changed, appeared or disappeared (the layers bound to them
    /// need their clip recomputed). A selection or drag whose layer is gone is dropped.
    pub(super) fn project_page(&mut self, page_idx: usize, nodes: &[LayerNode]) -> HashSet<String> {
        let fresh: Vec<ProjectedSurface> = nodes.iter().filter_map(ProjectedSurface::of_node).collect();
        let old = self.surfaces_by_page.remove(&page_idx).unwrap_or_default();
        let mut changed: HashSet<String> = HashSet::new();
        for surface in &fresh {
            let same = old.iter().any(|o| o.uid == surface.uid && o.outline_px == surface.outline_px && o.mapping == surface.mapping && o.source == surface.source);
            if !same {
                changed.insert(surface.uid.clone());
            }
        }
        for surface in &old {
            if !fresh.iter().any(|f| f.uid == surface.uid) {
                changed.insert(surface.uid.clone());
            }
        }
        let alive = |uid: &str| fresh.iter().any(|surface| surface.uid == uid);
        if self.selected.as_ref().is_some_and(|(page, uid)| *page == page_idx && !alive(uid)) {
            self.select(None);
        }
        if self.drag.as_ref().is_some_and(|drag| drag.page_idx == page_idx && !alive(&drag.uid)) {
            self.drag = None;
        }
        if fresh.is_empty() {
            self.coverage.forget_page(page_idx);
        } else {
            self.surfaces_by_page.insert(page_idx, fresh);
        }
        changed
    }

    /// Forgets the projection of `page_idx` (its doc projection was dropped).
    pub(super) fn forget_page(&mut self, page_idx: usize) {
        self.surfaces_by_page.remove(&page_idx);
        self.coverage.forget_page(page_idx);
        if self.selected.as_ref().is_some_and(|(page, _)| *page == page_idx) {
            self.select(None);
        }
        if self.drag.as_ref().is_some_and(|drag| drag.page_idx == page_idx) {
            self.drag = None;
        }
    }

    /// Forgets every projection (chapter reload).
    pub(super) fn clear_projection(&mut self) {
        self.surfaces_by_page.clear();
        self.coverage = clip::CoverageCache::default();
        self.select(None);
        self.drag = None;
    }
}

/// Whether `binding` warps its layer: bound and not warp-disabled. Such a layer's deform mesh is
/// materialized from the binding, and the outline clip applies to it.
#[must_use]
pub(super) fn warp_active(binding: Option<&SurfaceBindingRec>) -> bool {
    binding.is_some_and(|binding| !binding.warp_disabled)
}

/// The intent a settle hands to `LayerDoc::set_layer_placement` for a layer whose live placement
/// is `geometry`: a bound, warp-enabled layer's mesh is the binding's materialized cache, so it is
/// placed by its page transform alone (the doc re-resolves the binding and re-materializes);
/// any other layer's mesh is its OWN deform (a layer with one is never bound).
#[must_use]
pub(super) fn placement_intent(geometry: &NodeGeometry) -> PlacementIntent {
    let deform = if warp_active(geometry.surface_binding.as_ref()) { None } else { geometry.deform.clone() };
    PlacementIntent::Affine { transform: geometry.transform, deform }
}

/// The flat-space step of a page-space drag: the flat point under `anchor + delta` minus the one
/// under `anchor` (exact, through the inverse mapping; a keyboard nudge uses the layer centre as
/// its anchor). `None` when either point has no preimage (beyond the horizon).
#[must_use]
pub(super) fn flat_delta(mapping: &SurfaceMapping, anchor_page_px: [f32; 2], delta_page_px: [f32; 2]) -> Option<[f32; 2]> {
    let from = mapping.inverse(anchor_page_px)?;
    let to = mapping.inverse([anchor_page_px[0] + delta_page_px[0], anchor_page_px[1] + delta_page_px[1]])?;
    Some([to[0] - from[0], to[1] - from[1]])
}

/// Which layer store a warp switch or a surface-space settle addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BoundLayerRef {
    /// Index into `overlays`.
    Overlay(usize),
    /// Index into `raster_layers_by_page[page]`.
    Raster(usize),
}

impl TypingTextOverlayLayer {
    /// The binding of overlay `overlay_idx`, if bound.
    #[must_use]
    pub(super) fn overlay_binding(&self, overlay_idx: usize) -> Option<&SurfaceBindingRec> {
        self.overlays.get(overlay_idx).and_then(|overlay| overlay.surface_binding.as_ref())
    }

    /// The binding of raster `raster_idx` of `page_idx`, if bound.
    #[must_use]
    pub(super) fn raster_binding(&self, page_idx: usize, raster_idx: usize) -> Option<&SurfaceBindingRec> {
        self.raster_layers_by_page.get(&page_idx).and_then(|layers| layers.get(raster_idx)).and_then(|layer| layer.surface_binding.as_ref())
    }

    /// Re-materializes the live preview of every bound layer of `page_idx` whose rotation or scale
    /// changed in the runtime since its binding last saw them (a rotation drag, a wheel spin, a scale
    /// command): the binding takes the new values and the mesh follows. A layer driven by the open
    /// move session is skipped (the session writes it). Runtime-only; the settle reaches the doc.
    pub(super) fn refresh_bound_layer_previews(&mut self, page_idx: usize) {
        const EPS: f32 = 1e-5;
        let page_size = self.page_size_px(page_idx);
        let moving = self.move_session.as_ref().filter(|session| session.page_idx == page_idx).map(|session| session.target);
        let mut dirty: Vec<usize> = Vec::new();
        for (overlay_idx, overlay) in self.overlays.iter_mut().enumerate() {
            if overlay.page_idx != page_idx || moving == Some(TypingLayerMoveTarget::Overlay(overlay_idx)) {
                continue;
            }
            let Some(binding) = overlay.surface_binding.as_mut() else {
                continue;
            };
            let rotation = overlay.angle_deg.to_radians();
            if (rotation - binding.rotation).abs() <= EPS && (overlay.user_scale - binding.scale).abs() <= EPS {
                continue;
            }
            let Some(mapping) = self.transform_layers.mapping(page_idx, &binding.surface_uid) else {
                continue;
            };
            let mut next = binding.clone();
            next.rotation = rotation;
            next.scale = overlay.user_scale;
            let Ok((transform, deform)) = placement_of(&next, &mapping, overlay.size_px) else {
                continue;
            };
            *binding = next;
            overlay.center_page_px = [transform.cx, transform.cy];
            overlay.deform_mesh = deform.and_then(|rec| TypingOverlayDeformMesh::from_deform_rec(&rec, page_size));
            dirty.push(overlay_idx);
        }
        for overlay_idx in dirty {
            self.mark_overlay_geometry_changed(overlay_idx, true);
        }
        let Some(layers) = self.raster_layers_by_page.get_mut(&page_idx) else {
            return;
        };
        for (raster_idx, layer) in layers.iter_mut().enumerate() {
            if moving == Some(TypingLayerMoveTarget::Raster(raster_idx)) {
                continue;
            }
            let Some(binding) = layer.surface_binding.as_mut() else {
                continue;
            };
            if (layer.transform.rotation - binding.rotation).abs() <= EPS && (layer.transform.scale - binding.scale).abs() <= EPS {
                continue;
            }
            let Some(mapping) = self.transform_layers.mapping(page_idx, &binding.surface_uid) else {
                continue;
            };
            let mut next = binding.clone();
            next.rotation = layer.transform.rotation;
            next.scale = layer.transform.scale;
            let Ok((transform, deform)) = placement_of(&next, &mapping, layer.image.size) else {
                continue;
            };
            *binding = next;
            layer.transform = transform;
            layer.deform = deform;
            // The clip follows the warp; the texture is re-clipped from the fresh mesh.
            layer.clip_stale = true;
        }
    }

    /// Writes a flat-space move into the target's store: the binding of `base` shifted by the flat
    /// step of the page delta (`flat_delta`), then its placement (`placement_of`) as the live
    /// preview. A frame whose result has no page image (beyond the horizon) leaves the layer where
    /// the last valid frame put it. Returns whether the geometry changed.
    pub(super) fn write_surface_move_geometry(
        &mut self,
        target: TypingLayerMoveTarget,
        page_idx: usize,
        base: &SurfaceBindingRec,
        anchor_page_px: [f32; 2],
        delta_page_px: [f32; 2],
        page_size: [usize; 2],
    ) -> bool {
        let Some(mapping) = self.transform_layers.mapping(page_idx, &base.surface_uid) else {
            return false;
        };
        let Some([du, dv]) = flat_delta(&mapping, anchor_page_px, delta_page_px) else {
            return false;
        };
        let mut binding = base.clone();
        binding.u += du;
        binding.v += dv;
        match target {
            TypingLayerMoveTarget::Overlay(overlay_idx) => {
                let Some(overlay) = self.overlays.get_mut(overlay_idx).filter(|overlay| overlay.page_idx == page_idx) else {
                    return false;
                };
                if overlay.surface_binding.as_ref() == Some(&binding) {
                    return false;
                }
                let Ok((transform, deform)) = placement_of(&binding, &mapping, overlay.size_px) else {
                    return false;
                };
                overlay.center_page_px = [transform.cx, transform.cy];
                overlay.deform_mesh = deform.and_then(|rec| TypingOverlayDeformMesh::from_deform_rec(&rec, page_size));
                overlay.surface_binding = Some(binding);
                true
            }
            TypingLayerMoveTarget::Raster(raster_idx) => {
                let Some(layer) = self.raster_layers_by_page.get_mut(&page_idx).and_then(|layers| layers.get_mut(raster_idx)) else {
                    return false;
                };
                if layer.surface_binding.as_ref() == Some(&binding) {
                    return false;
                }
                let Ok((transform, deform)) = placement_of(&binding, &mapping, layer.image.size) else {
                    return false;
                };
                layer.transform = transform;
                layer.deform = deform;
                layer.surface_binding = Some(binding);
                true
            }
        }
    }

    /// The «Отключить / Включить искривление» item of a layer menu: flips the warp of bound layer
    /// `layer` of `page_idx` in the doc (`set_layer_warp_disabled`), records ONE `Geometry` step and
    /// persists the page. Returns whether the doc took it.
    pub(super) fn toggle_layer_warp(&mut self, page_idx: usize, layer: BoundLayerRef) -> bool {
        let target = match layer {
            BoundLayerRef::Overlay(idx) => self.overlays.get(idx).filter(|overlay| overlay.page_idx == page_idx).map(|overlay| (overlay.uid.clone(), overlay.surface_binding.clone())),
            BoundLayerRef::Raster(idx) => self
                .raster_layers_by_page
                .get(&page_idx)
                .and_then(|layers| layers.get(idx))
                .map(|layer| (layer.uid.clone(), layer.surface_binding.clone())),
        };
        let Some((uid, Some(binding))) = target else {
            return false;
        };
        let disabled = !binding.warp_disabled;
        ms_log::trace_log!(cat::TYPING, "transform_layers warp toggle page={} uid={} disabled={}", page_idx, uid, disabled);
        let applied = self.with_surface_doc(page_idx, |doc| {
            let before = doc.set_layer_warp_disabled(page_idx, &uid, disabled)?;
            if let Some(after) = doc.node_geometry(page_idx, &uid) {
                doc.record_edit(ms_models::layer_model::history::LayerEditOp::Geometry { page: page_idx, uid: uid.clone(), before, after });
            }
            Ok::<(), PlacementError>(())
        });
        match applied {
            Some(Ok(())) => {
                self.mark_bound_layer_clip_dirty(page_idx, &uid);
                true
            }
            Some(Err(err)) => {
                ms_log::runtime_log::log_warn(format!("[typing] warp switch of layer {uid} on page {page_idx} refused: {err}"));
                self.pending_status_error = Some(t!("typing.transform_layer.warp_switch_failed_error").to_string());
                false
            }
            None => false,
        }
    }

    /// Settles a move session whose base was a binding (`TypingLayerMoveBase::Surface`): places the
    /// layer in flat space through `set_layer_placement(Uv)` (the doc may rebind it to another
    /// transformation layer or unbind it), records ONE `Geometry` step from `before` and persists
    /// the page. A refused placement (beyond the horizon) re-projects the doc's geometry and tells
    /// the user.
    pub(super) fn settle_surface_layer_move(&mut self, page_idx: usize, target: TypingLayerMoveTarget, before: Option<NodeGeometry>) {
        let live = match target {
            TypingLayerMoveTarget::Overlay(idx) => self.overlays.get(idx).map(|overlay| (overlay.uid.clone(), overlay.surface_binding.clone())),
            TypingLayerMoveTarget::Raster(idx) => self
                .raster_layers_by_page
                .get(&page_idx)
                .and_then(|layers| layers.get(idx))
                .map(|layer| (layer.uid.clone(), layer.surface_binding.clone())),
        };
        let Some((uid, Some(binding))) = live else {
            return;
        };
        let intent = PlacementIntent::Uv { u: binding.u, v: binding.v, rotation: binding.rotation, scale: binding.scale };
        let applied = self.with_surface_doc(page_idx, |doc| {
            let doc_before = doc.set_layer_placement(page_idx, &uid, intent)?;
            let before = before.unwrap_or(doc_before);
            if let Some(after) = doc.node_geometry(page_idx, &uid)
                && !undo::same_geometry(&after, &before)
            {
                doc.record_edit(ms_models::layer_model::history::LayerEditOp::Geometry { page: page_idx, uid: uid.clone(), before, after });
            }
            Ok::<(), PlacementError>(())
        });
        match applied {
            Some(Ok(())) => {
                if let TypingLayerMoveTarget::Overlay(idx) = target {
                    let page_size = self.page_size_px(page_idx);
                    self.sync_centering_frame_to_layer(idx, page_size);
                    self.flush_overlay_texture_if_stale(idx);
                    // The deferred text save also writes the frame the move re-bound.
                    self.mark_placement_save_dirty();
                }
                self.mark_bound_layer_clip_dirty(page_idx, &uid);
            }
            Some(Err(err)) => {
                ms_log::runtime_log::log_warn(format!("[typing] move of layer {uid} on page {page_idx} on its transformation layer refused: {err}; the doc placement is restored"));
                self.pending_status_error = Some(t!("typing.transform_layer.move_refused_error").to_string());
            }
            None => {}
        }
    }

    /// The ONE funnel of this tab's transformation-layer doc edits: settles the coalesced wheel
    /// gesture, locks the doc, re-projects a stale page first (the doc wins), pushes unrecorded live
    /// text geometry (the re-projection below must not drop it), runs `edit`, re-projects the page
    /// and enqueues its whole-page save (rasters, texts and transformation layers: a surface edit
    /// re-materializes bound layers of both kinds). `edit` records its own history step. `None` when
    /// no doc is wired, the lock is poisoned or the page is not resident.
    pub(super) fn with_surface_doc<R>(&mut self, page_idx: usize, edit: impl FnOnce(&mut LayerDoc) -> R) -> Option<R> {
        self.settle_geometry_stream();
        let doc = self.layer_doc.clone()?;
        let Ok(mut guard) = doc.lock() else {
            ms_log::runtime_log::log_warn(format!("[typing] transformation-layer edit on page {page_idx} skipped: the shared layer document lock is poisoned"));
            return None;
        };
        guard.page(page_idx)?;
        if self.projection_stale(page_idx, &guard) {
            self.sync_from_doc(page_idx, &guard);
        }
        if doc_layers::reconcile_page_text_geometry_into_doc(&self.overlays, page_idx, &mut guard) {
            guard.mark_page_changed(page_idx);
        }
        let result = edit(&mut guard);
        self.sync_from_doc(page_idx, &guard);
        if let Some(dir) = self.layers_primary_dir.clone()
            && let Err(err) = guard.enqueue_page_save(page_idx, &dir, self.layers_fallback_dir.as_deref())
        {
            ms_log::runtime_log::log_error(format!("[typing] transformation-layer edit on page {page_idx}: page save not enqueued: {err}"));
            self.raster_save_retry_pages.insert(page_idx);
        }
        Some(result)
    }

    /// Places a just-created layer `uid` of `page_idx` through `set_layer_placement` so it binds to
    /// the transformation layer it lands on (as a dropped layer does) and re-projects the page. Nothing
    /// on a page without transformation layers, or for a layer the doc does not hold (an image
    /// overlay). Records nothing: the caller records the create, which then carries the binding.
    pub(super) fn bind_created_layer(&mut self, page_idx: usize, uid: &str) {
        if self.transform_layers.page_surfaces(page_idx).is_empty() {
            return;
        }
        let Some(doc) = self.layer_doc.clone() else {
            return;
        };
        let Ok(mut guard) = doc.lock() else {
            ms_log::runtime_log::log_warn(format!("[typing] created layer {uid} on page {page_idx} not bound: the shared layer document lock is poisoned"));
            return;
        };
        let Some(geometry) = guard.node_geometry(page_idx, uid) else {
            return;
        };
        match guard.set_layer_placement(page_idx, uid, placement_intent(&geometry)) {
            Ok(_) => {
                ms_log::trace_log!(cat::TYPING, "transform_layer created layer {} page={} bound={}", uid, page_idx, guard.node_geometry(page_idx, uid).is_some_and(|placed| placed.surface_binding.is_some()));
                self.sync_from_doc(page_idx, &guard);
            }
            Err(err) => ms_log::runtime_log::log_warn(format!("[typing] created layer {uid} on page {page_idx} not placed on its transformation layer: {err}")),
        }
    }

    /// Marks the clip of layer `uid` of `page_idx` (or of every layer bound to transformation layer
    /// `uid`) for recomputation: overlays re-upload, rasters re-clip.
    pub(super) fn mark_bound_layer_clip_dirty(&mut self, page_idx: usize, uid: &str) {
        let overlays: Vec<usize> = self
            .overlays
            .iter()
            .enumerate()
            .filter(|(_, overlay)| overlay.page_idx == page_idx && (overlay.uid == uid || overlay.surface_binding.as_ref().is_some_and(|b| b.surface_uid == uid)))
            .map(|(idx, _)| idx)
            .collect();
        for idx in overlays {
            self.mark_overlay_pixels_dirty(idx);
        }
        if let Some(layers) = self.raster_layers_by_page.get_mut(&page_idx) {
            for layer in layers.iter_mut().filter(|layer| layer.uid == uid || layer.surface_binding.as_ref().is_some_and(|b| b.surface_uid == uid)) {
                layer.clip_stale = true;
                layer.invalidate_texture();
            }
        }
    }

    /// Once-per-frame settle of the transformation-layer editor drag (called by the move settle
    /// driver after `canvas.draw`): a drag whose pointer button is up is written to the doc.
    pub(super) fn drive_transform_layer_drag_settle(&mut self, ctx: &egui::Context) {
        if self.transform_layers.drag.is_some() && !self.layer_gesture_button_down(ctx) {
            self.settle_surface_drag();
        }
    }

    /// Whether overlay `overlay_idx` shows a clip that depends on its placement (page mask or a
    /// warp-enabled binding), so a geometry change must re-upload its texture.
    #[must_use]
    pub(super) fn overlay_clip_follows_geometry(&self, overlay_idx: usize) -> bool {
        self.overlays.get(overlay_idx).is_some_and(|overlay| overlay.mask_clip_enabled || warp_active(overlay.surface_binding.as_ref()))
    }

    /// Whether the own transform mode («Войти в режим трансформации») is unavailable for a layer
    /// with `binding`: own mesh and a warp-enabled binding are mutually exclusive.
    #[must_use]
    pub(super) fn own_transform_blocked(binding: Option<&SurfaceBindingRec>) -> bool {
        warp_active(binding)
    }

    /// The layer-menu item of a bound layer: «Отключить искривление» / «Включить искривление».
    /// Nothing for an unbound layer. Returns whether the item was clicked (the caller closes the
    /// menu).
    pub(super) fn draw_warp_menu_item(&mut self, menu_ui: &mut egui::Ui, page_idx: usize, layer: BoundLayerRef) -> bool {
        let binding = match layer {
            BoundLayerRef::Overlay(idx) => self.overlay_binding(idx),
            BoundLayerRef::Raster(idx) => self.raster_binding(page_idx, idx),
        };
        let Some(binding) = binding else {
            return false;
        };
        let label = if binding.warp_disabled { t!("typing.context_menu.enable_surface_warp") } else { t!("typing.context_menu.disable_surface_warp") };
        if menu_ui.button(label).clicked() {
            self.toggle_layer_warp(page_idx, layer);
            return true;
        }
        false
    }
}

/// The transform-mode items of a layer menu while the layer follows a transformation layer with
/// its warp on: «Войти в режим трансформации» (and the vector one for a text, `with_vector`) shown
/// disabled, with the reason.
pub(super) fn draw_blocked_transform_mode_items(menu_ui: &mut egui::Ui, with_vector: bool) {
    menu_ui
        .add_enabled(false, egui::Button::new(t!("typing.context_menu.enter_transform_mode_raster")))
        .on_disabled_hover_text(t!("typing.context_menu.own_deform_while_bound_hint"));
    if with_vector {
        menu_ui
            .add_enabled(false, egui::Button::new(t!("typing.context_menu.enter_transform_mode_vector")))
            .on_disabled_hover_text(t!("typing.context_menu.own_deform_while_bound_hint"));
    }
}
