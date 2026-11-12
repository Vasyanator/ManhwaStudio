/*
File: tab/move_layer.rs

Purpose:
The ONE layer-move primitive of the typing tab. A "move session"
(`TypingLayerMoveSession`, defined in `tab.rs`) represents a single translate-a-layer
gesture, whatever drives it (pointer drag or arrow-key nudge) and whatever it moves
(text/image overlay or raster layer). Every side effect of a move — page clamp,
whole-pixel snap, on-screen visibility limit, mask-clip invalidation, centering-frame
rebinding, dirty marking, the DEFERRED persist and the gesture's ONE undo step (`tab/undo.rs`)
— happens here and nowhere else.

Main responsibilities:
- open / drive / end a move session (`begin_layer_move`, `drive_pointer_layer_move`,
  `add_keyboard_layer_move_step`, `settle_layer_move`);
- own the ONE nudge entry point for both layer kinds (`nudge_selected_layer`, called by the
  tab's input dispatch for the `typing.layer.nudge_*` commands), guards included;
- run the once-per-frame settle driver (`drive_layer_move_settle`), called from
  `TypingTabState::draw` AFTER `canvas.draw`;
- map the session's target onto the two geometry stores (overlay runtime vs cached
  raster projection) through `layer_move_base` / `write_layer_move_geometry`.

Key functions:
- apply_layer_move()  — the single apply path: snap-once, write base+delta, invalidate, limit
- layer_move_settles() — the pure settle decision (unit-tested)
- snap_move_base_on_first_displacement() — the pure once-only snap rule (unit-tested)

Notes:
The delta is ALWAYS applied to the session BASE, never incrementally to the live geometry
(a per-point mesh clamp applied incrementally squashes a mesh permanently at a page edge).
A layer bound to a transformation layer moves in that layer's flat space instead
(`TypingLayerMoveBase::Surface`; the write and the settle are `transform_layer/mod.rs` helpers:
`write_surface_move_geometry`, `settle_surface_layer_move` through `set_layer_placement`).
The pure math lives in `mesh_geometry.rs`; this file only decides WHEN and to WHAT it applies.
`use super::*;` pulls in the parent module's types and imports; methods are `pub(super)` so
`tab.rs` and the sibling `tab/` submodules can drive them.

Contract details (one primitive, two input sources, two layer kinds):
- Nothing else may move a layer: rotation, deform-handle, brush and vector-warp drags are NOT moves
  and keep their own drag states and settle blocks. At most one session is open.
- The base is the layer's geometry snapshotted at gesture start (the deform grid when the layer has
  one — both kinds render from the mesh when present — else the affine centre). A pointer frame
  RECOMPUTES the total delta from the press position, a key press ADDS its step; meshes move RIGIDLY
  (`translate_rigid`). That makes the gesture idempotent: a held arrow at the page bound cannot
  squash a mesh, and a move out to the bound and back returns the exact original geometry. A layer
  may hang off the page (`clamp_page_point` at ±0.9 page) and is clipped there.
- The whole-pixel snap of the base runs on the FIRST real displacement, not on the press: a click
  that never moves changes no geometry and does not mark the project edited (`has_changes` gates the
  settle).
- End of a gesture: a `Touch` session ends by its drag's end (`touch_layers.rs` settles on `Released`,
  drops and restores on `Cancelled`, settles as a lift when a frame reports no drag;
  `layer_move_settles` never settles it). A `Keyboard` session settles on the first frame where no key
  bound to a nudge command is held (`input::nudge_keys_held`, from the registry's current bindings;
  level-triggered, so OS key-repeat gaps do not split one hold, and egui's focus-loss clearing of
  `keys_down` ends a session left open by an alt-tab). A `Pointer` session settles when the button
  that started its gesture (`layer_gesture_button`, recorded from the gesture's binding) is up.
  `wants_repaint()` includes `move_session.is_some()`, or the release frame might never be drawn.
- Exactly ONE settle site per frame: `drive_layer_move_settle(ctx, registry)` from `TypingTabState::draw`
  after `canvas.draw`, before `drive_placement_save_debounce`. Settling elsewhere only at the
  interruptions that would drop the write: `clear_selection`, `select_raster`, `remove_overlay`,
  `remove_raster`, and — load-bearing — `flush_text_layers`, which settles FIRST (before
  `sync_overlay_state_into_doc` and before the doc flush), because `StudioApp`'s page operations and
  save-to-project call it DIRECTLY and a raster move lives only in this tab's projection until it
  settles (a page op would reload over it, a save would merge without it). `flush_text_layers_if_dirty`
  keeps its own settle, since it decides via `has_pending_placement_save` before calling the flush.
  `has_pending_text_edits` counts an open session with changes (`has_unsettled_layer_move`), because
  `draw` stops the moment the tab is left. The in-session flush points (selection / page change / idle
  debounce) must NOT settle (the pointer or arrow may still be down). DISCARD
  (`discard_pending_placement_save`) DROPS the session.
- Per frame the primitive invalidates the moved layer's mask clip (overlay: geometry-changed mark;
  raster: `clipped_image = None`, no doc round trip) and re-runs the overlay visibility limit. On settle
  an overlay re-binds its centering frame, flushes a stale texture, pushes its settled geometry into
  the doc synchronously (`commit_overlay_geometry`) and marks the deferred save; a raster dispatches
  exactly one `persist_raster_transform_deferred` / `persist_raster_deform_deferred` (through
  `persist_raster_geometry_recorded`). Either records ONE `Geometry` undo step. No move writes
  `layers.json` on the GUI thread.
- `RasterPersistDispatch`: the settle retires the gesture, so it may not read an unscheduled write as
  success. Both checks are load-bearing: `route_to_doc`'s result (`false` = no document, page not
  resident, node gone) and the enqueue's result (`enqueue_page_save` returns `Ok(())` even for a page
  the doc does not hold). `NotEnqueued` carries `RasterPersistFailure`: `NotWired` (no layers dir / no
  document / poisoned lock / rejected) is logged and NOT retried (it would loop); `WriteFailed` (the
  enqueue's sync `flush_page` fallback failed — locked file, antivirus hold, momentary permission
  error) joins `raster_save_retry_pages`, is surfaced (`typing.status.raster_geometry_save_failed`,
  parked in `pending_status_error`, published by the next `drive_layer_move_settle`, which has a
  `Context`) and retried by `retry_failed_raster_page_saves` at FLUSH POINTS only, never per frame. A
  queue that can never drain (the tab is no longer wired to a chapter) is dropped loudly.
- Nudge guards: keyboard focus needs none (the router never matches a chord while a text field has
  focus, nor fires a command while a popup is open). A text overlay in VECTOR transform mode (moving it
  would invalidate the normalized warp points) and a raster in perspective mode are not nudged; each
  kind mirrors its mouse rule, which is why a text overlay in RASTER transform mode is still nudged. The
  router consumes the key either way.
- A layer NEVER changes page by being dragged: dragging past a page boundary clamps within its page.
- Bookkeeping: `sync_from_doc` remaps a raster session by uid across a reproject, the per-page bounds
  checks drop a session whose layer is gone, and the raster interaction treats an open session as an
  active gesture (it neither loses the topmost-by-Z gate nor reads as a click on empty canvas).
- A reprojection RE-APPLIES an open session (`reapply_layer_move_after_reproject`, last step of
  `sync_from_doc`): gesture geometry reaches the doc only on settle, so a rebuild restores the
  pre-gesture state, which a keyboard session would never self-heal and the settle would persist.
  Re-applying `base + delta` is idempotent; the visibility limit is not re-run there (no `PageView` at
  a doc sync), the next interaction frame covers it.
- Known boundary behaviour of `translate_rigid` (shared with the centering reconciliation, whose
  one-step convergence proof depends on it): ZERO translation on an axis where the mesh's control-point
  box is already wider than the allowed span (2.8 page sides). Reading a raster's stored `DeformRec` as
  a move base NORMALIZES its points into that band (every mesh made here already satisfies it,
  `TypingOverlayDeformMesh::new` being the only constructor), and the first move of a mesh authored
  elsewhere persists that normalization. Under strict pixel movement the snap runs AFTER the page clamp,
  so a layer driven into the bound rests on the grid except exactly at the (fractional) bound.
*/

