/*
File: tab/undo.rs

Purpose:
The typing tab's side of the chapter's ONE layer undo history (`ms_models::layer_model::history`,
held by the shared `LayerDoc` and shared with the PS editor): the recording helpers every layer edit
site of this tab calls, the coalesced wheel-rotation gesture, the undo gate, the `typing.undo` /
`typing.redo` driver with its re-projection, the «Слои» panel's undo / redo row, and the localized
names of the history's edit kinds.

Main responsibilities:
- record ONE `LayerEditOp` per settled edit, right after the edit reached the doc:
  `commit_overlay_geometry` (overlay placement: the runtime's settled geometry is placed in the doc
  synchronously through `LayerDoc::set_layer_placement`, which keeps or resolves the
  transformation-layer binding; brief lock, no I/O), `persist_raster_geometry_recorded` (raster placement, over
  the existing `persist_raster_*_deferred` funnel), `record_node_added` / `record_layer_edit`
  (lifecycle, visibility, mask clip, Z order);
- the wheel-rotation "geometry stream" (`note_wheel_geometry_change`), one undo step per wheel spin,
  committed after `GEOMETRY_STREAM_IDLE_SECS` of quiet or before anything else is recorded or undone;
- `undo_layer_edit`: the gate (`undo_blocker`), the doc's own undo / redo (which persists the page
  itself), then the runtime refresh: runtime-only removal of a text layer the step deleted and a
  re-projection of the step's page. Nothing is persisted again here;
- `draw_undo_redo_row` and `layer_edit_kind_label` (UI text, i18n keys only).

Notes:
- The tab's runtime writes placement into the doc only while its projection of that page is current
  (`projection_stale`; ARCHITECTURE §12): otherwise the doc wins and the page is re-projected first.
  The funnels that enforce it are `doc_layers.rs::route_to_doc_reporting`, `persist.rs::
  sync_overlay_state_into_doc` and `selection_rasters.rs::persist_current_page_rasters`.
- Text content and parameter edits are NOT in the history (they are renders, not layer edits).
- `use super::*;` pulls in the parent module's types; methods are `pub(super)` for the siblings.

Recording contract:
- Recorded (observer style, right after the edit reached the doc): every placement gesture as ONE
  `Geometry` step — a move session (pointer, nudge hold, finger), an overlay rotation / deform-handle /
  brush drag, a raster rotation / perspective drag, a scale command, a Ctrl+wheel spin (coalesced: one
  step after 0.5 s of quiet, before any other record or undo, and at the tab-leave / exit /
  save-to-project flushes; dropped by DISCARD and when its page went stale meanwhile, so it never lands
  after a newer step of another tab), raster perspective-mode entry and «Сбросить трансформацию» of both
  kinds; the eye (`Visibility`), mask clip of overlays and rasters (`MaskClip`), ⬆/⬇ (`ZOrder`), delete
  and create / duplicate / image import (`NodeLifecycle`, a create after its render landed in the doc).
  An overlay's `before` is its runtime placement at gesture start (`undo_before` of the move session /
  drag state); a raster's is the doc's value at the write.
- Transformation layers: create / delete (`SurfaceLifecycle`), grid, source and source-position edits
  (`SurfaceGeometry`), name / transform kind (`SurfaceParams`) and the warp switch of a bound layer
  (`Geometry`) are one step each; a placement of a bound layer carries its binding.
- Not recorded: text content and render-parameter edits (incl. vector transform, width drags,
  auto-typing), the image panel's raster transform fields, the automatic clamps.
- A current projection adopts the new revision after the synchronous push (no re-projection); a stale
  one re-projects.
- The gate (`undo_blocker`) refuses — `false` + trace log — while a move session, any drag, a
  vector-transform session, a transformation-layer editor drag, the layout editor, or a load / save /
  render job is in flight (the work `maybe_reproject_from_doc_version` backs off for). The «Слои» row
  is disabled while the mask is edited, like the commands; the layout editor hides the panel body.
  Before an undo, live text geometry of every current page is reconciled into the doc so the
  re-projection cannot drop an unrecorded deferred edit.
*/

use super::*;
use ms_models::layer_model::history::{LayerEditKind, LayerEditOp, LifecycleDir, NodeGeometry, UndoOutcome};
use ms_models::layer_model::surface::PlacementError;
use ms_models::layer_model::layer_doc::{LayerDoc, NodeBody};
use ms_models::layer_model::manifest::{DeformRec, TransformRec};

