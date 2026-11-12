/*
File: tab/selection_rasters.rs

Purpose:
Selection state and raster-layer canvas interaction for the typing tab: clearing
and switching the single active selection (text overlay vs raster), the edit-panel
selection payload, overlay/raster removal, text-layer DUPLICATION, wheel/keyboard
transform shortcuts (rotate, scale), raster deform-mesh seeding, geometry
persistence routing, and the raster select/rotate/perspective canvas interaction
with its context menu.

NOT here — a whole-layer MOVE, by pointer or by arrow keys, for either layer kind:
that is the shared move session in `tab/move_layer.rs`. `interact_page_rasters`
delegates its move drag to it and only keeps the non-move gestures, and the arrow
nudge has ONE merged entry point there. Every layer write from this file is
ENQUEUED on the shared doc's background saver (`persist_raster_transform_deferred`,
`persist_raster_deform_deferred`, `persist_current_page_rasters`, and the raster
delete's `enqueue_page_save_dropping_raster`); none writes `layers.json` on the GUI
thread while a saver is enabled. Every layer edit here is also recorded as ONE step of the
chapter's shared undo history through the helpers of `tab/undo.rs` (raster geometry through
`persist_raster_geometry_recorded`).

Notes:
Extracted verbatim from `tab.rs`. Methods are `pub(super)` so `tab.rs` and sibling
submodules of `tab` can use them. `use super::*;` pulls in the parent module's
types and imports. Struct/enum definitions and the rest of the big
`impl TypingTextOverlayLayer` block remain in `tab.rs`; these methods reach the
private items that stay there as descendants of module `tab`.

Contracts:
- The raster selection is `selected_raster_idx` PLUS `selected_raster_page`, set together in
  `select_raster` and cleared together everywhere: the same bare index exists on every page, so the
  once-per-frame selection commands (`tab/input.rs`) act on the page `selected_layer_page` names and the
  per-page interaction pass guards on `selected_raster_page == Some(page_idx)`. One selection at a time
  across the two kinds (`selected_raster_idx` vs `selected_overlay_idx`), funnelled through
  `select_raster`, which also SETTLES an open move session.
- Every raster geometry write is DEFERRED off the GUI thread: wheel rotation, keyboard scale, the
  image-panel transform fields and a settled move go through `persist_raster_transform_deferred`; a
  settled move of a DEFORMED raster, perspective-mode entry / reset and the corner-handle drag end
  through `persist_raster_deform_deferred`. Both route the geometry to the doc live, then
  `doc.enqueue_page_save` inline, so the saver and its later barriers cover the edit.
- Rasters have no vector rotation: their wheel rotation (`rotate_selected_raster_by_wheel`) always
  rotates `transform.rotation`, ignoring `RotationCtrlWheelMode`; text-overlay wheel rotation consults it.
  Scale is the `typing.layer.scale_*` commands (`scale_selected_layer`).
- A selected raster opens the SAME right-side edit panel image overlays use (scale + rotation + effects,
  no text params): `selected_item_for_edit` builds an `Image`-kind `TypingSelectedOverlayForEdit` with a
  `TypingEditTarget::Raster { page, uid }`, and `queue_selected_overlay_edit_request` routes
  `ImageTransform` / `ImageEffects` to `apply_raster_transform_edit` / `apply_raster_effects_edit`.
- Raster context menu (RMB): `raster_context_menu` returns `RasterMenuActions`, folded per frame and
  applied after the pass by `apply_raster_menu_actions`. The SELECTED raster's response is created
  every frame unconditionally (id `("typing_raster", page, sel)`), so its menu stays open when the
  cursor leaves the layer and closes only on a click outside; non-selected rasters use a topmost
  hit-test (`topmost_raster_target`, which SKIPS the selected idx to avoid a duplicate egui Id), so a
  first right-click both selects and opens the menu. When an overlay claimed the pointer
  (`primary_pointer_targets_overlay_this_frame`) the selected raster's response + menu are still
  created but its click/drag handling is skipped. Items: «Войти в режим трансформации» (perspective
  DEFORM mode: `ensure_raster_deform_mesh` seeds an identity grid from the affine transform when absent
  and never resamples a stored mesh; `transform_mode_raster_idx` gates the drag of its 4 corner handles
  via the shared `apply_perspective_corner_drag`), «Выйти» / «Сбросить трансформацию»
  (`doc.set_deform(None)`); «Включить/Выключить обрезание маской» (raster mask clip, DEFAULT OFF,
  `NodeBody::Raster.mask_clip` <-> `LayerRec.mask_clip`; `set_raster_mask_clip` bumps generation so
  `create_upload::prepare_raster_mask_clips` re-clips); «Отключить / Включить искривление» for a raster
  bound to a transformation layer (`transform_layer::toggle_layer_warp`; «Войти в режим трансформации»
  is disabled while it warps); «Порядок» ▲▼ (`move_raster_in_unified_z`); «Удалить слой»
  (`remove_raster` -> `doc.remove_node` + `enqueue_page_save_dropping_raster`, enqueued eagerly; its
  `removed_uids` survive saver coalescing, so the raster does not resurrect on disk).
- Unified click hit-test (text vs raster): the raster interaction runs after the overlay pass and egui
  awards a click to the later-registered widget, so before it the topmost overlay and topmost raster
  UNDER THE POINTER (only items the composite plan keeps) are resolved by band Z
  (`topmost_overlay_at` / `topmost_raster_target` + `raster_band_z`) and
  `unified_topmost_pointer_target` picks the winner (overlay wins ties). Overlay wins: the raster pass
  is gated out and the overlay is selected directly on a primary click. Raster wins (text below a
  raster): the raster takes it.
- DESELECT has ONE decision (`empty_click_deselects` + `deselect_by_empty_click`): triggered by
  `CanvasHooks::on_page_click` (a `canvas.page.click` that reached the page row) and by a select click
  that landed on a layer widget's rect but on no part of the layer (overlay and raster passes). Gates:
  mask / layout editor / eyedropper / a layer claimed the pointer / a popup was open. A finger tap
  deselects through `touch_layers.rs`.
- TEXT-LAYER DUPLICATION IS A CREATE, NOT A CLONE (`duplicate_overlay`; menu and `typing.layer.duplicate`,
  default Ctrl/Cmd+D). Text overlays only (image overlays and rasters -> `None`). The copy is APPENDED,
  goes through the single insertion point `insert_runtime_overlay`, and mints a FRESH uid and
  `file_name` (a shared uid would reconcile two runtimes onto one doc node and collide the
  `(page, uid)` tables; a shared `file_name` would share one `_layout.png`). Pixels / render data are
  copied verbatim — no re-render, no PNG copy (the doc flush writes the copy's own uid-keyed PNG since
  its node is `pixels_dirty`); only the `CustomRasterLines` `_layout.png` sibling is copied. Geometry is
  offset `DUPLICATE_OVERLAY_OFFSET_PAGE_PX` DOWN through the clamped move math, a deform mesh translated
  by the same delta (absolute page px). The copy takes the selection and its band Z goes DIRECTLY ABOVE
  its source (`doc_layers::place_node_directly_above_in_unified_z`, after a whole-page save enqueued
  through `persist_current_page_rasters`); the saver runs the page's jobs FIFO with the band order
  after the raster and text parts. The save is STRUCTURAL and eager (`dispatch_structural_placement_save`).
- `resize_selected_overlay_width` (the on-canvas width-guide drag): edits `text_params.width_px` and
  re-renders through the SAME `dispatch_vector_rerender` tail as Ctrl+wheel rotation (latest-wins
  re-render + render_data write-back + placement save), so canvas and edit panel stay in sync.
*/

use super::*;

/// Downward offset, in PAGE px, applied to a duplicated text layer so the copy is immediately
/// visible instead of sitting exactly behind its source.
///
/// Mirrors the canvas' `DUPLICATE_BUBBLE_OFFSET_PX` in intent, but NOT in unit: that constant is
/// screen px (a bubble anchor is placed in scene space), while a text layer's center lives in page
/// px, so this offset is zoom-independent. 40 page px is about one line of typical lettering, which
/// reads as "just below the original" without throwing the copy across the page.
pub(super) const DUPLICATE_OVERLAY_OFFSET_PAGE_PX: f32 = 40.0;

/// Why a click on empty canvas may NOT deselect, from state the layer does not own. One gate set
/// for every trigger of the deselect (`empty_click_deselects`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct TypingEmptyClickGates {
    /// The clipping-mask tab owns the canvas clicks.
    pub(super) mask_panel_open: bool,
    /// The layout editor owns the canvas and its selection.
    pub(super) layout_editor_active: bool,
    /// The eyedropper is active or took this click.
    pub(super) eyedropper_blocks: bool,
    /// A layer (or its sticky frame) took the pointer this frame.
    pub(super) layer_claimed_pointer: bool,
    /// A popup or menu was open: the click closes it, nothing else.
    pub(super) popup_open: bool,
}

/// Whether a click on empty canvas deselects the layer selection under `gates` (the ONE decision;
/// its triggers are `CanvasHooks::on_page_click` and a select click that landed on a layer
/// widget's bounding rect but on no part of the layer).
#[must_use]
pub(super) fn empty_click_deselects(gates: TypingEmptyClickGates) -> bool {
    !(gates.mask_panel_open || gates.layout_editor_active || gates.eyedropper_blocks || gates.layer_claimed_pointer || gates.popup_open)
}

/// Raster context-menu choices of one frame, deferred so the menu closure never mutates the layer:
/// [`TypingTextOverlayLayer::raster_context_menu`] returns what one menu instance chose, the frame
/// folds every instance into one value with [`RasterMenuActions::absorb`], and
/// [`TypingTextOverlayLayer::apply_raster_menu_actions`] applies it after the interaction pass.
/// Each field is an independent optional action; the `usize` values are raster indices on the page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct RasterMenuActions {
    /// Enter perspective transform mode on this raster (seeding its deform mesh).
    pub(super) enter_transform: Option<usize>,
    /// Leave transform mode.
    pub(super) exit_transform: bool,
    /// Clear this raster's deform mesh and leave transform mode.
    pub(super) reset_transform: Option<usize>,
    /// Flip this raster's mask clip.
    pub(super) toggle_mask_clip: Option<usize>,
    /// Move this raster one step in the unified z order (`true` = up).
    pub(super) move_z: Option<(usize, bool)>,
    /// Delete this raster.
    pub(super) delete: Option<usize>,
    /// Flip the warp of this raster's transformation-layer binding («Отключить / Включить искривление»).
    pub(super) toggle_warp: Option<usize>,
}

impl RasterMenuActions {
    /// Folds a later menu instance's choices into `self`: every action `later` chose replaces the
    /// earlier value, an action it did not choose leaves the earlier value in place.
    pub(super) fn absorb(&mut self, later: Self) {
        if later.enter_transform.is_some() {
            self.enter_transform = later.enter_transform;
        }
        if later.exit_transform {
            self.exit_transform = true;
        }
        if later.reset_transform.is_some() {
            self.reset_transform = later.reset_transform;
        }
        if later.toggle_mask_clip.is_some() {
            self.toggle_mask_clip = later.toggle_mask_clip;
        }
        if later.move_z.is_some() {
            self.move_z = later.move_z;
        }
        if later.delete.is_some() {
            self.delete = later.delete;
        }
        if later.toggle_warp.is_some() {
            self.toggle_warp = later.toggle_warp;
        }
    }
}

impl TypingTextOverlayLayer {
    /// Deselects after an empty-canvas click (`empty_click_deselects` decided it). When the
    /// selected overlay lives on the clicked page (`view`), the click-away is its focus loss: its
    /// on-screen visibility clamp and whole-pixel snap run first and the placement is marked dirty
    /// (the selection change flushes it this frame). Raster selection, transform modes and the
    /// selected transformation layer end too.
    pub(super) fn deselect_by_empty_click(&mut self, view: Option<PageView>, strict_pixel_movement: bool) {
        self.transform_layers.select(None);
        if let (Some(view), Some(idx)) = (view, self.selected_overlay_idx)
            && self.overlays.get(idx).is_some_and(|overlay| overlay.page_idx == view.page_idx)
            && self.enforce_overlay_visibility_limit(idx, view, strict_pixel_movement)
        {
            if let Some(overlay) = self.overlays.get_mut(idx) {
                snap_overlay_center_to_pixels_if_enabled(overlay, strict_pixel_movement, view.page_size_px());
            }
            self.mark_overlay_geometry_changed(idx, false);
            // EDIT (clamp on click-away): deferred; the deselect below is the focus loss that flushes it.
            self.mark_placement_save_dirty();
        }
        self.clear_selection();
    }