use super::*;

impl TypingTextOverlayLayer {
    /// Opens a move session for `target` on `page_idx`, snapshotting the layer's geometry as the
    /// session base. `pointer_start_scene` is the press position for a `Pointer` session and `None`
    /// for a `Keyboard` one.
    ///
    /// A `Keyboard` session already open on the SAME target/page is left untouched (so OS key repeat
    /// keeps accumulating into one gesture); any other open session is settled first, so its write is
    /// never dropped. Returns `false` when the target does not resolve to a layer on that page, in
    /// which case no session is opened.
    #[must_use]
    pub(super) fn begin_layer_move(
        &mut self,
        target: TypingLayerMoveTarget,
        page_idx: usize,
        source: TypingLayerMoveSource,
        pointer_start_scene: Option<Pos2>,
        view: PageView,
    ) -> bool {
        if let Some(open) = self.move_session.as_ref() {
            if open.source == TypingLayerMoveSource::Keyboard
                && source == TypingLayerMoveSource::Keyboard
                && open.target == target
                && open.page_idx == page_idx
            {
                return true;
            }
            self.settle_layer_move();
        }
        let anchor_page_px = pointer_start_scene.map(|scene| view.page_px_from_scene(scene));
        let Some(base) = self.layer_move_base(target, page_idx, view, anchor_page_px) else {
            return false;
        };
        // An overlay's undo `before` is its runtime placement now (it may hold a deferred edit the
        // doc has not seen yet); a raster's is read from the doc at the settle write.
        let undo_before = match target {
            TypingLayerMoveTarget::Overlay(overlay_idx) => self.overlay_undo_geometry(overlay_idx),
            TypingLayerMoveTarget::Raster(_) => None,
        };
        self.move_session = Some(TypingLayerMoveSession {
            target,
            page_idx,
            source,
            base,
            page_size_px: view.page_size_px(),
            pointer_start_scene,
            delta_page_px: [0.0, 0.0],
            snap_applied: false,
            strict_pixel_movement: false,
            has_changes: false,
            undo_before,
        });
        true
    }