/// Seconds without a further wheel notch after which a wheel-rotation gesture is recorded as ONE
/// undo step (a spin of the wheel is one gesture, not one step per notch).
const GEOMETRY_STREAM_IDLE_SECS: f64 = 0.5;

/// Which history walk a command asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UndoDirection {
    Undo,
    Redo,
}

/// Which geometry store a coalesced wheel gesture edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamLayerKind {
    /// A text / image overlay: the runtime holds the live geometry, pushed into the doc on commit.
    Overlay,
    /// A raster: every notch already reached the doc (`persist_raster_transform_deferred`).
    Raster,
}

/// An open wheel-rotation gesture whose undo step is not recorded yet.
#[derive(Debug, Clone)]
struct GeometryStream {
    page_idx: usize,
    uid: String,
    kind: StreamLayerKind,
    /// The layer's placement before the first notch.
    before: NodeGeometry,
    /// App time (`ctx.input(|i| i.time)`) of the last notch.
    last_change_s: f64,
}

/// The tab's undo-side state (one field of `TypingTextOverlayLayer`).
#[derive(Debug, Default)]
pub(super) struct TypingUndoState {
    stream: Option<GeometryStream>,
}

/// The doc form of a runtime deform mesh.
fn deform_rec_from_mesh(mesh: &TypingOverlayDeformMesh) -> DeformRec {
    DeformRec { cols: mesh.cols, rows: mesh.rows, points_px: mesh.points_px.clone() }
}

/// An overlay runtime's placement in the form the doc stores (the value a `Geometry` step carries),
/// its transformation-layer binding included (a value without it would UNBIND a bound layer when
/// written back).
pub(super) fn overlay_node_geometry(overlay: &TypingOverlayRuntime) -> NodeGeometry {
    NodeGeometry::new(overlay.transform_rec(), overlay.deform_mesh.as_ref().map(deform_rec_from_mesh)).with_surface_binding(overlay.surface_binding.clone())
}

/// A raster projection's placement in the form the doc stores, its binding included.
fn raster_node_geometry(layer: &TypingRasterLayer) -> NodeGeometry {
    NodeGeometry::new(layer.transform, layer.deform.clone()).with_surface_binding(layer.surface_binding.clone())
}

/// Whether two placements are exactly equal, transformation-layer binding included (raw `f32`
/// comparison: the question is "would recording this step change anything", not "are they close").
#[must_use]
pub(super) fn same_geometry(a: &NodeGeometry, b: &NodeGeometry) -> bool {
    let same_transform = |x: &TransformRec, y: &TransformRec| x.cx == y.cx && x.cy == y.cy && x.rotation == y.rotation && x.scale == y.scale;
    let same_deform = match (a.deform.as_ref(), b.deform.as_ref()) {
        (None, None) => true,
        (Some(x), Some(y)) => x.cols == y.cols && x.rows == y.rows && x.points_px == y.points_px,
        (Some(_), None) | (None, Some(_)) => false,
    };
    same_transform(&a.transform, &b.transform) && same_deform && a.surface_binding == b.surface_binding
}

/// The localized name of an undo step's kind (the history carries stable ids, never UI text).
#[must_use]
pub(super) fn layer_edit_kind_label(kind: LayerEditKind) -> String {
    match kind {
        LayerEditKind::Geometry => t!("typing.undo.kind_geometry_label").to_string(),
        LayerEditKind::Visibility => t!("typing.undo.kind_visibility_label").to_string(),
        LayerEditKind::Opacity => t!("typing.undo.kind_opacity_label").to_string(),
        LayerEditKind::MaskClip => t!("typing.undo.kind_mask_clip_label").to_string(),
        LayerEditKind::GroupVisibility => t!("typing.undo.kind_group_visibility_label").to_string(),
        LayerEditKind::GroupOpacity => t!("typing.undo.kind_group_opacity_label").to_string(),
        LayerEditKind::ZOrder => t!("typing.undo.kind_z_order_label").to_string(),
        LayerEditKind::AddLayer => t!("typing.undo.kind_add_layer_label").to_string(),
        LayerEditKind::DeleteLayer => t!("typing.undo.kind_delete_layer_label").to_string(),
        LayerEditKind::RasterPixels => t!("typing.undo.kind_raster_pixels_label").to_string(),
        LayerEditKind::SurfaceParams => t!("typing.undo.kind_surface_params_label").to_string(),
    }
}