    pub(super) fn clear_selection(&mut self) {
        // A move gesture interrupted by a selection change must still land its write, so settle it
        // (a no-op when nothing moved) before the selection state is torn down.
        self.settle_layer_move();
        if ms_log::trace::trace_enabled()
            && (self.selected_overlay_idx.is_some() || self.selected_raster_idx.is_some())
        {
            ms_log::trace_log!(
                cat::TYPING,
                "clear_selection overlay_idx={:?} raster_idx={:?}",
                self.selected_overlay_idx,
                self.selected_raster_idx
            );
        }
        // An overlay drag cut short here keeps its runtime geometry, so it is still one undo step.
        self.settle_overlay_drag_undo();
        self.selected_overlay_idx = None;
        self.transform_mode_overlay_idx = None;
        self.drag_state = None;
        self.drag_has_changes = false;
        self.width_resize_drag = None;
        self.shape_variant_preview = None;
        self.selected_raster_idx = None;
        self.selected_raster_page = None;
        self.transform_mode_raster_idx = None;
        self.raster_drag_state = None;
        self.raster_drag_has_changes = false;
    }

    /// Selects the raster at `raster_idx` on `page_idx`, clearing any overlay selection (one selection
    /// at a time across the two layer kinds). Selecting a DIFFERENT raster exits raster transform mode.
    /// `selected_raster_page` is set alongside `selected_raster_idx` so per-page shortcut handlers can
    /// tell which page the selection lives on.
    pub(super) fn select_raster(&mut self, page_idx: usize, raster_idx: usize) {
        // A selection change is a focus loss for whatever was being moved: settle first so the
        // gesture's write is never dropped (a no-op when nothing moved, and when no session is open).
        self.settle_layer_move();
        if self.selected_raster_idx != Some(raster_idx) || self.selected_raster_page != Some(page_idx)
        {
            ms_log::trace_log!(
                cat::TYPING,
                "select_raster page_idx={} raster_idx={}",
                page_idx,
                raster_idx
            );
        }
        if self.transform_mode_raster_idx != Some(raster_idx) {
            self.transform_mode_raster_idx = None;
        }
        self.selected_raster_idx = Some(raster_idx);
        self.selected_raster_page = Some(page_idx);
        // An overlay drag cut short here keeps its runtime geometry, so it is still one undo step.
        self.settle_overlay_drag_undo();
        self.selected_overlay_idx = None;
        self.transform_mode_overlay_idx = None;
        self.drag_state = None;
        self.drag_has_changes = false;
        self.width_resize_drag = None;
        self.shape_variant_preview = None;
    }

    /// Whether a raster layer is selected (its Ctrl+wheel rotation shadows the canvas zoom).
    pub(super) fn has_selected_raster(&self) -> bool {
        self.selected_raster_idx.is_some()
    }

    pub(super) fn has_selected_overlay(&self) -> bool {
        self.selected_overlay_idx
            .and_then(|idx| self.overlays.get(idx))
            .is_some()
    }

    pub(super) fn selected_overlay_for_edit(&self) -> Option<TypingSelectedOverlayForEdit> {
        let overlay_idx = self.selected_overlay_idx?;
        let overlay = self.overlays.get(overlay_idx)?;
        let width_px_hint = overlay_render_data_width_hint(
            overlay.render_data_json.as_ref(),
            (overlay.size_px[0] as f32 * overlay.user_scale.max(0.01))
                .round()
                .max(1.0) as u32,
        );
        Some(TypingSelectedOverlayForEdit {
            overlay_idx,
            overlay_kind: overlay.kind,
            render_data_json: overlay.render_data_json.clone(),
            width_px_hint,
            user_scale: overlay.user_scale,
            rotation_deg: overlay.angle_deg,
            target: TypingEditTarget::Overlay(overlay_idx),
            has_centering_centers: overlay.has_centering_centers(),
        })
    }

    /// The edit-panel payload for the current selection: a text/image overlay, or — when a raster is
    /// selected — the raster, shown with the same image UI (scale + rotation + effects, no text).
    pub(super) fn selected_item_for_edit(&self, page_idx: usize) -> Option<TypingSelectedOverlayForEdit> {
        if self.selected_overlay_idx.is_some() {
            return self.selected_overlay_for_edit();
        }
        let raster_idx = self.selected_raster_idx?;
        let raster = self.raster_layers_by_page.get(&page_idx)?.get(raster_idx)?;
        Some(TypingSelectedOverlayForEdit {
            overlay_idx: 0, // unused for a raster target
            overlay_kind: TypingOverlayKind::Image,
            render_data_json: Some(serde_json::json!({ "effects": raster.effects.clone() })),
            width_px_hint: raster.image.size[0] as u32,
            user_scale: raster.transform.scale,
            rotation_deg: raster.transform.rotation.to_degrees(),
            target: TypingEditTarget::Raster {
                page_idx,
                uid: raster.uid.clone(),
            },
            // A raster is not a text layer: it has no renderer-measured centers at all.
            has_centering_centers: false,
        })
    }

    /// Flushes a deferred text-layer save when the SELECTION changes — the primary focus-loss point.
    ///
    /// Observes BOTH selection axes: the text/image overlay (`selected_overlay_idx`) and the raster
    /// (`selected_raster_page` + `selected_raster_idx`). Watching the overlay axis alone missed the
    /// overlay→raster switch, which is a focus loss for the overlay just as much as deselecting it.
    /// The raster index is meaningless without its page (the same index exists on every page), so the
    /// two are tracked as one pair, matching how the selection itself is stored.
    ///
    /// A change is only flushed when SOMETHING was previously selected: on the first selection of a
    /// session there is no prior focus to lose, and any edit pending from elsewhere is still covered by
    /// the idle debounce.
    pub(super) fn flush_edit_save_on_selection_change(&mut self) {
        let raster = self.selected_raster_page.zip(self.selected_raster_idx);
        if self.last_selected_overlay_idx == self.selected_overlay_idx
            && self.last_selected_raster == raster
        {
            return;
        }
        let had_selection =
            self.last_selected_overlay_idx.is_some() || self.last_selected_raster.is_some();
        self.last_selected_overlay_idx = self.selected_overlay_idx;
        self.last_selected_raster = raster;
        if had_selection {
            self.flush_placement_save_if_dirty(TypingSaveFlushReason::SelectionChange);
        }
    }

    /// Deletes overlay `overlay_idx`: its runtime ([`Self::remove_overlay_runtime`]), its doc node
    /// (TEXT overlays), recorded as ONE undo step with the node as it was, then the eager structural
    /// save.
    pub(super) fn remove_overlay(&mut self, overlay_idx: usize) {
        if overlay_idx >= self.overlays.len() {
            return;
        }
        // Settle any open move gesture BEFORE the index fixups: settling consumes the session, so
        // no stale index can survive the removal, and a move of a DIFFERENT layer still lands.
        self.settle_layer_move();
        // Capture the doc-node identity (TEXT overlays only) before removing the runtime, so the
        // matching node can be dropped from the shared doc afterward.
        let doc_node = self
            .overlays
            .get(overlay_idx)
            .filter(|o| o.kind == TypingOverlayKind::Text)
            .map(|o| (o.page_idx, o.uid.clone()));
        // Drop the matching node from the shared doc (the source of truth) WHILE the runtime still
        // exists: the funnel's geometry reconcile pushes the runtime's not-yet-saved placement (e.g. a
        // visibility-limit clamp) into the node first, so the snapshot — and the undo step that
        // re-adds it — carries exactly what the user last saw. The runtime index stays valid across
        // the route: a re-projection never reorders or drops runtimes (it may only append).
        let mut removed = None;
        if let Some((page_idx, uid)) = doc_node.as_ref() {
            self.route_to_doc(*page_idx, |doc| {
                removed = doc.node_snapshot(*page_idx, uid);
                doc.remove_node(*page_idx, uid);
            });
        }
        self.remove_overlay_runtime(overlay_idx);
        if let (Some((page_idx, _)), Some(node)) = (doc_node, removed) {
            self.record_layer_edit(ms_models::layer_model::history::LayerEditOp::node_lifecycle(
                page_idx,
                node,
                ms_models::layer_model::history::LifecycleDir::Removed,
            ));
        }
        // STRUCTURAL — stays EAGER, deliberately NOT deferred. A deletion's durability must not depend
        // on a later flush point being reached: `write_page_text_payload` keeps an emptied page
        // present-but-empty precisely so a deletion survives reload, and a lost deferral would let the
        // overlay resurrect from the stale on-disk set. The save persists the whole live state, so it
        // settles any deferred edit on this overlay too — but only once actually dispatched.
        self.dispatch_structural_placement_save("overlay delete");
    }

    /// Removes overlay `overlay_idx`'s RUNTIME only — the overlay vector entry and every index-keyed
    /// side state (upload queue, selection, transform mode, drags, auto-typing, vector-transform
    /// state) — leaving the doc untouched. Used by [`Self::remove_overlay`] and by an undo / redo
    /// step that removed the layer's doc node (a re-projection never drops runtimes).
    pub(super) fn remove_overlay_runtime(&mut self, overlay_idx: usize) {
        if overlay_idx >= self.overlays.len() {
            return;
        }
        if ms_log::trace::trace_enabled()
            && let Some(o) = self.overlays.get(overlay_idx)
        {
            ms_log::trace_log!(
                cat::TYPING,
                "remove_overlay idx={} uid={} kind={:?} page={}",
                overlay_idx,
                o.uid,
                o.kind,
                o.page_idx
            );
        }
        let removed = self.overlays.remove(overlay_idx);
        // Its «Векторный» product, texture and running job go with it.
        self.transform_layers.vector.forget(&removed.uid);
        self.shape_variant_preview = None;

        self.pending_upload_indices = self
            .pending_upload_indices
            .iter()
            .filter_map(|&idx| {
                if idx == overlay_idx {
                    None
                } else if idx > overlay_idx {
                    Some(idx - 1)
                } else {
                    Some(idx)
                }
            })
            .collect();
        self.pending_upload_set = self.pending_upload_indices.iter().copied().collect();

        // Detect (before shifting) whether the overlay under the active transform is the one being
        // removed, so its transient vector-transform state can be torn down fully rather than reindexed.
        let removed_was_transform_overlay = self.transform_mode_overlay_idx == Some(overlay_idx);
        shift_index_after_remove(&mut self.selected_overlay_idx, overlay_idx);
        shift_index_after_remove(&mut self.transform_mode_overlay_idx, overlay_idx);
        shift_index_after_remove(&mut self.last_selected_overlay_idx, overlay_idx);
        if let Some(mut drag_state) = self.drag_state.take() {
            if drag_state.overlay_idx == overlay_idx {
                self.drag_state = None;
            } else {
                if drag_state.overlay_idx > overlay_idx {
                    drag_state.overlay_idx -= 1;
                }
                self.drag_state = Some(drag_state);
            }
        }
        if let Some(mut auto_job) = self.auto_typing_job.take() {
            if auto_job.overlay_idx == overlay_idx {
                self.auto_typing_job = None;
            } else {
                if auto_job.overlay_idx > overlay_idx {
                    auto_job.overlay_idx -= 1;
                }
                self.auto_typing_job = Some(auto_job);
            }
        }
        // Keep the transient vector-transform state consistent with the shifted overlay indices. When the
        // removed overlay was the active transform target, tear the whole preview down (resets the mode
        // kind to Raster and bumps the base-render token); otherwise just reindex so a deleted lower-index
        // overlay can't leave the drag/base pointing at the wrong overlay.
        if removed_was_transform_overlay {
            self.exit_vector_transform_mode();
        } else {
            if let Some(mut drag) = self.vector_transform_drag.take() {
                if drag.overlay_idx == overlay_idx {
                    self.vector_transform_drag = None;
                } else {
                    if drag.overlay_idx > overlay_idx {
                        drag.overlay_idx -= 1;
                    }
                    self.vector_transform_drag = Some(drag);
                }
            }
            if let Some(mut base) = self.vector_transform_base.take() {
                if base.overlay_idx == overlay_idx {
                    self.vector_transform_base = None;
                } else {
                    if base.overlay_idx > overlay_idx {
                        base.overlay_idx -= 1;
                    }
                    self.vector_transform_base = Some(base);
                }
            }
        }
        self.drag_has_changes = false;
    }