    /// Whether an open move session drives `target` on `page_idx`. Call sites use it to hand a drag
    /// frame to the session instead of their own drag state.
    #[must_use]
    pub(super) fn layer_move_session_targets(
        &self,
        target: TypingLayerMoveTarget,
        page_idx: usize,
    ) -> bool {
        self.move_session
            .as_ref()
            .is_some_and(|session| session.target == target && session.page_idx == page_idx)
    }

    /// Pointer frame step: recomputes the TOTAL delta from the press position and applies it.
    ///
    /// Recomputing (rather than integrating the per-frame pointer delta) is what makes the gesture
    /// idempotent: a pointer held still re-applies the same delta and changes nothing, and a drag into
    /// the page bound and back returns the layer to its exact original geometry. No-op unless a
    /// session with a press position drives `target` on `page_idx`.
    pub(super) fn drive_pointer_layer_move(
        &mut self,
        target: TypingLayerMoveTarget,
        page_idx: usize,
        pointer: Pos2,
        view: PageView,
        strict_pixel_movement: bool,
    ) {
        let Some(session) = self.move_session.as_mut() else {
            return;
        };
        if session.target != target || session.page_idx != page_idx {
            return;
        }
        let Some(start) = session.pointer_start_scene else {
            return;
        };
        let zoom = view.zoom.max(f32::EPSILON);
        let raw_delta_page_px = [
            (pointer.x - start.x) / zoom,
            (pointer.y - start.y) / zoom,
        ];
        session.delta_page_px = quantize_drag_page_delta(raw_delta_page_px, strict_pixel_movement);
        self.apply_layer_move(view, strict_pixel_movement);
    }

    /// Keyboard step: ADDS `step_page_px` to the session's total delta and applies it. No-op without
    /// an open session.
    pub(super) fn add_keyboard_layer_move_step(
        &mut self,
        step_page_px: [f32; 2],
        view: PageView,
        strict_pixel_movement: bool,
    ) {
        let Some(session) = self.move_session.as_mut() else {
            return;
        };
        session.delta_page_px[0] += step_page_px[0];
        session.delta_page_px[1] += step_page_px[1];
        self.apply_layer_move(view, strict_pixel_movement);
    }

    /// The ONE place a move is applied. Snaps the base on the FIRST real displacement, writes
    /// `base + delta` into the target, invalidates the layer's mask clip when the geometry actually
    /// changed, and (overlays only) re-runs the on-screen visibility limit.
    ///
    /// The visibility limit mutates the LIVE geometry, not the base — which is safe precisely because
    /// the next frame re-applies `base + delta` and re-runs the limit; the pair is idempotent.
    /// Requesting a repaint is left to the callers.
    fn apply_layer_move(&mut self, view: PageView, strict_pixel_movement: bool) {
        let Some(mut session) = self.move_session.take() else {
            return;
        };
        let page_size = session.page_size_px;
        // Remember the policy: a re-apply after a doc reprojection has no per-frame policy snapshot.
        session.strict_pixel_movement = strict_pixel_movement;
        if snap_move_base_on_first_displacement(
            &mut session.base,
            session.snap_applied,
            session.delta_page_px,
            strict_pixel_movement,
            page_size,
        ) {
            session.snap_applied = true;
        }
        if self.write_layer_move_geometry(
            session.target,
            session.page_idx,
            &session.base,
            session.delta_page_px,
            page_size,
            strict_pixel_movement,
        ) {
            session.has_changes = true;
            self.invalidate_layer_move_clip(session.target, session.page_idx);
        }
        // Overlays additionally obey the "keep part of the layer on screen" limit (not a layer moving
        // on its transformation layer: its placement is the binding, which the limit would break).
        // Its result is load-bearing: when it pulled the layer back, the geometry changed and must
        // be persisted.
        if let TypingLayerMoveTarget::Overlay(overlay_idx) = session.target
            && !matches!(session.base, TypingLayerMoveBase::Surface { .. })
            && self.enforce_overlay_visibility_limit(overlay_idx, view, strict_pixel_movement)
        {
            session.has_changes = true;
            self.mark_overlay_geometry_changed(overlay_idx, true);
        }
        self.move_session = Some(session);
    }