/// How a raster placement write changes the node: the affine transform only, or the transform plus
/// the deform mesh (`None` = "Сбросить трансформацию").
#[derive(Debug, Clone)]
pub(super) enum RasterGeometryWrite {
    Transform,
    Deform(Option<DeformRec>),
}

impl TypingTextOverlayLayer {
    /// Whether this tab's projection of `page_idx` lags the doc: the page was projected before and
    /// the doc's page revision moved since (a PS-tab edit, or a doc undo). A page never projected is
    /// not stale (there is nothing older to protect it from).
    #[must_use]
    pub(super) fn projection_stale(&self, page_idx: usize, doc: &LayerDoc) -> bool {
        self.projected_page_revision.get(&page_idx).is_some_and(|projected| *projected != doc.page_revision(page_idx))
    }

    /// Records `op` into the chapter history (observer style: the doc already holds the edit). Any
    /// open wheel gesture is recorded first, so the history keeps the order the user acted in.
    pub(super) fn record_layer_edit(&mut self, op: LayerEditOp) {
        self.settle_geometry_stream();
        self.record_layer_edit_now(op);
    }

    /// [`Self::record_layer_edit`] without the stream settle (the stream commit itself uses it).
    fn record_layer_edit_now(&mut self, op: LayerEditOp) {
        let Some(doc) = self.layer_doc.clone() else {
            return;
        };
        match doc.lock() {
            Ok(mut guard) => guard.record_edit(op),
            Err(_) => ms_log::runtime_log::log_warn(format!(
                "[typing] layer undo: the shared layer document lock is poisoned; the {} step of page {} was not recorded",
                op.kind().label_id(),
                op.page()
            )),
        }
    }

    /// Records the ADD of node `uid` on `page_idx`, which must already be in the doc at its final
    /// Z: a full snapshot (pixels included) is taken now. No-op when the node is not in the doc (an
    /// image overlay, or a create the doc refused).
    pub(super) fn record_node_added(&mut self, page_idx: usize, uid: &str) {
        let snapshot = self.layer_doc.as_ref().and_then(|doc| doc.lock().ok()).and_then(|guard| guard.node_snapshot(page_idx, uid));
        match snapshot {
            Some(node) => self.record_layer_edit(LayerEditOp::node_lifecycle(page_idx, node, LifecycleDir::Added)),
            None => ms_log::trace_log!(cat::TYPING, "undo: add of {} on page {} not recorded (no doc node)", uid, page_idx),
        }
    }

    /// The doc's exact Z of every node of `page_idx` (the `before` / `after` of a `ZOrder` step).
    #[must_use]
    pub(super) fn doc_z_order_snapshot(&self, page_idx: usize) -> Option<Vec<ms_models::layer_model::history::ZSlot>> {
        self.layer_doc.as_ref().and_then(|doc| doc.lock().ok()).and_then(|guard| guard.z_order_snapshot(page_idx))
    }

    /// Records a unified Z reorder of `page_idx` whose doc state before it was `before`; nothing when
    /// the order did not change (a move at the end of the stack).
    pub(super) fn record_z_order_change(&mut self, page_idx: usize, before: Option<Vec<ms_models::layer_model::history::ZSlot>>) {
        let (Some(before), Some(after)) = (before, self.doc_z_order_snapshot(page_idx)) else {
            return;
        };
        if before != after {
            self.record_layer_edit(LayerEditOp::ZOrder { page: page_idx, before, after });
        }
    }

    /// Settles a placement gesture of overlay `overlay_idx`: places its CURRENT runtime geometry in
    /// the doc synchronously through `LayerDoc::set_layer_placement` (one page bump, brief lock, no
    /// I/O; the deferred text save stays the persistence trigger) and records ONE `Geometry` step
    /// from `before` (the geometry at gesture start) to the doc's result. The placement resolves the
    /// transformation-layer binding (`transform_layer::placement_intent`): a layer dropped on a
    /// transformation layer binds and is warped, one rotated or scaled on its own stays bound. When
    /// the doc's result is what the runtime shows and the projection was current, it adopts the new
    /// revision; otherwise (a stale projection, or a binding the placement resolved) the page is
    /// re-projected. Returns whether the doc took the write (false: no doc, page not resident, or
    /// the overlay has no doc node, e.g. an image overlay).
    pub(super) fn commit_overlay_geometry(&mut self, overlay_idx: usize, before: NodeGeometry) -> bool {
        self.settle_geometry_stream();
        self.push_and_record_overlay_geometry(overlay_idx, before)
    }