    /// Duplicates the TEXT overlay at `overlay_idx` and returns the copy's index in `self.overlays`.
    ///
    /// The copy is APPENDED (the overlay vector is append-only — every index-keyed side table and the
    /// per-index egui id depend on that), offset [`DUPLICATE_OVERLAY_OFFSET_PAGE_PX`] DOWN the page and
    /// clamped to the page bounds, placed DIRECTLY ABOVE the source in the page's unified band-Z order,
    /// and SELECTED in place of the source.
    ///
    /// Copied verbatim: rendered pixels + `size_px`, `render_data_json`, `user_scale`, `angle_deg`,
    /// `mask_clip_enabled`, the text-group axis `layer_idx`, the page, the centering-assist centers, and
    /// the deform mesh — translated by the SAME offset, since its control points are absolute page px and
    /// an untranslated mesh would warp the copy onto the original's position. Minted FRESH: the `uid`
    /// (a v4 UUID, so the doc node, its rendered PNG and every uid-keyed table are the copy's own) and
    /// the `file_name` runtime handle derived from it. NOT carried over: the centering-assist frame, the
    /// GPU texture (the copy is queued for its own upload) and `original_file_name` (a pre-effects image
    /// base, meaningless for text).
    ///
    /// For a `TextLayoutMode::CustomRasterLines` layer the source's `{stem}_layout.png` sibling — the
    /// SOLE store of its drawn lines — is copied next to the new handle; a copy failure is logged and the
    /// duplicate proceeds with an empty layout rather than aborting.
    ///
    /// Side effects on the state the source owned, beyond the selection move: an open move session is
    /// SETTLED first (so a gesture interrupted by the duplicate still lands its write), and when the
    /// source was the active transform target the vector-transform preview is TORN DOWN
    /// (`exit_vector_transform_mode`) — `insert_runtime_overlay` clears only `transform_mode_overlay_idx`,
    /// which would leave `vector_transform_base`/`_drag` pointing at a layer that is no longer selected.
    ///
    /// Returns `None` when `overlay_idx` is out of range, does not name a TEXT overlay (image overlays
    /// and raster layers are not duplicated here), or names a layer whose rendered pixels are missing or
    /// inconsistent with `size_px` — that last case is LOGGED, because a copy without well-formed pixels
    /// would get no doc node and could never persist. No `None` path creates, moves or deletes a layer;
    /// the last two do run the settle above and may memoize the page size, so `None` means "no
    /// duplicate", not "nothing happened at all".
    ///
    /// Persistence is STRUCTURAL and EAGER, exactly like [`Self::remove_overlay`]: the Z placement
    /// flushes the page to the staging manifest first (see
    /// [`Self::place_node_directly_above_in_unified_z`], including the pinning side effect it documents),
    /// and the live state is dispatched through `dispatch_structural_placement_save` instead of being
    /// deferred to a later flush point.
    pub(super) fn duplicate_overlay(&mut self, overlay_idx: usize) -> Option<usize> {
        // TEXT only. An image overlay is a placed PNG whose file lifecycle this path does not own, and a
        // raster layer is not an overlay at all.
        let page_idx = self
            .overlays
            .get(overlay_idx)
            .filter(|overlay| overlay.kind == TypingOverlayKind::Text)
            .map(|overlay| overlay.page_idx)?;
        // A duplicate taken mid-gesture must land the pending write first: settling consumes the move
        // session, so the copy is taken from geometry that is already final and the source's own move
        // is not lost.
        self.settle_layer_move();
        // Resolved before the source is borrowed: `page_size_px` takes `&mut self` (it memoizes).
        let page_size = self.page_size_px(page_idx);
        let source = self.overlays.get(overlay_idx)?;
        // Refuse a source whose pixels are not well-formed: `insert_runtime_overlay` builds the doc Text
        // node ONLY for a consistent image, so the copy would otherwise be a runtime-only orphan with no
        // node, no Z and no persistence — a layer that vanishes on the next reload. The settle above has
        // already run by now; that is a write the source owed anyway, not part of the duplication.
        if source.size_px[0] == 0
            || source.size_px[1] == 0
            || source.source_rgba.len() != source.size_px[0] * source.size_px[1] * 4
        {
            ms_log::runtime_log::log_warn(format!(
                "[typing] duplicate layer: the source layer has no usable rendered pixels \
                 (size={:?}, rgba bytes={}), so nothing was duplicated.",
                source.size_px,
                source.source_rgba.len()
            ));
            return None;
        }

        let uid = uuid::Uuid::new_v4().to_string();
        // The duplicate goes through the CREATE path (`insert_runtime_overlay`), so it takes the create
        // path's in-session handle shape; the doc still owns the persisted PNG name, keyed on the uid.
        let file_name = created_overlay_file_name(page_idx, &uid);
        // Offset DOWN through the shared move math, so the copy obeys the same page bounds a dragged
        // layer does. A mesh translates RIGIDLY and reports the delta the clamp actually allowed; the
        // affine center is shifted by that SAME delta so center and mesh stay in step (the runtime center
        // mirrors the mesh centroid). No pixel snap: this is not a user gesture.
        let offset = [0.0, DUPLICATE_OVERLAY_OFFSET_PAGE_PX];
        let (deform_mesh, applied_offset) = match source.deform_mesh.as_ref() {
            Some(mesh) => {
                let (moved, applied) = moved_mesh_from_base(mesh, offset, page_size, false);
                (Some(moved), applied)
            }
            None => (None, offset),
        };
        let source_uid = source.uid.clone();
        let source_file_name = source.file_name.clone();
        let layout_mode = overlay_text_layout_mode(source.render_data_json.as_ref());
        let decoded = TypingOverlayDecoded {
            uid: uid.clone(),
            kind: source.kind,
            page_idx,
            center_page_px: moved_center_from_base(
                source.center_page_px,
                applied_offset,
                page_size,
                false,
            ),
            mask_clip_enabled: source.mask_clip_enabled,
            layer_idx: source.layer_idx,
            user_scale: source.user_scale,
            angle_deg: source.angle_deg,
            deform_mesh,
            file_name: file_name.clone(),
            // A text overlay has no pre-effects image base; carrying the source's would make two
            // runtimes name one file.
            original_file_name: None,
            render_data_json: source.render_data_json.clone(),
            size_px: source.size_px,
            rgba: source.source_rgba.clone(),
            // Warnings belong to the RENDER that produced the pixels; nothing was rendered here.
            warnings: Vec::new(),
            extra: source.extra.clone(),
        };

        // `CustomRasterLines` keeps its drawn lines ONLY in the `_layout.png` sibling of the overlay's
        // runtime handle; every other layout re-derives from `render_data_json`.
        if layout_mode == TextLayoutMode::CustomRasterLines {
            self.copy_drawn_lines_layout_image(&source_file_name, &file_name);
        }
        // The copy takes the selection, so a transform preview that belonged to the SOURCE must be torn
        // down rather than left pointing at a layer that is no longer selected (mirrors `remove_overlay`).
        if self.transform_mode_overlay_idx == Some(overlay_idx) {
            self.exit_vector_transform_mode();
        }

        // ONE insertion point: it builds the doc Text node, keeps the load-bearing push-then-`add_node`
        // ordering, queues the texture upload and selects the copy.
        self.insert_runtime_overlay(decoded);
        // `insert_runtime_overlay` appends and `sync_from_doc` never reorders or drops runtimes, so the
        // copy is the last entry carrying this uid. Resolved by uid rather than assumed, because the
        // index is this function's return value.
        let Some(new_idx) = self.overlays.iter().rposition(|overlay| overlay.uid == uid) else {
            ms_log::runtime_log::log_warn(
                "[typing] duplicate layer: the inserted copy could not be found in the overlay list",
            );
            return None;
        };

        // ONE selection at a time across the two layer kinds: the copy takes it, so the raster-side
        // selection fields are cleared with it (`clear_selection`'s invariant). `insert_runtime_overlay`
        // already cleared `transform_mode_overlay_idx` and `drag_state`.
        self.selected_overlay_idx = Some(new_idx);
        self.drag_has_changes = false;
        self.selected_raster_idx = None;
        self.selected_raster_page = None;
        self.transform_mode_raster_idx = None;

        self.place_node_directly_above_in_unified_z(page_idx, &source_uid, &uid);
        // ONE undo step for the copy, recorded at its final Z (the placement above is part of it).
        self.record_node_added(page_idx, &uid);

        ms_log::trace_log!(
            cat::TYPING,
            "duplicate_overlay src_idx={} new_idx={} uid={} page={}",
            overlay_idx,
            new_idx,
            uid,
            page_idx
        );
        // STRUCTURAL — stays EAGER, deliberately NOT deferred, for the same reason as `remove_overlay`:
        // a new layer's durability must not depend on a later flush point being reached.
        self.dispatch_structural_placement_save("overlay duplicate");
        Some(new_idx)
    }

    /// Copies the `CustomRasterLines` `{stem}_layout.png` sibling of `source_file_name`'s handle to
    /// `target_file_name`'s, so a duplicated layer owns its own copy of the ONLY store of its drawn
    /// lines.
    ///
    /// Reads from the staging dir first, then the committed fallback, and always writes into the staging
    /// dir. A missing source is NOT an error (the user has drawn no line yet; the renderer creates a
    /// blank layout on demand). A failed copy is LOGGED with both paths and the cause, and the caller
    /// continues — losing the drawn lines of one copy must not abort the duplication.
    fn copy_drawn_lines_layout_image(&self, source_file_name: &str, target_file_name: &str) {
        let Some(save_dir) = self.text_images_save_dir.as_ref() else {
            return;
        };
        let source_name = layout_image_file_name_for_overlay(source_file_name);
        let Some(source_path) = [Some(save_dir), self.text_images_fallback_dir.as_ref()]
            .into_iter()
            .flatten()
            .map(|dir| dir.join(&source_name))
            .find(|path| path.is_file())
        else {
            return;
        };
        let target_path = save_dir.join(layout_image_file_name_for_overlay(target_file_name));
        if let Err(err) = fs::copy(&source_path, &target_path) {
            ms_log::runtime_log::log_warn(format!(
                "[typing] duplicate layer: could not copy the drawn-lines layout image.\nFrom: {}\nTo: {}\nError: {err}",
                source_path.display(),
                target_path.display()
            ));
        }
    }

    /// Removes a raster layer from the current page: drops the doc node (the source of truth), removes
    /// the cached projection, fixes `selected_raster_idx` / `transform_mode_raster_idx` / drag state,
    /// frees its texture, and persists. Mirrors `remove_overlay`.
    pub(super) fn remove_raster(&mut self, page_idx: usize, raster_idx: usize) {
        let Some(uid) = self
            .raster_layers_by_page
            .get(&page_idx)
            .and_then(|v| v.get(raster_idx))
            .map(|l| l.uid.clone())
        else {
            return;
        };
        // Settle any open move gesture BEFORE the index fixups: settling consumes the session, so no
        // stale index can survive the removal, and a move of a DIFFERENT layer still lands its write.
        self.settle_layer_move();
        ms_log::trace_log!(
            cat::TYPING,
            "remove_raster page={} raster_idx={} uid={}",
            page_idx,
            raster_idx,
            uid
        );
        // Drop the node from the shared doc (its texture goes with the cached layer below), keeping a
        // full snapshot for the ONE undo step of the delete.
        let mut removed = None;
        self.route_to_doc(page_idx, |doc| {
            removed = doc.node_snapshot(page_idx, &uid);
            doc.remove_node(page_idx, &uid);
        });
        if let Some(node) = removed {
            self.record_layer_edit(ms_models::layer_model::history::LayerEditOp::node_lifecycle(
                page_idx,
                node,
                ms_models::layer_model::history::LifecycleDir::Removed,
            ));
        }
        // Remove the cached projection (its `texture` handle is freed on drop).
        if let Some(layers) = self.raster_layers_by_page.get_mut(&page_idx)
            && raster_idx < layers.len()
        {
            layers.remove(raster_idx);
        }
        self.raster_texture_generations
            .retain(|(p, u), _| !(*p == page_idx && *u == uid));
        // Fix the selection / transform-mode / drag indices (shift down past the removed one). The
        // selection/transform indices are positions into THIS page's list, so only shift them when the
        // selection belongs to `page_idx`; shifting against another page's removal would corrupt them.
        // Keep `selected_raster_page` in lock-step: a shift that empties the index clears the page too.
        if self.selected_raster_page == Some(page_idx) {
            shift_index_after_remove(&mut self.selected_raster_idx, raster_idx);
            shift_index_after_remove(&mut self.transform_mode_raster_idx, raster_idx);
            if self.selected_raster_idx.is_none() {
                self.selected_raster_page = None;
            }
        }
        if let Some(mut state) = self.raster_drag_state.take() {
            if state.page_idx == page_idx && state.raster_idx == raster_idx {
                self.raster_drag_state = None;
                self.raster_drag_has_changes = false;
            } else {
                if state.page_idx == page_idx && state.raster_idx > raster_idx {
                    state.raster_idx -= 1;
                }
                self.raster_drag_state = Some(state);
            }
        }
        // Persist: enqueue a whole-page save that explicitly DROPS the removed raster from the manifest
        // (otherwise `save_page_rasters` would preserve it as another tab's, and it would resurrect on
        // disk). Without a background saver this falls back to the synchronous flush.
        if let Some(primary) = self.layers_primary_dir.clone() {
            let fallback = self.layers_fallback_dir.clone();
            if let Some(doc) = self.layer_doc.clone()
                && let Ok(mut guard) = doc.lock()
                && let Err(err) = guard.enqueue_page_save_dropping_raster(
                    page_idx,
                    &primary,
                    fallback.as_deref(),
                    &uid,
                )
            {
                ms_log::runtime_log::log_warn(format!("[typing] persist raster delete: {err}"));
            }
        }
        // STRUCTURAL — stays EAGER (see `remove_overlay`): the deletion is ENQUEUED immediately, never
        // parked until a flush point. The job's `removed_uids` survive coalescing with later jobs for
        // the page (the saver unions them), so the drop cannot be lost; durability on disk still comes
        // only from the saver's barrier, like every other layer write. This also persists the live text
        // state, settling any deferred edit.
        self.dispatch_structural_placement_save("raster delete");
    }