    /// Reads the session base out of the target's geometry store: the deform grid when the layer has
    /// one (both kinds RENDER from the mesh when present), else the affine center. `None` when the
    /// target does not resolve to a layer on `page_idx`.
    ///
    /// NORMALIZATION, deliberate: a RASTER's stored `DeformRec` is decoded through
    /// `TypingOverlayDeformMesh::from_deform_rec`, which clamps every control point into the page's
    /// overlay bounds (±0.9 of a side) — the invariant every mesh in this tab already satisfies,
    /// since `TypingOverlayDeformMesh::new` is the only constructor. Because a move now WRITES the
    /// mesh back (that is what makes a deformed raster move visibly at all), a stored mesh whose
    /// points sat outside those bounds is normalized by the first move and persisted that way. Only
    /// a mesh authored outside this tab can be in that state; keeping the layer's two meshes on one
    /// invariant is preferred over carrying an unclamped variant through the whole move path.
    ///
    /// A layer bound to an ACTIVE transformation layer moves in its flat space instead
    /// (`TypingLayerMoveBase::Surface`, anchored at `anchor_page_px` or, for a keyboard session, the
    /// layer centre).
    fn layer_move_base(
        &self,
        target: TypingLayerMoveTarget,
        page_idx: usize,
        view: PageView,
        anchor_page_px: Option<[f32; 2]>,
    ) -> Option<TypingLayerMoveBase> {
        let surface_base = |binding: Option<&ms_models::layer_model::manifest::SurfaceBindingRec>, centre: [f32; 2]| {
            binding
                .filter(|binding| self.transform_layers.mapping(page_idx, &binding.surface_uid).is_some())
                .map(|binding| TypingLayerMoveBase::Surface { binding: binding.clone(), anchor_page_px: anchor_page_px.unwrap_or(centre) })
        };
        match target {
            TypingLayerMoveTarget::Overlay(overlay_idx) => {
                let overlay = self.overlays.get(overlay_idx)?;
                if overlay.page_idx != page_idx {
                    return None;
                }
                if let Some(base) = surface_base(overlay.surface_binding.as_ref(), overlay.center_page_px) {
                    return Some(base);
                }
                Some(match overlay.deform_mesh.as_ref() {
                    Some(mesh) => TypingLayerMoveBase::Mesh {
                        mesh: mesh.clone(),
                        center: overlay.center_page_px,
                    },
                    None => TypingLayerMoveBase::Center(overlay.center_page_px),
                })
            }
            TypingLayerMoveTarget::Raster(raster_idx) => {
                let layer = self.raster_layers_by_page.get(&page_idx)?.get(raster_idx)?;
                let center = [layer.transform.cx, layer.transform.cy];
                if let Some(base) = surface_base(layer.surface_binding.as_ref(), center) {
                    return Some(base);
                }
                Some(match layer.deform.as_ref() {
                    Some(rec) => TypingLayerMoveBase::Mesh {
                        mesh: TypingOverlayDeformMesh::from_deform_rec(rec, view.page_size_px())?,
                        center,
                    },
                    None => TypingLayerMoveBase::Center(center),
                })
            }
        }
    }