    /// The body of [`Self::commit_overlay_geometry`], without the stream settle.
    fn push_and_record_overlay_geometry(&mut self, overlay_idx: usize, before: NodeGeometry) -> bool {
        let Some((page_idx, uid, live)) = self.overlays.get(overlay_idx).map(|overlay| (overlay.page_idx, overlay.uid.clone(), overlay_node_geometry(overlay))) else {
            return false;
        };
        let Some(doc) = self.layer_doc.clone() else {
            return false;
        };
        let Ok(mut guard) = doc.lock() else {
            ms_log::runtime_log::log_warn(format!(
                "[typing] layer placement of {uid} on page {page_idx} not pushed: the shared layer document lock is poisoned"
            ));
            return false;
        };
        if guard.page(page_idx).is_none() {
            return false;
        }
        let stale = self.projection_stale(page_idx, &guard);
        // A doc that already holds this placement is not bumped (no needless re-projection here or
        // in the PS tab); the step is still recorded when the gesture changed something.
        let already_there = guard.node_geometry(page_idx, &uid).is_some_and(|current| same_geometry(&current, &live));
        if !already_there {
            match guard.set_layer_placement(page_idx, &uid, transform_layer::placement_intent(&live)) {
                Ok(_) => {}
                Err(PlacementError::TargetGone { .. }) => {
                    ms_log::trace_log!(cat::TYPING, "undo: overlay {} on page {} has no doc node; placement not recorded", uid, page_idx);
                    return false;
                }
                Err(err) => {
                    ms_log::runtime_log::log_warn(format!("[typing] layer placement of {uid} on page {page_idx} not pushed: {err}"));
                    return false;
                }
            }
        }
        let Some(after) = guard.node_geometry(page_idx, &uid) else {
            return false;
        };
        if stale || !same_geometry(&after, &live) {
            // The doc wins: a stale page, or a placement whose binding / materialized warp differs
            // from the live preview (a drop onto a transformation layer warps on release).
            ms_log::trace_log!(cat::SYNC, "commit_overlay_geometry page={} stale={} re-projecting", page_idx, stale);
            self.sync_from_doc(page_idx, &guard);
        } else if let Some(projected) = self.projected_page_revision.get_mut(&page_idx) {
            *projected = guard.page_revision(page_idx);
        }
        if !same_geometry(&before, &after) {
            guard.record_edit(LayerEditOp::Geometry { page: page_idx, uid, before, after });
        }
        true
    }

    /// Records the end of an overlay drag (rotation, a deform handle or a brush stroke) held in
    /// `drag_state`, when it changed anything. The caller keeps its own texture flush and deferred
    /// save mark; this only pushes the geometry into the doc and records the step.
    pub(super) fn settle_overlay_drag_undo(&mut self) {
        if !self.drag_has_changes {
            return;
        }
        let Some((overlay_idx, before)) = self.drag_state.as_ref().and_then(|state| state.undo_before.clone().map(|before| (state.overlay_idx, before))) else {
            return;
        };
        self.commit_overlay_geometry(overlay_idx, before);
    }

    /// The overlay's current placement, captured at a gesture start as the undo step's `before`.
    #[must_use]
    pub(super) fn overlay_undo_geometry(&self, overlay_idx: usize) -> Option<NodeGeometry> {
        self.overlays.get(overlay_idx).map(overlay_node_geometry)
    }

    /// The overlay menu's «Сбросить трансформацию»: drops the overlay's deform mesh and records the
    /// change as one placement step. The caller keeps the texture refresh and the deferred save.
    pub(super) fn reset_overlay_deform_recorded(&mut self, overlay_idx: usize) {
        let Some(before) = self.overlay_undo_geometry(overlay_idx) else {
            return;
        };
        if let Some(overlay) = self.overlays.get_mut(overlay_idx) {
            overlay.deform_mesh = None;
        }
        self.commit_overlay_geometry(overlay_idx, before);
    }