    /// `typing.layer.rotate` (default Ctrl+wheel): rotates the selected layer by
    /// 2° per wheel notch (`notches`, signed and continuous: the axis
    /// sample's `delta`, so a trackpad's point deltas rotate smoothly and a mouse wheel's line
    /// events rotate by whole notches). `view` is the selected layer's
    /// page as the canvas drew it. Dispatches to the overlay or the raster rotation; returns whether
    /// anything changed. The router only delivers the axis while the selection is rotatable (no
    /// transform mode) and the pointer is on the canvas.
    pub(super) fn rotate_selected_layer_by_wheel(&mut self, ctx: &egui::Context, view: PageView, notches: f32) -> bool {
        // One wheel spin is ONE undo step: open (or extend) the coalesced gesture before the notch
        // changes anything (`tab/undo.rs`).
        self.note_wheel_geometry_change(ctx.input(|input| input.time));
        if self.selected_overlay_idx.is_some() {
            self.rotate_selected_overlay_by_wheel(ctx, view, notches)
        } else {
            self.rotate_selected_raster_by_wheel(view.page_idx, notches)
        }
    }

    /// Wheel rotation of the selected text / image overlay by ±2° per notch. Which rotation is
    /// driven is chosen by the app-wide `rotation_ctrl_wheel::rotation_ctrl_wheel_mode()` setting:
    /// `Raster` rotates the rasterized PNG placement (`angle_deg` / deform-mesh), while `Vector` adds
    /// to the render param `global_rotation_deg` and re-renders the glyph outlines sharply. Vector is
    /// only valid for an eligible text overlay (allowed layout mode, no raster deform mesh); when it is
    /// not, this quietly falls back to the raster rotation so the wheel still visibly rotates. No-op
    /// unless an overlay on `view.page_idx` is selected and not in transform mode.
    fn rotate_selected_overlay_by_wheel(&mut self, ctx: &egui::Context, view: PageView, notches: f32) -> bool {
        let page_idx = view.page_idx;
        let Some(selected_idx) = self.selected_overlay_idx else {
            return false;
        };
        let Some(delta_deg) = wheel_rotation_step_deg(notches) else {
            return false;
        };
        if self.transform_mode_overlay_idx == Some(selected_idx) {
            return false;
        }
        if self.overlays.get(selected_idx).is_none_or(|overlay| overlay.page_idx != page_idx) {
            return false;
        }
        let delta_rad = delta_deg.to_radians();

        // Snapshot the overlay's rotation inputs AND its vector eligibility in one borrow.
        let (start_angle_deg, start_mesh_scene, start_mesh_dims, had_mesh, is_text, layout_allows_vector) = {
            let overlay = &self.overlays[selected_idx];
            let geometry = overlay_scene_geometry(overlay, view);
            let is_text = overlay.kind == TypingOverlayKind::Text;
            let layout_allows_vector = vector_transform_allowed_for_layout_mode(
                overlay_text_layout_mode(overlay.render_data_json.as_ref()),
            );
            (
                overlay.angle_deg,
                geometry.mesh_scene,
                (geometry.mesh_cols, geometry.mesh_rows),
                // An OWN mesh only: a transformation-layer binding's mesh follows the angle.
                overlay.deform_mesh.is_some() && !transform_layer::warp_active(overlay.surface_binding.as_ref()),
                is_text,
                layout_allows_vector,
            )
        };

        // A vector re-render is TEXT-render based: valid only for a text overlay whose layout mode
        // composes with the post-layout warp and that has NO raster deform mesh (the mesh path is a
        // raster-only post-process on top of the PNG).
        let vector_eligible = is_text && layout_allows_vector && !had_mesh;
        use ms_config::rotation_ctrl_wheel::{self, RotationCtrlWheelMode};
        let mode = rotation_ctrl_wheel::rotation_ctrl_wheel_mode();
        // Exhaustive on the owned enum (no `_` arm): Raster always drives placement; Vector drives the
        // render param only when the overlay is eligible, otherwise it falls back to raster below.
        let use_vector = match mode {
            RotationCtrlWheelMode::Vector => vector_eligible,
            RotationCtrlWheelMode::Raster => false,
        };
        if matches!(mode, RotationCtrlWheelMode::Vector) && !vector_eligible {
            // Quiet fallback: the setting asks for a vector rotation but this overlay can't be
            // re-rendered vectorially, so Ctrl+wheel still rotates the raster placement below.
            ms_log::trace_log!(
                cat::TYPING,
                "ctrl_wheel rotate: vector mode but overlay idx={} not vector-eligible (text={} layout_ok={} mesh={}); raster fallback",
                selected_idx,
                is_text,
                layout_allows_vector,
                had_mesh
            );
        }

        // VECTOR: add the delta to the render param `global_rotation_deg` and re-render sharply. When
        // the overlay has no usable render_data/text_params (should not happen for an eligible text
        // overlay), fall through to the raster path so Ctrl+wheel still visibly rotates. (The router
        // consumed the wheel input: it never scrolls the page as well.)
        if use_vector && self.rotate_selected_overlay_global_rotation(selected_idx, delta_deg, ctx) {
            return true;
        }

        // RASTER: rotate the already-rasterized placement (EXACT prior behavior; also the fallback).
        if let Some(overlay) = self.overlays.get_mut(selected_idx) {
            if had_mesh {
                let center_scene = deform_mesh_center_scene(&start_mesh_scene);
                let rotated_scene = rotate_mesh_scene(&start_mesh_scene, center_scene, delta_rad);
                let page_size = view.page_size_px();
                let rotated_page_px = rotated_scene
                    .into_iter()
                    .map(|scene| view.page_px_from_scene(scene))
                    .collect::<Vec<_>>();
                overlay.deform_mesh = TypingOverlayDeformMesh::new(
                    start_mesh_dims.0,
                    start_mesh_dims.1,
                    rotated_page_px,
                    page_size,
                );
                sync_overlay_center_from_deform_mesh(overlay, page_size);
            } else {
                overlay.angle_deg = normalize_angle_deg(start_angle_deg + delta_deg);
            }
        }

        self.mark_overlay_geometry_changed(selected_idx, false);
        // EDIT (Ctrl+wheel raster rotation): deferred — a wheel spin marks once per notch and writes
        // once the gesture settles, instead of once per notch.
        self.mark_placement_save_dirty();
        true
    }

    /// Applies a Ctrl+wheel VECTOR rotation to a text overlay: adds `delta_deg` to its render param
    /// `global_rotation_deg`, normalized CONTINUOUSLY into the panel's `(-180, 180]` range (so
    /// repeated wheel steps keep rotating past ±180 instead of sticking at a clamp), injects it into
    /// `render_data.text_params`, and dispatches the sharp latest-wins background edit-render via the
    /// shared `dispatch_vector_rerender` (which writes the render_data back onto the overlay so the
    /// edit panel re-syncs, and requests a placement save).
    ///
    /// Returns `true` when the re-render was dispatched, `false` when the overlay has no usable
    /// `render_data` / `text_params` object so the caller can fall back to a raster rotation.
    fn rotate_selected_overlay_global_rotation(
        &mut self,
        overlay_idx: usize,
        delta_deg: f32,
        ctx: &egui::Context,
    ) -> bool {
        let Some(mut render_data) = self
            .overlays
            .get(overlay_idx)
            .and_then(|o| o.render_data_json.clone())
        else {
            return false;
        };
        let Some(text_params) = render_data
            .get_mut("text_params")
            .and_then(Value::as_object_mut)
        else {
            return false;
        };
        // Read the current global rotation the same way `codec.rs` does (absent -> 0.0), add the
        // wheel delta, and wrap continuously into (-180, 180] via `normalize_angle_deg`.
        let current = text_params
            .get("global_rotation_deg")
            .and_then(value_as_f32)
            .unwrap_or(0.0);
        let new_rotation = normalize_angle_deg(current + delta_deg);
        text_params.insert("global_rotation_deg".to_string(), json!(new_rotation));
        // Once the param is committed we own the vector path: dispatch surfaces any render error
        // itself, so we return `true` even if it reports a failure (no double raster rotation).
        self.dispatch_vector_rerender(overlay_idx, render_data, ctx);
        true
    }

    /// Sets the selected TEXT overlay's configured `width_px` (source px) to `new_width_px`, clamped to
    /// [`TEXT_OVERLAY_WIDTH_MIN_PX`, `TEXT_OVERLAY_WIDTH_MAX_PX`] (mirrors the edit-panel width slider),
    /// and dispatches the latest-wins background re-render via `dispatch_vector_rerender` (which re-wraps
    /// the text, writes the render_data back onto the overlay so the edit panel re-syncs, and requests a
    /// placement save). Used by the on-canvas width-guide drag handle.
    ///
    /// Returns `true` when the width changed and a re-render was dispatched, `false` when the overlay has
    /// no usable `render_data`/`text_params` or the width was already at the requested value.
    pub(super) fn resize_selected_overlay_width(
        &mut self,
        overlay_idx: usize,
        new_width_px: u32,
        ctx: &egui::Context,
    ) -> bool {
        let clamped = new_width_px.clamp(TEXT_OVERLAY_WIDTH_MIN_PX, TEXT_OVERLAY_WIDTH_MAX_PX);
        let Some(mut render_data) = self
            .overlays
            .get(overlay_idx)
            .and_then(|overlay| overlay.render_data_json.clone())
        else {
            return false;
        };
        let Some(text_params) = render_data
            .get_mut("text_params")
            .and_then(Value::as_object_mut)
        else {
            return false;
        };
        // Read the current width the same way `codec.rs` does (absent -> None) to skip a redundant
        // re-render once the drag pins the value at a clamp bound.
        let current = text_params
            .get("width_px")
            .and_then(value_as_f32)
            .map(|width| width.round().max(1.0) as u32);
        if current == Some(clamped) {
            return false;
        }
        text_params.insert("width_px".to_string(), json!(clamped));
        self.dispatch_vector_rerender(overlay_idx, render_data, ctx)
    }

    /// `typing.layer.scale_up` / `scale_down` / `scale_reset` (default `=` / `-` / `0`): scales the
    /// selected layer by ×1.1 / ÷1.1 or back to 1, clamped to 0.05..=20. An overlay carrying a
    /// deform mesh is not scaled (its mesh owns its geometry). Overlay edits are deferred placement
    /// writes (auto-repeat marks per press and writes once on settle); a raster's write is deferred
    /// to the doc saver. Returns whether the scale changed.
    pub(super) fn scale_selected_layer(&mut self, step: TypingScaleStep) -> bool {
        let apply = |scale: f32| match step {
            TypingScaleStep::Up => (scale * 1.1).clamp(0.05, 20.0),
            TypingScaleStep::Down => (scale / 1.1).clamp(0.05, 20.0),
            TypingScaleStep::Reset => 1.0,
        };
        if let Some(selected_idx) = self.selected_overlay_idx {
            let Some(overlay) = self.overlays.get_mut(selected_idx) else {
                return false;
            };
            // An own deform mesh is not scaled; a transformation-layer binding's mesh follows the scale.
            if overlay.deform_mesh.is_some() && !transform_layer::warp_active(overlay.surface_binding.as_ref()) {
                return false;
            }
            let before = undo::overlay_node_geometry(overlay);
            let prev_scale = overlay.user_scale;
            overlay.user_scale = apply(prev_scale);
            if (overlay.user_scale - prev_scale).abs() <= 1e-6 {
                return false;
            }
            // One press is one undo step; the doc gets the placement now, the disk write stays deferred.
            self.commit_overlay_geometry(selected_idx, before);
            self.mark_overlay_geometry_changed(selected_idx, false);
            // EDIT (`-`/`=`/`0` scale): deferred; key repeat marks per frame and writes once on settle.
            self.mark_placement_save_dirty();
            return true;
        }
        let (Some(idx), Some(page_idx)) = (self.selected_raster_idx, self.selected_raster_page) else {
            return false;
        };
        let Some(layer) = self.raster_layers_by_page.get_mut(&page_idx).and_then(|v| v.get_mut(idx)) else {
            return false;
        };
        let prev = layer.transform.scale;
        layer.transform.scale = apply(prev);
        if (layer.transform.scale - prev).abs() <= 1e-6 {
            return false;
        }
        let (uid, transform) = (layer.uid.clone(), layer.transform);
        // Nothing is retired on this write and a failure is already logged with full context
        // inside, so the dispatch outcome is informational at this call site.
        let _: RasterPersistDispatch = self.persist_raster_geometry_recorded(page_idx, &uid, transform, undo::RasterGeometryWrite::Transform);
        true
    }