    /// Writes `base + delta` into the target's geometry store. Returns whether anything actually
    /// changed (an unchanged write must not mark the project edited).
    fn write_layer_move_geometry(
        &mut self,
        target: TypingLayerMoveTarget,
        page_idx: usize,
        base: &TypingLayerMoveBase,
        delta_page_px: [f32; 2],
        page_size: [usize; 2],
        strict_pixel_movement: bool,
    ) -> bool {
        if let TypingLayerMoveBase::Surface { binding, anchor_page_px } = base {
            return self.write_surface_move_geometry(target, page_idx, binding, *anchor_page_px, delta_page_px, page_size);
        }
        match target {
            TypingLayerMoveTarget::Overlay(overlay_idx) => {
                let Some(overlay) = self.overlays.get_mut(overlay_idx) else {
                    return false;
                };
                let previous_center = overlay.center_page_px;
                let previous_mesh = overlay.deform_mesh.clone();
                match base {
                    // Written above, before this match.
                    TypingLayerMoveBase::Surface { .. } => return false,
                    TypingLayerMoveBase::Mesh { mesh, .. } => {
                        let (moved, _applied) = moved_mesh_from_base(mesh, delta_page_px, page_size, strict_pixel_movement);
                        overlay.deform_mesh = Some(moved);
                        // The runtime center mirrors the mesh centroid; the paired base center is a
                        // raster concern and is not consulted here.
                        sync_overlay_center_from_deform_mesh(overlay, page_size);
                    }
                    TypingLayerMoveBase::Center(center) => {
                        overlay.center_page_px =
                            moved_center_from_base(*center, delta_page_px, page_size, strict_pixel_movement);
                    }
                }
                overlay.center_page_px != previous_center || overlay.deform_mesh != previous_mesh
            }
            TypingLayerMoveTarget::Raster(raster_idx) => {
                let Some(layer) = self
                    .raster_layers_by_page
                    .get_mut(&page_idx)
                    .and_then(|layers| layers.get_mut(raster_idx))
                else {
                    return false;
                };
                let previous_center = [layer.transform.cx, layer.transform.cy];
                // `DeformRec` is not `PartialEq`, so compare the control points (the only part a
                // move can change) rather than the whole record.
                let previous_points = layer
                    .deform
                    .as_ref()
                    .map(|rec| rec.points_px.clone())
                    .unwrap_or_default();
                match base {
                    // Written above, before this match.
                    TypingLayerMoveBase::Surface { .. } => return false,
                    TypingLayerMoveBase::Mesh { mesh, center } => {
                        let (moved, applied) = moved_mesh_from_base(mesh, delta_page_px, page_size, strict_pixel_movement);
                        layer.deform = Some(ms_models::layer_model::manifest::DeformRec {
                            cols: moved.cols,
                            rows: moved.rows,
                            points_px: moved.points_px.clone(),
                        });
                        // A deformed raster RENDERS from its mesh but is hit-tested and rotated about
                        // `transform.cx/cy`, so the affine center follows the mesh by the same applied
                        // delta — from the BASE center, so repeated frames cannot accumulate.
                        layer.transform.cx = center[0] + applied[0];
                        layer.transform.cy = center[1] + applied[1];
                    }
                    TypingLayerMoveBase::Center(center) => {
                        let moved = moved_center_from_base(*center, delta_page_px, page_size, strict_pixel_movement);
                        layer.transform.cx = moved[0];
                        layer.transform.cy = moved[1];
                    }
                }
                [layer.transform.cx, layer.transform.cy] != previous_center
                    || layer
                        .deform
                        .as_ref()
                        .is_some_and(|rec| rec.points_px != previous_points)
            }
        }
    }

    /// Drops the layer's cached mask clip so it is recomputed against the layer's NEW position.
    ///
    /// The clip depends on where the layer sits (mesh UVs sample the page mask), and neither store
    /// self-heals: the overlay's texture is only re-uploaded when marked stale, and the raster's
    /// `clipped_image` is otherwise only rebuilt by a full doc round-trip. Both recompute one frame
    /// later (`upload_pending_textures` / `prepare_raster_mask_clips`), matching the existing text
    /// behaviour, and both no-op when the layer has mask clipping off.
    fn invalidate_layer_move_clip(&mut self, target: TypingLayerMoveTarget, page_idx: usize) {
        match target {
            TypingLayerMoveTarget::Overlay(overlay_idx) => {
                self.mark_overlay_geometry_changed(overlay_idx, true);
            }
            TypingLayerMoveTarget::Raster(raster_idx) => {
                if let Some(layer) = self
                    .raster_layers_by_page
                    .get_mut(&page_idx)
                    .and_then(|layers| layers.get_mut(raster_idx))
                    && (layer.mask_clip_enabled || transform_layer::warp_active(layer.surface_binding.as_ref()))
                {
                    layer.clip_stale = true;
                }
            }
        }
    }