    /// The overlay menu's mask-clip toggle: flips the runtime flag, writes it into the doc text node
    /// at once (so a later re-projection, e.g. after an undo, reads the same value) and records one
    /// `MaskClip` step. The texture is re-clipped and the deferred text save marked.
    pub(super) fn toggle_overlay_mask_clip_recorded(&mut self, overlay_idx: usize) {
        let Some((page_idx, uid, old)) = self.overlays.get(overlay_idx).map(|overlay| (overlay.page_idx, overlay.uid.clone(), overlay.mask_clip_enabled)) else {
            return;
        };
        let new = !old;
        if let Some(overlay) = self.overlays.get_mut(overlay_idx) {
            overlay.mask_clip_enabled = new;
        }
        ms_log::trace_log!(cat::TYPING, "overlay_mask_clip_toggle idx={} enabled={}", overlay_idx, new);
        let routed = self.route_to_doc_reporting(page_idx, |doc| match doc.node_mut(page_idx, &uid).map(|node| &mut node.body) {
            Some(NodeBody::Text { mask_clip, .. }) => {
                *mask_clip = Some(new);
                true
            }
            Some(NodeBody::Raster { .. } | NodeBody::Surface(_)) | None => false,
        });
        if routed {
            // `before` is the value the user saw (a stored `None` means "off"), so an undo restores
            // exactly that and a re-projection reads it back.
            self.record_layer_edit(LayerEditOp::MaskClip { page: page_idx, uid, before: Some(old), after: Some(new) });
        }
        self.mark_overlay_pixels_dirty(overlay_idx);
        // EDIT (mask-clip toggle from the context menu): deferred.
        self.mark_placement_save_dirty();
    }

    /// Writes a raster's placement through the deferred persist funnel
    /// (`persist_raster_transform_deferred` / `persist_raster_deform_deferred`) and records ONE
    /// `Geometry` step from the doc's placement before the write to the one after it (the raster
    /// projection is a copy of the doc, so the doc's prior value is the gesture start).
    #[must_use]
    pub(super) fn persist_raster_geometry_recorded(
        &mut self,
        page_idx: usize,
        uid: &str,
        transform: TransformRec,
        write: RasterGeometryWrite,
    ) -> RasterPersistDispatch {
        self.settle_geometry_stream();
        let before = self.doc_node_geometry(page_idx, uid);
        let dispatch = match write {
            RasterGeometryWrite::Transform => self.persist_raster_transform_deferred(page_idx, uid, transform),
            RasterGeometryWrite::Deform(deform) => self.persist_raster_deform_deferred(page_idx, uid, transform, deform),
        };
        if let (Some(before), Some(after)) = (before, self.doc_node_geometry(page_idx, uid))
            && !same_geometry(&before, &after)
        {
            self.record_layer_edit_now(LayerEditOp::Geometry { page: page_idx, uid: uid.to_owned(), before, after });
        }
        dispatch
    }

    /// The doc's placement of node `uid` on `page_idx`, if the doc holds it.
    fn doc_node_geometry(&self, page_idx: usize, uid: &str) -> Option<NodeGeometry> {
        self.layer_doc.as_ref().and_then(|doc| doc.lock().ok()).and_then(|guard| guard.node_geometry(page_idx, uid))
    }

    /// Notes one wheel-rotation notch of the selected layer, BEFORE it changes the geometry: opens a
    /// coalesced gesture capturing the current placement as its `before` (or extends the open one for
    /// the same layer). A gesture of another layer is recorded first. `now_s` is the app time.
    pub(super) fn note_wheel_geometry_change(&mut self, now_s: f64) {
        let target = if let Some(idx) = self.selected_overlay_idx {
            self.overlays.get(idx).map(|overlay| (overlay.page_idx, overlay.uid.clone(), StreamLayerKind::Overlay, overlay_node_geometry(overlay)))
        } else {
            self.selected_raster_page.zip(self.selected_raster_idx).and_then(|(page_idx, idx)| {
                self.raster_layers_by_page
                    .get(&page_idx)
                    .and_then(|layers| layers.get(idx))
                    .map(|layer| (page_idx, layer.uid.clone(), StreamLayerKind::Raster, raster_node_geometry(layer)))
            })
        };
        let Some((page_idx, uid, kind, before)) = target else {
            return;
        };
        if let Some(open) = self.undo.stream.as_mut()
            && open.page_idx == page_idx
            && open.uid == uid
            && open.kind == kind
        {
            open.last_change_s = now_s;
            return;
        }
        self.settle_geometry_stream();
        self.undo.stream = Some(GeometryStream { page_idx, uid, kind, before, last_change_s: now_s });
    }