    /// Wheel rotation of the selected RASTER layer by ±2° per notch (parity with the overlay
    /// rotation).
    ///
    /// Raster layers (imported rasters, rasterized text, cutouts) have NO vector rotation, so this
    /// ALWAYS applies the ordinary affine `transform.rotation` regardless of the app-wide
    /// `RotationCtrlWheelMode` — it never re-renders glyph outlines (mirrors the overlay handler's
    /// `Raster` branch). The delta is added in RADIANS with the SAME sign and WITHOUT normalization as
    /// the raster mouse drag-rotate (`apply_raster_drag` `Rotate`), so wheel and drag stay consistent.
    ///
    /// No-op unless the selected raster lives on `page_idx` and is not in perspective transform mode.
    /// The change routes through the shared doc and DEFERS the disk write off the GUI thread via
    /// `persist_raster_transform_deferred`. Returns whether it rotated.
    fn rotate_selected_raster_by_wheel(&mut self, page_idx: usize, notches: f32) -> bool {
        let Some(idx) = self.selected_raster_idx else {
            return false;
        };
        if self.selected_raster_page != Some(page_idx) || self.transform_mode_raster_idx == Some(idx) {
            return false;
        }
        let Some(delta_rad) = wheel_rotation_step_deg(notches).map(f32::to_radians) else {
            return false;
        };

        let Some(layer) = self
            .raster_layers_by_page
            .get_mut(&page_idx)
            .and_then(|v| v.get_mut(idx))
        else {
            return false;
        };

        layer.transform.rotation += delta_rad;
        let (uid, transform) = (layer.uid.clone(), layer.transform);
        ms_log::trace_log!(
            cat::TYPING,
            "ctrl_wheel rotate raster idx={} rotation_rad={}",
            idx,
            transform.rotation
        );
        // Nothing is retired on this write and a failure is already logged with full context
        // inside, so the dispatch outcome is informational at this call site.
        let _: RasterPersistDispatch =
            self.persist_raster_transform_deferred(page_idx, &uid, transform);
        true
    }

    /// Ensures the raster at `raster_idx` has a deform mesh (seeding an edit-grid identity mesh from its
    /// current affine transform when it has none), so entering perspective transform mode has handles
    /// to drag. Returns the mesh at its stored density, or `None` if the raster is absent or its stored
    /// mesh is invalid. Unlike text overlays, a raster's stored mesh is never resampled to the edit
    /// grid: the perspective mode drags only its four corners, so any density (e.g. the PS editor's
    /// 3×3) is edited as stored. Pure in-memory on the cached layer; persisted on drag-end.
    pub(super) fn ensure_raster_deform_mesh(
        &mut self,
        view: PageView,
        raster_idx: usize,
    ) -> Option<TypingOverlayDeformMesh> {
        let page_idx = view.page_idx;
        let page_size = view.page_size_px();
        let layer = self
            .raster_layers_by_page
            .get_mut(&page_idx)
            .and_then(|v| v.get_mut(raster_idx))?;
        let mesh = match &layer.deform {
            Some(rec) => TypingOverlayDeformMesh::from_deform_rec(rec, page_size)?,
            None => {
                // Seed an identity grid covering the raster's current affine quad.
                let m = default_deform_mesh_for_page(
                    [layer.transform.cx, layer.transform.cy],
                    layer.image.size,
                    layer.transform.scale,
                    layer.transform.rotation.to_degrees(),
                    page_size,
                );
                layer.deform = Some(ms_models::layer_model::manifest::DeformRec {
                    cols: m.cols,
                    rows: m.rows,
                    points_px: m.points_px.clone(),
                });
                m
            }
        };
        Some(mesh)
    }

    /// Routes a raster's affine transform to the shared doc and DEFERS the disk write to the doc's
    /// coalescing background saver (off the GUI thread) — the ONLY transform-persist path this tab
    /// has, because every producer is a rapid gesture (Ctrl+wheel rotation, keyboard scale, the
    /// rotate drag, a move settle) whose per-event synchronous manifest rewrite would block the GUI
    /// thread with file I/O (CLAUDE.md §5). The in-memory doc is updated LIVE (so the transform is
    /// visible immediately and the PS tab re-projects); only the disk persist is deferred.
    ///
    /// Like `persist_current_page_rasters` it enqueues a whole-page save: a transform-only change marks
    /// no pixels dirty, so the enqueued job re-encodes no PNGs.
    /// `enqueue_page_save` itself falls back to a synchronous `flush_page` when no saver is enabled.
    ///
    /// Returns whether the DISK write was scheduled ([`RasterPersistDispatch`]). A caller that
    /// retires state on the strength of this write (a move settle, which then forgets the gesture)
    /// must not treat `NotEnqueued` as success.
    #[must_use]
    pub(super) fn persist_raster_transform_deferred(
        &mut self,
        page_idx: usize,
        uid: &str,
        transform: ms_models::layer_model::manifest::TransformRec,
    ) -> RasterPersistDispatch {
        let Some(dir) = self.layers_primary_dir.clone() else {
            return self.report_raster_persist_not_enqueued(
                page_idx,
                uid,
                RasterPersistFailure::NotWired,
                "no layers directory is wired for this chapter",
            );
        };
        let fallback = self.layers_fallback_dir.clone();
        // Live in-memory update: bumps the doc version (PS tab re-projects) and re-projects this page.
        // Its result is LOAD-BEARING: `false` means the document did not take the change (no doc, or
        // the page is not resident / the node is gone), and `enqueue_page_save` returns `Ok(())` even
        // for a page the document does not hold — so skipping this check reports a write that would
        // save nothing as `Enqueued`.
        let uid_owned = uid.to_string();
        // Through the ONE placement entry point: a bound raster stays bound (its mesh is
        // re-materialized), a raster dropped onto a transformation layer binds, an own mesh is kept.
        if !self.route_to_doc_reporting(page_idx, |doc| place_raster_in_doc(doc, page_idx, &uid_owned, transform, RasterPlacementMesh::Keep)) {
            return self.report_raster_persist_not_enqueued(
                page_idx,
                uid,
                RasterPersistFailure::NotWired,
                "the shared layer document did not accept the change (no document wired, or the page is not resident / the node is gone)",
            );
        }
        // Defer the disk write to the doc's coalescing background saver.
        let Some(doc) = self.layer_doc.clone() else {
            return self.report_raster_persist_not_enqueued(
                page_idx,
                uid,
                RasterPersistFailure::NotWired,
                "no shared layer document is wired",
            );
        };
        let Ok(mut guard) = doc.lock() else {
            return self.report_raster_persist_not_enqueued(
                page_idx,
                uid,
                RasterPersistFailure::NotWired,
                "the shared layer document lock is poisoned",
            );
        };
        if let Err(err) = guard.enqueue_page_save(page_idx, &dir, fallback.as_deref()) {
            drop(guard);
            return self.report_raster_persist_not_enqueued(
                page_idx,
                uid,
                RasterPersistFailure::WriteFailed,
                &format!("enqueue_page_save failed: {err}"),
            );
        }
        // A successful write for this page supersedes any earlier failure queued for it.
        self.raster_save_retry_pages.remove(&page_idx);
        RasterPersistDispatch::Enqueued
    }

    /// Reports a raster geometry write that reached no disk queue: logs ONE structured warning with
    /// the full context, queues a retry when the cause may be transient, and returns
    /// [`RasterPersistDispatch::NotEnqueued`] so the caller cannot read the failure as success.
    ///
    /// `reason` is a technical, non-localized cause for the log only. `failure` decides the handling:
    /// `WriteFailed` is queued for one retry per flush point and surfaced to the user, `NotWired` is
    /// only logged (retrying reproduces it, which would loop forever).
    #[must_use]
    fn report_raster_persist_not_enqueued(
        &mut self,
        page_idx: usize,
        uid: &str,
        failure: RasterPersistFailure,
        reason: &str,
    ) -> RasterPersistDispatch {
        match failure {
            RasterPersistFailure::WriteFailed => {
                // The geometry IS in the shared document (the failure is strictly the disk enqueue),
                // so the retry only has to re-enqueue this page.
                self.raster_save_retry_pages.insert(page_idx);
                ms_log::runtime_log::log_error(format!(
                    "[typing] raster geometry write FAILED.\n\
                     Page: {page_idx}\nLayer uid: {uid}\nCause: {reason}\n\
                     Effect: the change is live in the shared document but is not on disk yet. It is \
                     queued for another attempt at the next save point; if that keeps failing, the \
                     change is lost when the session ends."
                ));
                // The user must see a write failure (CLAUDE.md §7). No `egui::Context` reaches here
                // (a settle can be driven from a flush point), so park it for the next frame.
                self.pending_status_error =
                    Some(t!("typing.status.raster_geometry_save_failed").to_string());
            }
            RasterPersistFailure::NotWired => {
                ms_log::runtime_log::log_warn(format!(
                    "[typing] raster geometry change was NOT scheduled to disk.\n\
                     Page: {page_idx}\nLayer uid: {uid}\nCause: {reason}\n\
                     Effect: the change stays visible on screen, but nothing will write it — it is \
                     lost on reload unless another edit of the same page is saved. Not retried: this \
                     cause is reproduced identically by every later attempt."
                ));
            }
        }
        RasterPersistDispatch::NotEnqueued(failure)
    }

    /// Re-enqueues the page saves that a previous deferred raster write could not schedule because of
    /// an I/O failure (`RasterPersistFailure::WriteFailed`).
    ///
    /// Driven from FLUSH POINTS only — never per frame — so a persistently failing write retries at a
    /// human pace (selection change, page change, the 1.5 s idle debounce, tab leave, exit) instead of
    /// spinning. A page that fails again stays queued; one that succeeds, or that can no longer be
    /// written at all for a structural reason, is dropped from the queue.
    pub(super) fn retry_failed_raster_page_saves(&mut self) {
        if self.raster_save_retry_pages.is_empty() {
            return;
        }
        let (Some(dir), Some(doc)) = (self.layers_primary_dir.clone(), self.layer_doc.clone())
        else {
            // Structural: the tab is no longer wired to a chapter, so the queue can never drain.
            // Drop it (loudly) rather than carry it for the rest of the session.
            ms_log::runtime_log::log_warn(format!(
                "[typing] dropping {} queued raster page save retr(y/ies): the tab is no longer \
                 wired to a chapter (no layers directory or no shared document).",
                self.raster_save_retry_pages.len()
            ));
            self.raster_save_retry_pages.clear();
            return;
        };
        let fallback = self.layers_fallback_dir.clone();
        let pages: Vec<usize> = self.raster_save_retry_pages.iter().copied().collect();
        let Ok(mut guard) = doc.lock() else {
            ms_log::runtime_log::log_warn(
                "[typing] raster page save retry skipped: the shared layer document lock is poisoned.",
            );
            return;
        };
        for page_idx in pages {
            match guard.enqueue_page_save(page_idx, &dir, fallback.as_deref()) {
                Ok(()) => {
                    self.raster_save_retry_pages.remove(&page_idx);
                    ms_log::trace_log!(
                        cat::PERSIST,
                        "raster_page_save_retry page={} result=enqueued",
                        page_idx
                    );
                }
                Err(err) => {
                    ms_log::runtime_log::log_warn(format!(
                        "[typing] raster page save retry failed again.\nPage: {page_idx}\n\
                         Cause: {err}\nThe page stays queued for the next save point."
                    ));
                }
            }
        }
    }

    /// Enqueues a whole-page save of the doc page (rasters via `save_page_rasters` + the doc's text
    /// write) on the doc's background saver — synchronous `flush_page` fallback only when no saver is
    /// enabled. Used after a raster mask-clip toggle (routed through the doc) so the flag survives a
    /// reload / save-to-project (`save_page_rasters` carries each raster's `mask_clip`), and ahead of
    /// the two band-order writers so every node the order names has a manifest record. That ordering
    /// needs no synchronous write any more: the saver applies a page's jobs FIFO and runs a band order
    /// (a structural edit) after the page's raster and text parts, so enqueueing is enough. No-op if the
    /// doc/page is not resident.
    ///
    /// The page's live text geometry is reconciled into the doc first, for the same reason
    /// `route_to_doc_reporting` does it (`reconcile_page_text_geometry_into_doc`): this writes the DOC to
    /// disk, so without it a settled-but-unsaved drag would be overwritten on disk by the stale node —
    /// and this path does NOT go through the doc funnel, so the funnel cannot cover it (a stale page is
    /// re-projected first, as in the funnel: the doc wins). No version bump:
    /// the reconcile only makes the doc agree with the projection callers already see, so there is
    /// nothing for anyone to re-project.
    pub(super) fn persist_current_page_rasters(&mut self, page_idx: usize) {
        let Some(primary) = self.layers_primary_dir.clone() else {
            return;
        };
        let fallback = self.layers_fallback_dir.clone();
        let Some(doc) = self.layer_doc.clone() else {
            return;
        };
        let Ok(mut guard) = doc.lock() else {
            return;
        };
        // The doc wins over a stale projection (ARCHITECTURE §12): re-project first, so the reconcile
        // below cannot write the runtime's older geometry over a newer doc edit.
        if self.projection_stale(page_idx, &guard) {
            self.sync_from_doc(page_idx, &guard);
        }
        doc_layers::reconcile_page_text_geometry_into_doc(&self.overlays, page_idx, &mut guard);
        if let Err(err) = guard.enqueue_page_save(page_idx, &primary, fallback.as_deref()) {
            ms_log::runtime_log::log_warn(format!("[typing] persist page layers: {err}"));
        }
    }