    /// Ends the gesture: exactly one texture flush, one DEFERRED persist and ONE undo step per
    /// gesture (`tab/undo.rs`). An overlay's settled geometry is pushed into the doc synchronously
    /// (`commit_overlay_geometry`: brief lock, no I/O) before the step is recorded; its disk write
    /// stays deferred. A raster's goes through the deferred raster persist as before.
    ///
    /// Does nothing at all when the session produced no geometry change, so a bare click leaves no
    /// trace and never marks the project edited. Consumes the session either way.
    pub(super) fn settle_layer_move(&mut self) {
        let Some(session) = self.move_session.take() else {
            return;
        };
        if !session.has_changes {
            return;
        }
        ms_log::trace_log!(
            cat::INPUT,
            "layer_move_settle target={:?} page={} source={:?} delta=({:.1},{:.1})",
            session.target,
            session.page_idx,
            session.source,
            session.delta_page_px[0],
            session.delta_page_px[1]
        );
        // A layer moved on its transformation layer settles in flat space (the doc may rebind or
        // unbind it), with the same one step and one persist.
        if matches!(session.base, TypingLayerMoveBase::Surface { .. }) {
            self.settle_surface_layer_move(session.page_idx, session.target, session.undo_before);
            return;
        }
        match session.target {
            TypingLayerMoveTarget::Overlay(overlay_idx) => {
                // An explicit layer move makes the centering frame FOLLOW the layer; re-bind it
                // before the next reconciliation can yank the layer back.
                self.sync_centering_frame_to_layer(overlay_idx, session.page_size_px);
                self.flush_overlay_texture_if_stale(overlay_idx);
                if let Some(before) = session.undo_before {
                    self.commit_overlay_geometry(overlay_idx, before);
                }
                // EDIT (layer move): deferred, like every other placement edit.
                self.mark_placement_save_dirty();
            }
            TypingLayerMoveTarget::Raster(raster_idx) => {
                let Some(layer) = self
                    .raster_layers_by_page
                    .get(&session.page_idx)
                    .and_then(|layers| layers.get(raster_idx))
                else {
                    return;
                };
                let (uid, transform, deform) =
                    (layer.uid.clone(), layer.transform, layer.deform.clone());
                // ONE deferred write for the whole gesture (never a synchronous manifest rewrite on
                // the GUI thread, and never one per key press).
                let write = match session.base {
                    TypingLayerMoveBase::Mesh { .. } => undo::RasterGeometryWrite::Deform(deform),
                    // Settled above (never reaches here); a transform-only write keeps the binding.
                    TypingLayerMoveBase::Center(_) | TypingLayerMoveBase::Surface { .. } => undo::RasterGeometryWrite::Transform,
                };
                let dispatch = self.persist_raster_geometry_recorded(session.page_idx, &uid, transform, write);
                // The session is already consumed, so an unscheduled write has no owner left here.
                // The persist itself already logged the cause AND, for a possibly-transient write
                // failure, queued the page for a retry at the next flush point; this line ties that
                // to the gesture that produced it. A `NotWired` cause is deliberately not retried —
                // every later attempt reproduces it, which would be a per-frame loop.
                if let RasterPersistDispatch::NotEnqueued(failure) = dispatch {
                    ms_log::runtime_log::log_warn(format!(
                        "[typing] a raster layer MOVE was not persisted.\n\
                         Page: {}\nLayer uid: {uid}\nGesture: {:?} move of {:.1},{:.1} page px\n\
                         Class: {failure:?}\n\
                         The layer stays where the user put it on screen; see the preceding line for \
                         the cause and whether a retry was queued.",
                        session.page_idx,
                        session.source,
                        session.delta_page_px[0],
                        session.delta_page_px[1],
                    ));
                }
            }
        }
    }

    /// Re-applies an OPEN move session's `base + delta` after `sync_from_doc` rebuilt the geometry it
    /// was mutating.
    ///
    /// A gesture's geometry only reaches the shared document on settle, so a reprojection mid-gesture
    /// (a PS-tab edit bumps the doc version) overwrites the live layer with its pre-gesture state. A
    /// POINTER session self-heals only on the next frame the pointer actually moves; a KEYBOARD
    /// session never does — the delta would simply be lost, and the settle would then persist the
    /// reverted geometry. Re-applying from the base is exactly idempotent, so it costs nothing when
    /// the reprojection did not disturb the layer.
    ///
    /// The on-screen visibility limit is NOT re-run here (there is no `PageView` at a doc sync); it
    /// runs on the next interaction frame, where the per-page pass covers every layer anyway.
    pub(super) fn reapply_layer_move_after_reproject(&mut self, page_idx: usize) {
        let Some(mut session) = self.move_session.take() else {
            return;
        };
        if session.page_idx != page_idx {
            self.move_session = Some(session);
            return;
        }
        let page_size = session.page_size_px;
        if self.write_layer_move_geometry(
            session.target,
            session.page_idx,
            &session.base,
            session.delta_page_px,
            page_size,
            session.strict_pixel_movement,
        ) {
            session.has_changes = true;
            self.invalidate_layer_move_clip(session.target, session.page_idx);
        }
        self.move_session = Some(session);
    }