    /// Per-frame driver of the coalesced wheel gesture: records it once the wheel has been quiet for
    /// [`GEOMETRY_STREAM_IDLE_SECS`], otherwise asks for the frame that will.
    pub(super) fn drive_geometry_stream_settle(&mut self, ctx: &egui::Context) {
        let Some(last) = self.undo.stream.as_ref().map(|stream| stream.last_change_s) else {
            return;
        };
        let idle = ctx.input(|input| input.time) - last;
        if idle >= GEOMETRY_STREAM_IDLE_SECS {
            self.settle_geometry_stream();
        } else {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(GEOMETRY_STREAM_IDLE_SECS - idle));
        }
    }

    /// Records the open wheel gesture, if any, as one `Geometry` step. An overlay's geometry is pushed
    /// into the doc first; a raster's is already there. Dropped (logged) when the page's projection
    /// went stale meanwhile: the doc won, so there is no gesture result left to record.
    pub(super) fn settle_geometry_stream(&mut self) {
        let Some(stream) = self.undo.stream.take() else {
            return;
        };
        match stream.kind {
            StreamLayerKind::Overlay => {
                let Some(overlay_idx) = self.overlays.iter().position(|overlay| overlay.uid == stream.uid && overlay.page_idx == stream.page_idx) else {
                    return;
                };
                let stale = self.layer_doc.as_ref().and_then(|doc| doc.lock().ok()).is_some_and(|guard| self.projection_stale(stream.page_idx, &guard));
                if stale {
                    ms_log::trace_log!(cat::TYPING, "undo: wheel gesture of {} dropped, page {} was re-projected meanwhile", stream.uid, stream.page_idx);
                    return;
                }
                self.push_and_record_overlay_geometry(overlay_idx, stream.before);
            }
            StreamLayerKind::Raster => {
                // Every notch already reached the doc through the funnel, which left the projection
                // current. A stale page means another tab edited it since: its step is newer than this
                // gesture, so recording this one now would land out of order — drop it.
                let stale = self.layer_doc.as_ref().and_then(|doc| doc.lock().ok()).is_some_and(|guard| self.projection_stale(stream.page_idx, &guard));
                if stale {
                    ms_log::trace_log!(cat::TYPING, "undo: wheel gesture of raster {} dropped, page {} changed in the doc meanwhile", stream.uid, stream.page_idx);
                    return;
                }
                if let Some(after) = self.doc_node_geometry(stream.page_idx, &stream.uid)
                    && !same_geometry(&stream.before, &after)
                {
                    self.record_layer_edit_now(LayerEditOp::Geometry { page: stream.page_idx, uid: stream.uid, before: stream.before, after });
                }
            }
        }
    }

    /// Drops the open wheel gesture without recording it (the DISCARD path: recording would push an
    /// overlay's geometry into the doc the user is throwing away).
    pub(super) fn drop_geometry_stream(&mut self) {
        self.undo.stream = None;
    }

    /// Why an undo / redo must not run now, or `None`. Any runtime edit in flight would be overwritten
    /// by the re-projection or would write its stale state over the step (the same blockers
    /// `maybe_reproject_from_doc_version` backs off for, plus every open gesture and editor).
    #[must_use]
    pub(super) fn undo_blocker(&self) -> Option<&'static str> {
        let blockers: [(bool, &'static str); 16] = [
            (self.move_session.is_some(), "a layer move is in progress"),
            (self.drag_state.is_some(), "a layer drag is in progress"),
            (self.raster_drag_state.is_some(), "a raster drag is in progress"),
            (self.vector_transform_drag.is_some(), "a vector transform drag is in progress"),
            (self.vector_transform_mesh.is_some(), "a vector transform session is open"),
            (self.touch_layer_move.is_some(), "a finger drag is in progress"),
            (self.width_resize_drag.is_some(), "a width drag is in progress"),
            (self.centering_frame_drag.is_some(), "a centering-frame drag is in progress"),
            (self.layout_editor.is_some(), "the layout editor is open"),
            (self.transform_layers.drag_open(), "a transformation-layer drag is in progress"),
            (self.loading_rx.is_some(), "the chapter is loading"),
            (self.save_rx.is_some(), "a text save is in flight"),
            (self.create_render_state.is_some(), "a create render is in flight"),
            (self.create_raster_state.is_some(), "an image create is in flight"),
            (self.raster_effects_state.is_some(), "an effects render is in flight"),
            (self.edit_render_rx.is_some(), "an edit render is in flight"),
        ];
        blockers.into_iter().find_map(|(blocked, reason)| blocked.then_some(reason))
    }

    /// `typing.undo` / `typing.redo` (and the «Слои» panel's buttons): one step of the chapter's layer
    /// history. Refused (returns false, trace log) while [`Self::undo_blocker`] names a reason. The
    /// doc applies the step and persists its page itself; this only refreshes the runtime: a text
    /// layer the step deleted loses its runtime, then the page is re-projected from the doc (which
    /// re-creates a re-added text layer with its texture). Returns whether anything changed.
    pub(super) fn undo_layer_edit(&mut self, direction: UndoDirection) -> bool {
        if let Some(reason) = self.undo_blocker() {
            ms_log::trace_log!(cat::TYPING, "undo refused direction={:?} reason={}", direction, reason);
            return false;
        }
        self.settle_geometry_stream();
        let (Some(doc), Some(layers_dir)) = (self.layer_doc.clone(), self.layers_primary_dir.clone()) else {
            ms_log::trace_log!(cat::TYPING, "undo refused direction={:?} reason=no layer document wired", direction);
            return false;
        };
        let fallback = self.layers_fallback_dir.clone();
        let result = {
            let Ok(mut guard) = doc.lock() else {
                ms_log::runtime_log::log_warn("[typing] layer undo skipped: the shared layer document lock is poisoned");
                return false;
            };
            // Live text geometry the doc does not have yet (an unrecorded deferred edit, e.g. a
            // visibility-limit clamp) would be overwritten by the re-projection below: push it first,
            // on every page whose projection is current (a stale page's runtime is not authoritative).
            self.reconcile_current_text_geometry(&mut guard);
            match direction {
                UndoDirection::Undo => guard.undo(&layers_dir, fallback.as_deref()),
                UndoDirection::Redo => guard.redo(&layers_dir, fallback.as_deref()),
            }
        };
        match result {
            Ok(None) => {
                ms_log::trace_log!(cat::TYPING, "undo direction={:?}: nothing to apply", direction);
                false
            }
            Ok(Some(outcome)) => {
                self.apply_undo_outcome(&doc, &outcome);
                true
            }
            Err(err) => {
                // The doc already logged the failure and pruned the page's history; its state may have
                // moved, so the page is re-projected and the user told.
                ms_log::runtime_log::log_error(format!("[typing] layer {direction:?} failed: {err}"));
                self.pending_status_error = Some(tf!("typing.status.undo_failed_error", error = err.to_string()));
                if let Ok(guard) = doc.lock()
                    && guard.page(err.page()).is_some()
                {
                    self.sync_from_doc(err.page(), &guard);
                }
                true
            }
        }
    }

    /// Pushes the runtime text geometry of every page whose projection is current into `doc`
    /// (`reconcile_page_text_geometry_into_doc`), marking each changed page so the PS tab sees it and
    /// adopting the new revision (the runtime already shows it).
    fn reconcile_current_text_geometry(&mut self, doc: &mut LayerDoc) {
        let pages: BTreeSet<usize> = self.overlays.iter().map(|overlay| overlay.page_idx).collect();
        for page_idx in pages {
            if doc.page(page_idx).is_none() || self.projection_stale(page_idx, doc) {
                continue;
            }
            if doc_layers::reconcile_page_text_geometry_into_doc(&self.overlays, page_idx, doc) {
                doc.mark_page_changed(page_idx);
                if let Some(projected) = self.projected_page_revision.get_mut(&page_idx) {
                    *projected = doc.page_revision(page_idx);
                }
            }
        }
    }

    /// Refreshes the runtime after an applied history step: drops the runtime of a text layer the
    /// step removed (re-projection never drops runtimes), re-projects the page, re-binds the
    /// centering frame of a layer whose placement moved, and surfaces a failed page save.
    fn apply_undo_outcome(&mut self, doc: &Arc<Mutex<LayerDoc>>, outcome: &UndoOutcome) {
        ms_log::trace_log!(
            cat::TYPING,
            "undo applied page={} kind={} uids={:?} skipped={}",
            outcome.page,
            outcome.applied.label_id(),
            outcome.uids,
            outcome.skipped
        );
        if outcome.applied == LayerEditKind::DeleteLayer {
            for uid in &outcome.uids {
                if let Some(idx) = self.overlays.iter().position(|overlay| &overlay.uid == uid && overlay.page_idx == outcome.page) {
                    self.remove_overlay_runtime(idx);
                }
            }
        }
        match doc.lock() {
            Ok(guard) => {
                if guard.page(outcome.page).is_some() {
                    self.sync_from_doc(outcome.page, &guard);
                }
            }
            Err(_) => ms_log::runtime_log::log_warn("[typing] layer undo: the page could not be re-projected, the shared layer document lock is poisoned"),
        }
        if outcome.applied == LayerEditKind::Geometry {
            let page_size = self.page_size_px(outcome.page);
            for uid in &outcome.uids {
                if let Some(idx) = self.overlays.iter().position(|overlay| &overlay.uid == uid && overlay.page_idx == outcome.page) {
                    self.mark_overlay_geometry_changed(idx, false);
                    // An explicit placement makes the centering frame follow the layer (as a move
                    // does), or the per-frame reconciliation would pull the layer straight back.
                    let frame_before = self.overlays.get(idx).and_then(|overlay| overlay.centering_frame);
                    self.sync_centering_frame_to_layer(idx, page_size);
                    if self.overlays.get(idx).and_then(|overlay| overlay.centering_frame) != frame_before {
                        // The frame is runtime-owned and reaches the doc only through the text save.
                        self.mark_placement_save_dirty();
                    }
                }
            }
        }
        if outcome.persist_error.is_some() {
            self.pending_status_error = Some(t!("typing.status.undo_save_failed_error").to_string());
        } else if outcome.skipped > 0 {
            // Older steps whose layer is gone, or a transformation-layer step the current page
            // refuses, were skipped (the doc logged each); the step shown is the one applied.
            self.pending_status_error = Some(tf!("typing.status.undo_steps_skipped_warning", n = outcome.skipped));
        }
    }

    /// The «Слои» panel's undo / redo row: two buttons naming the step they would apply (hover) and
    /// the command's binding. Disabled when the history is empty, [`Self::undo_blocker`] holds, or
    /// `mask_editing` (the commands are off there too; the layout editor hides this panel body).
    pub(super) fn draw_undo_redo_row(&mut self, ui: &mut egui::Ui, mask_editing: bool) {
        let (undo_kind, redo_kind) = self
            .layer_doc
            .as_ref()
            .and_then(|doc| doc.lock().ok())
            .map_or((None, None), |guard| (guard.peek_undo_kind(), guard.peek_redo_kind()));
        let blocked = self.undo_blocker().is_some();
        let mut clicked = None;
        ui.horizontal(|ui| {
            let rows = [
                (UndoDirection::Undo, undo_kind, t!("typing.layers.undo_button"), self.input_labels.undo.clone()),
                (UndoDirection::Redo, redo_kind, t!("typing.layers.redo_button"), self.input_labels.redo.clone()),
            ];
            for (direction, kind, text, binding) in rows {
                let tooltip = match (direction, kind) {
                    (UndoDirection::Undo, Some(kind)) => tf!("typing.layers.undo_tooltip", action = layer_edit_kind_label(kind), binding = binding),
                    (UndoDirection::Redo, Some(kind)) => tf!("typing.layers.redo_tooltip", action = layer_edit_kind_label(kind), binding = binding),
                    (UndoDirection::Undo, None) => tf!("typing.layers.nothing_to_undo_tooltip", binding = binding),
                    (UndoDirection::Redo, None) => tf!("typing.layers.nothing_to_redo_tooltip", binding = binding),
                };
                let enabled = kind.is_some() && !blocked && !mask_editing;
                let disabled_tooltip = if mask_editing {
                    t!("typing.layers.undo_mask_edit_tooltip").to_string()
                } else if kind.is_some() {
                    t!("typing.layers.undo_busy_tooltip").to_string()
                } else {
                    tooltip.clone()
                };
                let response = ui.add_enabled(enabled, egui::Button::new(text)).on_hover_text(tooltip).on_disabled_hover_text(disabled_tooltip);
                if response.clicked() {
                    clicked = Some(direction);
                }
            }
        });
        if let Some(direction) = clicked {
            self.undo_layer_edit(direction);
        }
    }
}