    /// Routes a raster's deform mesh (+ its affine transform) to the shared doc and enqueues the
    /// whole-page persistence through the shared document saver — the ONLY deform-persist path of this
    /// tab (perspective transform mode's enter/reset actions, its handle-drag end, and a settled move of
    /// a deformed raster; `deform = None` is "Сбросить трансформацию"). The saver captures both the
    /// affine transform and the full deform mesh, so the live doc updates immediately without
    /// rewriting `layers.json` on the GUI thread. As with [`Self::persist_raster_transform_deferred`],
    /// no saver keeps the synchronous `flush_page` fallback, and the return value reports whether the
    /// DISK write was scheduled — a caller that forgets the edit afterwards must not treat
    /// `NotEnqueued` as success.
    #[must_use]
    pub(super) fn persist_raster_deform_deferred(
        &mut self,
        page_idx: usize,
        uid: &str,
        transform: ms_models::layer_model::manifest::TransformRec,
        deform: Option<ms_models::layer_model::manifest::DeformRec>,
    ) -> RasterPersistDispatch {
        let Some(dir) = self.layers_primary_dir.clone() else {
            return self.report_raster_persist_not_enqueued(
                page_idx,
                uid,
                RasterPersistFailure::NotWired,
                "no layers directory is wired for this chapter",
            );
        };
        let fallback = self.layers_fallback_dir.clone();
        let uid_owned = uid.to_string();
        let deform_for_doc = deform.clone();
        // Load-bearing result — see `persist_raster_transform_deferred`.
        if !self.route_to_doc_reporting(page_idx, |doc| place_raster_in_doc(doc, page_idx, &uid_owned, transform, RasterPlacementMesh::Set(deform_for_doc))) {
            return self.report_raster_persist_not_enqueued(
                page_idx,
                uid,
                RasterPersistFailure::NotWired,
                "the shared layer document did not accept the change (no document wired, or the page is not resident / the node is gone)",
            );
        }
        let Some(doc) = self.layer_doc.clone() else {
            return self.report_raster_persist_not_enqueued(
                page_idx,
                uid,
                RasterPersistFailure::NotWired,
                "no shared layer document is wired",
            );
        };
        let Ok(mut guard) = doc.lock() else {
            return self.report_raster_persist_not_enqueued(
                page_idx,
                uid,
                RasterPersistFailure::NotWired,
                "the shared layer document lock is poisoned",
            );
        };
        if let Err(err) = guard.enqueue_page_save(page_idx, &dir, fallback.as_deref()) {
            drop(guard);
            return self.report_raster_persist_not_enqueued(
                page_idx,
                uid,
                RasterPersistFailure::WriteFailed,
                &format!("enqueue_page_save failed: {err}"),
            );
        }
        self.raster_save_retry_pages.remove(&page_idx);
        RasterPersistDispatch::Enqueued
    }