    /// Whether an open move gesture has changed geometry that nothing has written yet.
    ///
    /// Load-bearing for tab-leave / app-exit: `settle_layer_move` is the ONLY place a move marks the
    /// text layer dirty or hands raster geometry to the document, and it is normally driven from
    /// `TypingTabState::draw` — which stops being called the moment the user leaves the tab. Without
    /// this, an in-flight gesture is invisible to `has_pending_text_edits` and the edit is lost
    /// silently.
    #[must_use]
    pub(super) fn has_unsettled_layer_move(&self) -> bool {
        self.move_session
            .as_ref()
            .is_some_and(|session| session.has_changes)
    }

    /// DROPS an open move session without settling it — the DISCARD path only.
    ///
    /// Discard deletes the staging dir and shuts the saver down, so a settle here would re-dispatch
    /// exactly the write the user threw away (and, for a raster, re-create the deleted dir through
    /// the saver's sync fallback).
    pub(super) fn discard_layer_move(&mut self) {
        self.move_session = None;
    }

    /// The nudge commands (`typing.layer.nudge_*`, default arrows / Shift+arrows) for the selected
    /// layer of `view.page_idx` — text overlay OR raster, whichever is selected (the two selections
    /// are mutually exclusive). `step_page_px` is this frame's summed step
    /// (`input::nudge_step_px`: 1 px plain, 5 px fast per command).
    ///
    /// The nudge feeds the SAME move session the pointer drag uses, so a hold produces one gesture:
    /// the delta accumulates against a fixed base (a mesh can never be squashed by repeated
    /// application at a page edge), the mask clip is invalidated live, the visibility limit runs, and
    /// exactly ONE deferred write is dispatched when the last nudge key is released — not one per
    /// key press.
    ///
    /// Keyboard focus needs no guard here: the router never matches a key chord while a text field
    /// has focus, nor fires a command while a popup is open. The remaining guards:
    /// - a text overlay in VECTOR transform mode (moving its center would invalidate the normalized
    ///   warp points, which is exactly why the pointer move is skipped there too);
    /// - a raster in perspective transform mode (there the mouse only edits corner handles);
    /// - a target whose geometry cannot be snapshotted (nothing would move).
    ///
    /// A text overlay in RASTER transform mode is deliberately still movable, because the mouse can
    /// whole-mesh-move it there as well: each kind's nudge rule matches that kind's mouse rule.
    /// Returns whether the layer moved (a repaint is wanted).
    pub(super) fn nudge_selected_layer(
        &mut self,
        step_page_px: [f32; 2],
        view: PageView,
        strict_pixel_movement: bool,
    ) -> bool {
        let page_idx = view.page_idx;
        // Resolve the target. The two selections are mutually exclusive, so this cannot double-fire;
        // both are pinned to the page that OWNS them (`view` is that page).
        let target = if let Some(overlay_idx) = self.selected_overlay_idx {
            if self
                .overlays
                .get(overlay_idx)
                .is_none_or(|overlay| overlay.page_idx != page_idx)
            {
                return false;
            }
            TypingLayerMoveTarget::Overlay(overlay_idx)
        } else if let Some(raster_idx) = self.selected_raster_idx {
            if self.selected_raster_page != Some(page_idx)
                || !self
                    .raster_layers_by_page
                    .get(&page_idx)
                    .is_some_and(|layers| raster_idx < layers.len())
            {
                return false;
            }
            TypingLayerMoveTarget::Raster(raster_idx)
        } else {
            return false;
        };

        // Transform modes.
        match target {
            TypingLayerMoveTarget::Overlay(overlay_idx) => {
                if self.transform_mode_overlay_idx == Some(overlay_idx)
                    && self.transform_mode_kind == TypingTransformModeKind::Vector
                {
                    return false;
                }
            }
            TypingLayerMoveTarget::Raster(raster_idx) => {
                if self.transform_mode_raster_idx == Some(raster_idx) {
                    return false;
                }
            }
        }

        // Re-opens nothing when a keyboard session for this target is already running (OS key repeat
        // keeps ONE gesture), and settles a pointer session first if one is somehow open. `false`
        // means the layer's geometry could not be snapshotted (e.g. a raster carrying a malformed
        // `DeformRec`): report it rather than nudging nothing silently.
        if !self.begin_layer_move(
            target,
            page_idx,
            TypingLayerMoveSource::Keyboard,
            None,
            view,
        ) {
            ms_log::runtime_log::log_warn(format!(
                "[typing] a layer nudge could not start a move.\n\
                 Page: {page_idx}\nTarget: {target:?}\n\
                 Cause: the layer's geometry could not be snapshotted as a move base."
            ));
            return false;
        }
        self.add_keyboard_layer_move_step(step_page_px, view, strict_pixel_movement);
        // The session settles on the first frame with no nudge key HELD, so frames must keep coming
        // (`wants_repaint` also covers the gap between key repeats).
        true
    }