    /// Canvas select + move/rotate drag for raster layers (parity with overlays). Runs after the
    /// overlay interaction so overlays win pointer ties; draws the selection decoration. The raster
    /// pixels themselves are drawn in the unified merged-fill pass.
    ///
    /// A whole-layer MOVE is NOT handled here: it is delegated to the shared move session
    /// (`tab/move_layer.rs`), which is what gives the raster drag page clamping, whole-pixel snapping
    /// under `strict_pixel_movement`, live mask-clip re-clipping, visible movement of a DEFORMED
    /// raster, and a single DEFERRED write per gesture. Rotation and the perspective corner handles
    /// keep their own `raster_drag_state`.
    ///
    /// `policy.strict_pixel_movement` is the tab's "move layers by whole pixels" policy for this
    /// frame; it is only forwarded to the move session (rotation and the corner handles are not
    /// pixel-snapped), which quantizes the drag delta and keeps the layer on the pixel grid.
    ///
    /// Gestures resolve through `input` with the same layer actions and targets as the overlays
    /// (`tab/input.rs`): select / menu on the body, move on the body, rotate on the rotation handle,
    /// the perspective corners as deformation handles. A select click that lands on the selected
    /// raster's widget but off the raster is an empty-canvas click (`empty_click_deselects`).
    pub(super) fn interact_page_rasters(
        &mut self,
        ui: &mut egui::Ui,
        view: PageView,
        painter: &egui::Painter,
        policy: &TypingPageInteractionPolicy,
        input: &InputFrame,
    ) {
        let strict_pixel_movement = policy.strict_pixel_movement;
        let page_idx = view.page_idx;
        let image_rect = view.image_rect;
        let count = self
            .raster_layers_by_page
            .get(&page_idx)
            .map_or(0, |v| v.len());
        // Only the page that OWNS the current raster selection may bounds-clear it: this runs once per
        // visible page and the same index exists on every page, so an unguarded clear could drop a
        // selection that is valid on its own page just because another visible page has fewer rasters.
        if self.selected_raster_page == Some(page_idx) {
            if self.selected_raster_idx.is_some_and(|i| i >= count) {
                self.selected_raster_idx = None;
                self.selected_raster_page = None;
            }
            if self.transform_mode_raster_idx.is_some_and(|i| i >= count) {
                self.transform_mode_raster_idx = None;
            }
        }
        if self
            .raster_drag_state
            .as_ref()
            .is_some_and(|s| s.page_idx != page_idx || s.raster_idx >= count)
        {
            self.raster_drag_state = None;
            self.raster_drag_has_changes = false;
        }
        // A move session pointing at a raster index this page no longer has cannot be settled (there
        // is nothing left to read or persist), so drop it rather than let it write a stranger raster.
        // Only THIS page's session is judged: the same index exists on every page.
        if self.move_session.as_ref().is_some_and(|session| {
            matches!(session.target, TypingLayerMoveTarget::Raster(idx)
                if session.page_idx == page_idx && idx >= count)
        }) {
            self.move_session = None;
        }

        // Drag-end: persist the final geometry of a NON-move drag (rotation, or the mesh for a
        // perspective edit). A move settles through `drive_layer_move_settle` instead. The drag lives
        // as long as the pointer button that started its gesture is held.
        let gesture_down = self.layer_gesture_button_down(ui.ctx());
        if !gesture_down
            && let Some(state) = self.raster_drag_state.take()
        {
            if self.raster_drag_has_changes
                && let Some(layer) = self
                    .raster_layers_by_page
                    .get(&state.page_idx)
                    .and_then(|v| v.get(state.raster_idx))
            {
                let (uid, transform, deform) =
                    (layer.uid.clone(), layer.transform, layer.deform.clone());
                // ONE undo step per drag, recorded around the deferred write.
                if matches!(state.mode, TypingRasterDragMode::PerspectiveHandle(_)) {
                    // Informational dispatch: nothing is retired on it, and a failure is logged (and
                    // queued for retry when it is a write failure) inside.
                    let _: RasterPersistDispatch =
                        self.persist_raster_geometry_recorded(state.page_idx, &uid, transform, undo::RasterGeometryWrite::Deform(deform));
                } else {
                    // Rotation DEFERS its write like every other rapid raster gesture (Ctrl+wheel
                    // rotate already did), so no manifest rewrite runs on the GUI thread. The
                    // rotate drag retires no state on it and a failure is logged inside, so the
                    // dispatch outcome is informational here.
                    let _: RasterPersistDispatch =
                        self.persist_raster_geometry_recorded(state.page_idx, &uid, transform, undo::RasterGeometryWrite::Transform);
                }
            }
            self.raster_drag_has_changes = false;
        }
        if count == 0 {
            return;
        }

        // Deferred menu actions (chosen inside the menu closures, applied after this method).
        let mut menu_actions = RasterMenuActions::default();

        // === Perspective transform mode: edit the selected raster's deform mesh corners. ===
        if let Some(sel) = self.transform_mode_raster_idx {
            let mesh = self.ensure_raster_deform_mesh(view, sel);
            let deform = self
                .raster_layers_by_page
                .get(&page_idx)
                .and_then(|v| v.get(sel))
                .and_then(|l| l.deform.clone());
            if let (Some(_), Some(deform)) = (mesh, deform)
                && let Some(corners) = deform_mesh_corners_scene(&deform, view)
            {
                let pointer = ui.ctx().pointer_latest_pos();
                let interact_rect = egui::Rect::from_points(&corners).expand(
                    TEXT_OVERLAY_TRANSFORM_HANDLE_RADIUS_PX * 2.0 + 2.0,
                );
                let resp = ui.interact(
                    interact_rect,
                    egui::Id::new(("typing_raster_xform", page_idx, sel)),
                    egui::Sense::click_and_drag(),
                );
                // Start a corner-handle drag (`typing.layer.deform` on a corner).
                let handle_hit = pointer.and_then(|p| hit_test_transform_handle(p, &corners));
                let corner_drag = input
                    .gesture_for(&resp, &[(input::TARGET_DEFORM_HANDLE, handle_hit.is_some())])
                    .filter(|hit| hit.action == input::LAYER_DEFORM && hit.phase == HitPhase::DragStarted);
                if self.raster_drag_state.is_none()
                    && let Some(corner_drag) = corner_drag
                    && let Some(p) = pointer
                    && let Some(handle_idx) = handle_hit
                {
                    self.begin_layer_gesture(corner_drag.button);
                    let page_size = view.page_size_px();
                    let start_mesh =
                        TypingOverlayDeformMesh::from_deform_rec(&deform, page_size);
                    let start_transform = self
                        .raster_layers_by_page
                        .get(&page_idx)
                        .and_then(|v| v.get(sel))
                        .map(|l| l.transform)
                        .unwrap_or(ms_models::layer_model::manifest::TransformRec {
                            cx: 0.0,
                            cy: 0.0,
                            rotation: 0.0,
                            scale: 1.0,
                        });
                    self.raster_drag_state = Some(TypingRasterDragState {
                        page_idx,
                        raster_idx: sel,
                        mode: TypingRasterDragMode::PerspectiveHandle(handle_idx),
                        pointer_start_scene: p,
                        start_transform,
                        start_pointer_angle_rad: 0.0,
                        start_mesh,
                    });
                    self.raster_drag_has_changes = false;
                    self.primary_pointer_targets_overlay_this_frame = true;
                }
                // Continue the corner drag.
                if let Some(state) = self.raster_drag_state.clone()
                    && state.raster_idx == sel
                    && matches!(state.mode, TypingRasterDragMode::PerspectiveHandle(_))
                    && (resp.dragged() || gesture_down)
                    && let Some(p) = pointer
                {
                    self.apply_raster_drag(&state, p, view);
                    self.primary_pointer_targets_overlay_this_frame = true;
                }
                menu_actions.absorb(self.raster_context_menu(
                    input,
                    &resp,
                    true,
                    page_idx,
                    sel,
                    true,
                ));

                // Decoration: deformed mesh wireframe outline + corner handles.
                let scene_pts = deform_mesh_scene_points(&deform, view);
                draw_textured_deform_mesh_wire(painter, &scene_pts, deform.cols, deform.rows);
                draw_perspective_handles(painter, &corners);
            }
            self.apply_raster_menu_actions(view, menu_actions);
            return;
        }

        // === Normal mode: move / rotate drag + selection + context menu. ===
        // Scene quads + centers for this page's rasters, limited to the rasters the composite plan keeps
        // (`composited_raster_flags`): a hidden raster or one inside a hidden PS group is not drawn, so
        // it is not hit either.
        let composited = self.composited_raster_flags(page_idx);
        let entries: Vec<(usize, [Pos2; 4], Pos2)> = (0..count)
            .filter(|i| composited.get(*i).copied().unwrap_or(false))
            .filter_map(|i| {
                let l = self.raster_layers_by_page.get(&page_idx)?.get(i)?;
                let quad = raster_quad_scene(&l.transform, l.image.size, view);
                let center = view.scene_from_page_px([l.transform.cx, l.transform.cy]);
                Some((i, quad, center))
            })
            .collect();
        let pointer = ui.ctx().pointer_latest_pos();
        // The raster index this page's ACTIVE gesture owns, if any: a non-move `raster_drag_state`
        // (rotate / perspective handle) or a shared move session. Either way the gesture owns the
        // raster's response Id and the pointer for the frame.
        let active_drag_idx = self
            .raster_drag_state
            .as_ref()
            .filter(|state| state.page_idx == page_idx)
            .map(|state| state.raster_idx);
        let active_move_idx = self.move_session.as_ref().and_then(|session| {
            match session.target {
                TypingLayerMoveTarget::Raster(idx) if session.page_idx == page_idx => Some(idx),
                TypingLayerMoveTarget::Raster(_) | TypingLayerMoveTarget::Overlay(_) => None,
            }
        });
        let active_gesture_idx = active_drag_idx.or(active_move_idx);

        // === Unified topmost-at-pointer gate (text vs raster) ===
        // The raster interaction runs AFTER the overlay pass, and egui gives the LATER-registered widget
        // the click — so without this a raster would steal a click that lands on a higher-Z text overlay.
        // Decide the winner by UNIFIED band-Z (same axis as the draw order): if a TEXT overlay is on top
        // at the pointer, claim the click for overlays (`primary_pointer_targets_overlay_this_frame`) so
        // the raster pass below gates out. If a RASTER is on top (text now allowed BELOW a raster), do
        // NOT set the overlay gate, so the raster pass can take it. Skipped during an active drag (the
        // drag owns the pointer) and when an overlay already claimed the click this frame.
        if active_gesture_idx.is_none() && !self.primary_pointer_targets_overlay_this_frame {
            let topmost_raster_z = topmost_raster_target(&entries, pointer, image_rect, None)
                .and_then(|(idx, _, _, _)| {
                    self.raster_layers_by_page
                        .get(&page_idx)
                        .and_then(|v| v.get(idx))
                        .map(|l| self.raster_band_z(page_idx, &l.uid))
                });
            let topmost_overlay = self.topmost_overlay_at(view, pointer);
            if unified_topmost_pointer_target(topmost_overlay.map(|(_, z)| z), topmost_raster_z)
                == TypingPointerTarget::Overlay
            {
                // A higher-or-equal-Z overlay is on top. Gate the raster pass so it can't steal the
                // click. egui awarded the click to the later-registered raster widget (so the overlay
                // pass's `.clicked()` did NOT fire) — so on a primary click here, SELECT the winning
                // overlay directly, matching the visual top. (Click already routed to the raster by egui,
                // so this is the only place the overlay can claim it.)
                self.primary_pointer_targets_overlay_this_frame = true;
                if let Some((overlay_idx, _)) = topmost_overlay {
                    let primary_clicked = ui.input(|i| i.pointer.primary_clicked());
                    if primary_clicked && self.selected_overlay_idx != Some(overlay_idx) {
                        self.selected_overlay_idx = Some(overlay_idx);
                        self.selected_raster_idx = None;
                        self.selected_raster_page = None;
                        self.transform_mode_raster_idx = None;
                    }
                }
            }
        }

        // A select click on the selected raster's widget that missed the raster (decided below).
        let mut raster_click_through = false;
        if let Some(active_idx) = active_gesture_idx {
            // Continue an active gesture (same Id keeps egui's drag association). This owns the
            // raster's `("typing_raster", page_idx, raster_idx)` Id for the frame, so the branches
            // below must NOT also create a resp for it.
            if let Some((_, quad, _)) = entries.iter().find(|(i, _, _)| *i == active_idx) {
                let resp = ui.interact(
                    egui::Rect::from_points(quad),
                    egui::Id::new(("typing_raster", page_idx, active_idx)),
                    egui::Sense::click_and_drag(),
                );
                if (resp.dragged() || gesture_down)
                    && let Some(p) = pointer
                {
                    // A rotate / perspective drag applies itself; a MOVE is driven by the shared
                    // session, which recomputes the total delta from the press position.
                    match self.raster_drag_state.clone() {
                        Some(state) if state.raster_idx == active_idx => {
                            self.apply_raster_drag(&state, p, view);
                        }
                        Some(_) | None => {
                            self.drive_pointer_layer_move(
                                TypingLayerMoveTarget::Raster(active_idx),
                                page_idx,
                                p,
                                view,
                                strict_pixel_movement,
                            );
                        }
                    }
                    self.primary_pointer_targets_overlay_this_frame = true;
                }
                // Keep the menu attached to the selected raster's resp even mid-drag, so it persists.
                menu_actions.absorb(self.raster_context_menu(
                    input,
                    &resp,
                    true,
                    page_idx,
                    active_idx,
                    false,
                ));
            }
        } else {
            // No active drag. Two independent responses are created (distinct Ids):
            //   (1) the SELECTED raster's resp UNCONDITIONALLY every frame — so its context menu stays
            //       open regardless of pointer position (mirrors transform-mode and text overlays); and
            //   (2) the topmost NON-selected raster under the pointer (a hit-test), so a first
            //       right/left click selects it and opens its menu immediately.
            // Tie gating with overlays is preserved: when an overlay claimed the pointer this frame
            // (`primary_pointer_targets_overlay_this_frame`), we still CREATE the selected raster's resp
            // and attach the menu (so it persists), but we DON'T run its click/drag handling.
            let gated = self.primary_pointer_targets_overlay_this_frame;

            // (1) Selected raster: unconditional resp + menu.
            if let Some(sel) = self.selected_raster_idx
                && let Some((_, sel_quad, sel_center)) =
                    entries.iter().find(|(i, _, _)| *i == sel).copied()
            {
                let resp = ui.interact(
                    egui::Rect::from_points(&sel_quad),
                    egui::Id::new(("typing_raster", page_idx, sel)),
                    egui::Sense::click_and_drag(),
                );
                let on_rotate = pointer.is_some_and(|p| {
                    let (_, handle) = rotation_handle_scene_with_corner(&sel_quad, image_rect);
                    p.distance(handle) <= TEXT_OVERLAY_ROTATE_HANDLE_RADIUS_PX * 2.0
                });
                let over_quad = pointer.is_some_and(|p| point_in_quad(p, &sel_quad));
                let over = over_quad || on_rotate;
                if !gated {
                    let clicked = input
                        .gesture_for(&resp, &[(input::TARGET_BODY, true)])
                        .filter(|hit| hit.phase == HitPhase::Clicked && (hit.action == input::LAYER_SELECT || hit.action == input::LAYER_MENU));
                    if over && clicked.is_some() {
                        // Already selected; just claim the click so the deselect-on-empty doesn't fire.
                        self.primary_pointer_targets_overlay_this_frame = true;
                    } else if clicked.is_some_and(|hit| hit.action == input::LAYER_SELECT) {
                        // On the widget's bounding rect but off the raster: an empty-canvas click.
                        raster_click_through = true;
                    }
                    let drag = input
                        .gesture_for(&resp, &[(input::TARGET_ROTATE_HANDLE, on_rotate), (input::TARGET_BODY, over_quad)])
                        .filter(|hit| hit.phase == HitPhase::DragStarted);
                    if let Some(drag) = drag
                        && let Some(p) = pointer
                        && let Some(start_transform) = self
                            .raster_layers_by_page
                            .get(&page_idx)
                            .and_then(|v| v.get(sel))
                            .map(|l| l.transform)
                    {
                        self.begin_layer_gesture(drag.button);
                        if drag.action == input::LAYER_ROTATE_DRAG {
                            ms_log::trace_log!(
                                cat::INPUT,
                                "raster_drag_begin owner=selected idx={} mode=Rotate reason=selected_under_pointer",
                                sel
                            );
                            self.raster_drag_state = Some(TypingRasterDragState {
                                page_idx,
                                raster_idx: sel,
                                mode: TypingRasterDragMode::Rotate,
                                pointer_start_scene: p,
                                start_transform,
                                start_pointer_angle_rad: pointer_angle_rad(sel_center, p),
                                start_mesh: None,
                            });
                            self.raster_drag_has_changes = false;
                        } else {
                            ms_log::trace_log!(
                                cat::INPUT,
                                "raster_move_begin owner=selected idx={} reason=selected_under_pointer",
                                sel
                            );
                            // `false` = the raster's geometry could not be snapshotted (e.g. a
                            // malformed stored mesh); no session opens, so the press does not
                            // become a drag instead of moving something half-defined.
                            if !self.begin_layer_move(
                                TypingLayerMoveTarget::Raster(sel),
                                page_idx,
                                TypingLayerMoveSource::Pointer,
                                Some(p),
                                view,
                            ) {
                                ms_log::trace_log!(
                                    cat::INPUT,
                                    "raster_move_begin_failed owner=selected idx={} page={}",
                                    sel,
                                    page_idx
                                );
                            }
                        }
                        self.primary_pointer_targets_overlay_this_frame = true;
                    }
                }
                menu_actions.absorb(self.raster_context_menu(
                    input,
                    &resp,
                    over,
                    page_idx,
                    sel,
                    false,
                ));
            }

            // (2) Non-selected rasters: topmost hit-test (skips the selected idx → no duplicate Id).
            if !self.primary_pointer_targets_overlay_this_frame {
                let target = topmost_raster_target(
                    &entries,
                    pointer,
                    image_rect,
                    self.selected_raster_idx,
                );
                if let Some((idx, quad, center, on_rotate)) = target {
                    // Sticky-focus on DRAG: if the pointer is ALSO over the currently-selected raster's
                    // quad, this non-selected widget must NOT capture the drag — egui awards both
                    // `hits.click` and `hits.drag` to the last-registered widget at the pixel (this one),
                    // which would steal the drag from the selected raster (branch 1). So when the selected
                    // raster is under the pointer, register THIS widget as click-only: `hits.drag` then
                    // falls back to branch (1)'s click_and_drag widget (the selected raster), so a drag
                    // moves the SELECTED layer. A click (press-release) still lands here → reselect.
                    let pointer_over_selected = pointer.is_some_and(|p| {
                        self.selected_raster_idx
                            .and_then(|sel| entries.iter().find(|(i, _, _)| *i == sel))
                            .is_some_and(|(_, sel_quad, _)| point_in_quad(p, sel_quad))
                    });
                    let sense = if pointer_over_selected {
                        egui::Sense::click()
                    } else {
                        egui::Sense::click_and_drag()
                    };
                    let resp = ui.interact(
                        egui::Rect::from_points(&quad),
                        egui::Id::new(("typing_raster", page_idx, idx)),
                        sense,
                    );
                    // The select click, or the menu click (it selects the raster first, mirroring the
                    // overlay menu, then opens the menu).
                    let clicked = input
                        .gesture_for(&resp, &[(input::TARGET_BODY, true)])
                        .is_some_and(|hit| hit.phase == HitPhase::Clicked && (hit.action == input::LAYER_SELECT || hit.action == input::LAYER_MENU));
                    if clicked {
                        self.select_raster(page_idx, idx);
                        self.primary_pointer_targets_overlay_this_frame = true;
                    }
                    let drag = input
                        .gesture_for(&resp, &[(input::TARGET_ROTATE_HANDLE, on_rotate), (input::TARGET_BODY, true)])
                        .filter(|hit| hit.phase == HitPhase::DragStarted);
                    if let Some(drag) = drag
                        && let Some(p) = pointer
                        && let Some(start_transform) = self
                            .raster_layers_by_page
                            .get(&page_idx)
                            .and_then(|v| v.get(idx))
                            .map(|l| l.transform)
                    {
                        ms_log::trace_log!(
                            cat::INPUT,
                            "raster_gesture_begin owner=reselect idx={} rotate={} selected_was={:?} reason=no_selected_under_pointer",
                            idx,
                            on_rotate,
                            self.selected_raster_idx
                        );
                        // `select_raster` funnels through `clear_selection`-like teardown, so it must
                        // run BEFORE the gesture state is set, not after.
                        self.select_raster(page_idx, idx);
                        self.begin_layer_gesture(drag.button);
                        if drag.action == input::LAYER_ROTATE_DRAG {
                            self.raster_drag_state = Some(TypingRasterDragState {
                                page_idx,
                                raster_idx: idx,
                                mode: TypingRasterDragMode::Rotate,
                                pointer_start_scene: p,
                                start_transform,
                                start_pointer_angle_rad: pointer_angle_rad(center, p),
                                start_mesh: None,
                            });
                            self.raster_drag_has_changes = false;
                        } else {
                            // See the selected-raster branch: a failed snapshot simply does not
                            // start a drag.
                            if !self.begin_layer_move(
                                TypingLayerMoveTarget::Raster(idx),
                                page_idx,
                                TypingLayerMoveSource::Pointer,
                                Some(p),
                                view,
                            ) {
                                ms_log::trace_log!(
                                    cat::INPUT,
                                    "raster_move_begin_failed owner=reselect idx={} page={}",
                                    idx,
                                    page_idx
                                );
                            }
                        }
                        self.primary_pointer_targets_overlay_this_frame = true;
                    }
                    menu_actions.absorb(self.raster_context_menu(
                        input,
                        &resp,
                        true,
                        page_idx,
                        idx,
                        false,
                    ));
                }
            }
        }

        // A select click on the selected raster's widget that missed the raster is a click on empty
        // canvas: the ONE deselect decision. (A click on bare page reaches the canvas page row and
        // `TypingHooks::on_page_click` instead.) An active gesture owns the pointer: never a click.
        let gates = TypingEmptyClickGates {
            mask_panel_open: policy.mask_panel_open,
            layout_editor_active: self.layout_editor.is_some(),
            eyedropper_blocks: policy.eyedropper_blocks_focus_clear,
            layer_claimed_pointer: self.primary_pointer_targets_overlay_this_frame,
            popup_open: ui.ctx().any_popup_open(),
        };
        if raster_click_through && active_gesture_idx.is_none() && empty_click_deselects(gates) {
            self.deselect_by_empty_click(Some(view), strict_pixel_movement);
        }

        // Selection decoration (dashed boundary + rotate handle).
        if let Some(sel) = self.selected_raster_idx
            && let Some((_, quad, _)) = entries.iter().find(|(i, _, _)| *i == sel)
        {
            let path = [quad[0], quad[1], quad[2], quad[3], quad[0]];
            draw_dashed_selection_path(painter, &path);
            draw_rotation_handle(painter, quad, image_rect);
        }

        self.apply_raster_menu_actions(view, menu_actions);
    }

    /// Attaches the raster context menu to `resp` and returns the actions chosen in it this frame
    /// (all empty when the menu is closed or nothing was clicked); the caller folds them with
    /// [`RasterMenuActions::absorb`] and applies them after the interaction pass through
    /// `apply_raster_menu_actions`, avoiding mid-closure mutation. `is_transform_mode` toggles the
    /// enter/exit/reset items. Mirrors the text-overlay canvas menu, and opens through the same
    /// layer-menu path (`input::layer_menu_popup`: the `typing.layer.menu` gesture with the pointer on
    /// the raster, `hit`).
    pub(super) fn raster_context_menu(
        &self,
        input: &InputFrame,
        resp: &egui::Response,
        hit: bool,
        _page_idx: usize,
        idx: usize,
        is_transform_mode: bool,
    ) -> RasterMenuActions {
        let mut actions = RasterMenuActions::default();
        let mask_clip_on = self
            .raster_layers_by_page
            .get(&_page_idx)
            .and_then(|v| v.get(idx))
            .map(|l| l.mask_clip_enabled)
            .unwrap_or(false);
        let binding = self.raster_binding(_page_idx, idx).cloned();
        let Some((_, menu_popup)) = input::layer_menu_popup(input, resp, hit, None) else {
            return actions;
        };
        menu_popup.show(|menu_ui| {
            if self.selected_raster_idx != Some(idx) {
                menu_ui.label(tf!("typing.context_menu.select_layer_binding_hint", binding = self.input_labels.layer_select.as_str()));
                return;
            }
            // Own deform and a warp-enabled transformation-layer binding are mutually exclusive.
            if !is_transform_mode && Self::own_transform_blocked(binding.as_ref()) {
                menu_ui
                    .add_enabled(false, egui::Button::new(t!("typing.context_menu.enter_transform_mode")))
                    .on_disabled_hover_text(t!("typing.context_menu.own_deform_while_bound_hint"));
            } else if !is_transform_mode {
                if menu_ui.button(t!("typing.context_menu.enter_transform_mode")).clicked() {
                    actions.enter_transform = Some(idx);
                    menu_ui.close();
                }
            } else {
                if menu_ui.button(t!("typing.context_menu.exit_transform_mode")).clicked() {
                    actions.exit_transform = true;
                    menu_ui.close();
                }
                if menu_ui.button(t!("typing.context_menu.reset_transform")).clicked() {
                    actions.reset_transform = Some(idx);
                    menu_ui.close();
                }
            }
            menu_ui.separator();
            let toggle_label = if mask_clip_on {
                t!("typing.context_menu.disable_mask_clip")
            } else {
                t!("typing.context_menu.enable_mask_clip")
            };
            if menu_ui.button(toggle_label).clicked() {
                actions.toggle_mask_clip = Some(idx);
                menu_ui.close();
            }
            if let Some(binding) = &binding {
                let warp_label = if binding.warp_disabled { t!("typing.context_menu.enable_surface_warp") } else { t!("typing.context_menu.disable_surface_warp") };
                if menu_ui.button(warp_label).clicked() {
                    actions.toggle_warp = Some(idx);
                    menu_ui.close();
                }
            }
            menu_ui.separator();
            menu_ui.horizontal(|row| {
                row.label(t!("typing.context_menu.order"));
                if row.button("▲").clicked() {
                    actions.move_z = Some((idx, true));
                }
                if row.button("▼").clicked() {
                    actions.move_z = Some((idx, false));
                }
            });
            menu_ui.separator();
            if menu_ui.button(t!("typing.context_menu.delete_layer")).clicked() {
                actions.delete = Some(idx);
                menu_ui.close();
            }
        });
        actions
    }

    /// Applies the deferred raster context-menu actions captured by `raster_context_menu`, in a fixed
    /// order: warp switch, enter transform, exit, reset, mask-clip toggle, z move, delete.
    pub(super) fn apply_raster_menu_actions(&mut self, view: PageView, actions: RasterMenuActions) {
        let RasterMenuActions {
            enter_transform,
            exit_transform,
            reset_transform,
            toggle_mask_clip,
            move_z,
            delete,
            toggle_warp,
        } = actions;
        let page_idx = view.page_idx;
        if let Some(idx) = toggle_warp {
            self.toggle_layer_warp(page_idx, transform_layer::BoundLayerRef::Raster(idx));
        }
        if let Some(idx) = enter_transform {
            // Seed the mesh (if absent) and enter perspective transform mode.
            if self.ensure_raster_deform_mesh(view, idx).is_some() {
                self.transform_mode_raster_idx = Some(idx);
                self.deform_mode = TypingDeformMode::Perspective;
                self.raster_drag_state = None;
                self.raster_drag_has_changes = false;
                // Persist the seeded mesh so it survives without a drag.
                if let Some(layer) = self
                    .raster_layers_by_page
                    .get(&page_idx)
                    .and_then(|v| v.get(idx))
                {
                    let (uid, transform, deform) =
                        (layer.uid.clone(), layer.transform, layer.deform.clone());
                    // Informational dispatch — see the handle-drag end above. The seeded mesh is one
                    // undo step (undoing it drops the identity mesh again).
                    let _: RasterPersistDispatch =
                        self.persist_raster_geometry_recorded(page_idx, &uid, transform, undo::RasterGeometryWrite::Deform(deform));
                }
            }
        }
        if exit_transform {
            self.transform_mode_raster_idx = None;
            self.raster_drag_state = None;
            self.raster_drag_has_changes = false;
        }
        if let Some(idx) = reset_transform {
            // Clear the deform (back to plain affine), persist, exit transform mode.
            if let Some(layer) = self
                .raster_layers_by_page
                .get_mut(&page_idx)
                .and_then(|v| v.get_mut(idx))
            {
                layer.deform = None;
            }
            if let Some(layer) = self
                .raster_layers_by_page
                .get(&page_idx)
                .and_then(|v| v.get(idx))
            {
                let (uid, transform) = (layer.uid.clone(), layer.transform);
                // Informational dispatch — see the handle-drag end above.
                let _: RasterPersistDispatch =
                    self.persist_raster_geometry_recorded(page_idx, &uid, transform, undo::RasterGeometryWrite::Deform(None));
            }
            self.transform_mode_raster_idx = None;
            self.raster_drag_state = None;
            self.raster_drag_has_changes = false;
        }
        if let Some(idx) = toggle_mask_clip
            && let Some(layer) = self
                .raster_layers_by_page
                .get(&page_idx)
                .and_then(|v| v.get(idx))
        {
            let uid = layer.uid.clone();
            let new_val = !layer.mask_clip_enabled;
            // Route through the doc (source of truth): bumps generation → re-clip + re-upload, and
            // bumps the doc version → the PS tab re-projects. The stored value before it is the undo
            // step's `before`.
            let mut before = None;
            let routed = self.route_to_doc_reporting(page_idx, |doc| {
                before = doc.page(page_idx).and_then(|page| page.nodes.iter().find(|node| node.uid == uid)).and_then(|node| match &node.body {
                    ms_models::layer_model::layer_doc::NodeBody::Raster { mask_clip, .. } => Some(*mask_clip),
                    ms_models::layer_model::layer_doc::NodeBody::Text { .. } | ms_models::layer_model::layer_doc::NodeBody::Surface(_) => None,
                });
                doc.set_raster_mask_clip(page_idx, &uid, Some(new_val));
                before.is_some()
            });
            if routed && let Some(before) = before {
                self.record_layer_edit(ms_models::layer_model::history::LayerEditOp::MaskClip { page: page_idx, uid, before, after: Some(new_val) });
            }
            // Persist so it survives a reload / save-to-project (whole-page raster save preserves it).
            self.persist_current_page_rasters(page_idx);
        }
        if let Some((idx, up)) = move_z {
            self.move_raster_in_unified_z(page_idx, idx, up);
        }
        if let Some(idx) = delete {
            self.remove_raster(page_idx, idx);
        }
    }

    /// Applies an in-progress NON-move raster drag (rotation or a perspective corner handle) to the
    /// cached projection. A whole-layer move goes through the shared move session instead.
    pub(super) fn apply_raster_drag(
        &mut self,
        state: &TypingRasterDragState,
        pointer: Pos2,
        view: PageView,
    ) {
        let zoom = view.zoom;
        let Some(layer) = self
            .raster_layers_by_page
            .get_mut(&state.page_idx)
            .and_then(|v| v.get_mut(state.raster_idx))
        else {
            return;
        };
        match state.mode {
            TypingRasterDragMode::Rotate => {
                let center =
                    view.scene_from_page_px([state.start_transform.cx, state.start_transform.cy]);
                let cur = pointer_angle_rad(center, pointer);
                layer.transform.rotation =
                    state.start_transform.rotation + (cur - state.start_pointer_angle_rad);
            }
            TypingRasterDragMode::PerspectiveHandle(handle_idx) => {
                let Some(start_mesh) = &state.start_mesh else {
                    return;
                };
                let page_size = view.page_size_px();
                let z = zoom.max(f32::EPSILON);
                // Pointer delta in page px (scene → page).
                let delta_page_px = [
                    (pointer.x - state.pointer_start_scene.x) / z,
                    (pointer.y - state.pointer_start_scene.y) / z,
                ];
                let mesh = apply_perspective_corner_drag(
                    start_mesh,
                    handle_idx,
                    delta_page_px,
                    page_size,
                );
                layer.deform = Some(ms_models::layer_model::manifest::DeformRec {
                    cols: mesh.cols,
                    rows: mesh.rows,
                    points_px: mesh.points_px.clone(),
                });
            }
        }
        self.raster_drag_has_changes = true;
    }
}

/// The mesh a raster placement write carries (`place_raster_in_doc`).
#[derive(Debug, Clone)]
pub(super) enum RasterPlacementMesh {
    /// A transform-only write (wheel / drag rotation, scale, an affine move): an OWN mesh stays as
    /// stored; a binding's materialized mesh is re-materialized by the doc.
    Keep,
    /// The perspective mode's mesh (an own mesh) or `None` («Сбросить трансформацию»).
    Set(Option<ms_models::layer_model::manifest::DeformRec>),
}

/// Places raster `uid` of `page_idx` through `LayerDoc::set_layer_placement` (the ONE placement
/// entry point, which keeps or resolves the transformation-layer binding) and returns whether the
/// doc took it. A refusal is logged; nothing changed then.
pub(super) fn place_raster_in_doc(
    doc: &mut ms_models::layer_model::layer_doc::LayerDoc,
    page_idx: usize,
    uid: &str,
    transform: ms_models::layer_model::manifest::TransformRec,
    mesh: RasterPlacementMesh,
) -> bool {
    let Some(current) = doc.node_geometry(page_idx, uid) else {
        return false;
    };
    let deform = match mesh {
        RasterPlacementMesh::Keep => current.deform,
        RasterPlacementMesh::Set(deform) => deform,
    };
    let live = ms_models::layer_model::history::NodeGeometry::new(transform, deform).with_surface_binding(current.surface_binding);
    match doc.set_layer_placement(page_idx, uid, transform_layer::placement_intent(&live)) {
        Ok(_) => true,
        Err(err) => {
            ms_log::runtime_log::log_warn(format!("[typing] raster placement of {uid} on page {page_idx} refused: {err}"));
            false
        }
    }
}