    /// Once-per-frame settle driver. MUST be called from `TypingTabState::draw` AFTER `canvas.draw`
    /// (immediately before `drive_placement_save_debounce`): the move itself is applied inside
    /// `canvas.draw`'s callees, so an earlier tick would observe the release only on the NEXT frame —
    /// delaying every move write by a frame and stranding it entirely when the release frame is the
    /// last one drawn.
    ///
    /// A `Pointer` session ends with the pointer button that started its gesture
    /// (`layer_gesture_button`), a `Keyboard` one with the last held key bound to a nudge command
    /// (`input::nudge_keys_held`, read from this frame's `input`).
    pub(super) fn drive_layer_move_settle(&mut self, ctx: &egui::Context, input: &InputFrame) {
        // Publish a status message parked by a settle that had no `egui::Context` (one driven from a
        // flush point). Done here because this is the one per-frame settle driver that has one.
        if let Some(message) = self.pending_status_error.take() {
            self.set_create_error(ctx, message);
        }
        // The coalesced wheel-rotation gesture settles by idle time (`tab/undo.rs`).
        self.drive_geometry_stream_settle(ctx);
        // The transformation-layer editor drag settles on its button's release (`tab/transform_layer/`).
        self.drive_transform_layer_drag_settle(ctx);
        let Some(source) = self.move_session.as_ref().map(|session| session.source) else {
            return;
        };
        // "Held" is level-triggered (the router's matcher state, unaffected by its consumption of
        // the key events) and the router resets it on focus loss — so an alt-tab mid-hold settles
        // the session instead of leaving it open forever.
        let gesture_down = self.layer_gesture_button_down(ctx);
        let nudge_key_down = input::nudge_keys_held(input);
        if layer_move_settles(source, gesture_down, nudge_key_down) {
            self.settle_layer_move();
        }
    }
}

/// Runs the ONE-SHOT whole-pixel snap of a move session's `base`, and reports whether it ran.
///
/// The snap is bound to the first real DISPLACEMENT, not to the press: a click that never moves the
/// pointer must leave the layer — and the project's dirty state — untouched. It therefore does
/// nothing while `delta_page_px` is zero, and nothing once `snap_applied` records that it already
/// ran, so a gesture snaps its base exactly once no matter how many frames it spans.
///
/// With `strict_pixel_movement` off the snap is the identity, but the once-only bookkeeping is the
/// same, so the caller's state machine does not branch on the setting.
#[must_use]
pub(super) fn snap_move_base_on_first_displacement(
    base: &mut TypingLayerMoveBase,
    snap_applied: bool,
    delta_page_px: [f32; 2],
    strict_pixel_movement: bool,
    page_size: [usize; 2],
) -> bool {
    if snap_applied || (delta_page_px[0] == 0.0 && delta_page_px[1] == 0.0) {
        return false;
    }
    *base = match &*base {
        // Flat-space moves are not pixel-snapped: page pixels do not align with the warped grid.
        TypingLayerMoveBase::Surface { .. } => return true,
        TypingLayerMoveBase::Center(center) => TypingLayerMoveBase::Center(
            snapped_move_center_base(*center, strict_pixel_movement, page_size),
        ),
        TypingLayerMoveBase::Mesh { mesh, center } => {
            let centroid_before = deform_mesh_centroid_px(mesh);
            let snapped = snapped_move_mesh_base(mesh, strict_pixel_movement, page_size);
            // Shift the paired affine center by the same rigid delta the mesh took, so the two stay
            // locked together (raster hit quad / rotation center).
            let centroid_after = deform_mesh_centroid_px(&snapped);
            TypingLayerMoveBase::Mesh {
                mesh: snapped,
                center: [
                    center[0] + centroid_after[0] - centroid_before[0],
                    center[1] + centroid_after[1] - centroid_before[1],
                ],
            }
        }
    };
    true
}

/// Pure settle decision for one move session.
///
/// A `Pointer` gesture ends when its pointer button (`gesture_button_down`) is up; a `Keyboard`
/// gesture ends on the first frame with no nudge key HELD (`nudge_key_down`, level-triggered, so OS
/// key-repeat gaps do not split one hold into many gestures). Each source ignores the other's signal. A `Touch` gesture never settles here: the
/// finger drag's own end settles or cancels it (`touch_layers.rs`).
#[must_use]
pub(super) fn layer_move_settles(
    source: TypingLayerMoveSource,
    gesture_button_down: bool,
    nudge_key_down: bool,
) -> bool {
    match source {
        TypingLayerMoveSource::Pointer => !gesture_button_down,
        TypingLayerMoveSource::Keyboard => !nudge_key_down,
        TypingLayerMoveSource::Touch => false,
    }
}
