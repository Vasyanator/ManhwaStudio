/*
File: tab/draw_page.rs

Purpose:
Per-page overlay drawing and interaction for the typing tab. Hosts the large
`draw_page_overlays` method that renders and drives egui interaction for the
text/image overlays and interleaved read-only raster layers on a single page,
plus the small helpers it relies on for repaint gating, pixel snapping, and
on-screen visibility clamping.

The fill pass draws a text on a «Векторный» transformation layer from its current page-vector
product (`surface_vector_draw`, `transform_layer/vector.rs`) instead of its raster mesh.

A layer NEVER changes page by being dragged: a drag clamps at the page's overlay
bound (`clamp_page_point`) and the layer keeps its `page_idx`.

A structural change requested during the draw (delete / duplicate) is RECORDED in a
local and applied as the LAST statement of `draw_page_overlays`, after the unified
fill pass. Returning early instead skips that pass and paints an empty page for one
frame. See `MODULE_README.md`, "applied after the paint pass".

`draw_page_overlays` takes the per-page `PageView` transform (from `mesh_geometry`)
and a `TypingPageInteractionPolicy` snapshot (built in the canvas hook); its `ctx`
comes from `ui.ctx()`.

Key structures:
- CenteringMarker (per-overlay geometry + render inputs for `draw_centering_assist`)
- MergedFillItem / MergedFillStep + `merged_fill_plan` (pure bottom-to-top fill plan that interleaves
  raster quads with overlay meshes, delegated to `ms_models::layer_model::ordering::composite_plan`;
  pinned by `tab/composite_characterization_tests.rs`), and the layer methods `page_fill_plan` (the
  plan of one page over its cached rasters + the drawn overlays) and `composited_raster_flags` (which
  rasters the plan keeps, for the raster hit-test).

Composite rule: order, visibility and the PS group fold come from the owner, never from this file.
An overlay or raster the plan omits (hidden node, hidden / zero-opacity PS group) is not drawn and
not interactive; a kept one is tinted by its step opacity (premultiplied white tint, all four
channels — `doc_layers::composite_step_tint`). The canvas and the export flatten build their plan
items through the same `doc_layers::{raster_composite_item, text_composite_item}`.

Also owns the centering-assist ("Помочь с центровкой") drawing and interaction:
`draw_centering_assist` paints the page-anchored guide frame + corner handles + the
bound-center marker, `reconcile_centering_frame` keeps the chosen center bound to the
frame center each frame (lazy-create / follow-move-drag / anchored auto-recenter), and
`sync_centering_frame_to_layer` re-binds the frame after an explicit non-drag layer move.
Corner-handle hits are resolved inside the selected overlay's own `ui.interact` (a
`centering_frame_drag` state), mirroring the width/rotation handles. The pure geometry it
uses lives in `tab/mesh_geometry.rs`.

Notes:
Extracted verbatim from `tab.rs`. Methods are `pub(super)` so `tab.rs` and sibling
submodules of `tab` can use them. `use super::*;` pulls in the parent module's
types and imports. Struct/enum definitions and the other `impl` blocks on
`TypingTextOverlayLayer` remain in `tab.rs`; these methods reach the private items
that stay there as descendants of module `tab`.

Centering assist ("Помочь с центровкой", multi-file; this file holds its core):
- UI: the «Действия» body (`panel/facade.rs`) hosts `typing.panel.centering_assist_toggle` on the
  transient `TypingTopPanelState::centering_assist_enabled`, and an indented "Показывать центр" checkbox
  (`centering_show_center`, default TRUE) above a bound-center `WheelComboBox` (`centering_assist_kind`:
  image / mean / median, default Mean). All three are mirrored onto `TypingTextOverlayLayer` each frame
  (`set_centering_assist`). The show-center flag gates ONLY the drawn marker (the red cross + circle in
  `draw_centering_assist`); frame, handles, binding and the renderer centers follow
  `centering_assist_enabled` alone. `centering_assist_enabled` / `centering_show_center` persist in
  `user_config` `TextTab` (exit-only keys, `tab/studio_tab.rs`); the kind is session-only.
- Renders: with the assist on, the production renders request both renderer centers
  (`RenderExtraInfoRequest`) at the five dispatch sites landing in the live runtime (create, edit,
  vector re-render / Ctrl+wheel / width drag, layout-editor re-render, shape-variant apply); the result
  rides `TypingOverlayRuntime.extra`. STICKY CENTERS: four of the five request them when the assist is
  on OR the layer already carries a measured center (`TypingOverlayRuntime::has_centering_centers`) —
  the renderer returns all-`None` when not asked, so one assist-off edit would otherwise erase a
  layer's stored centers; a never-centered layer pays nothing. CREATE is gated on the flag alone. The
  panel-owned sites (create + edit) see the bit through the selection mirror
  (`TypingSelectedOverlayForEdit.has_centering_centers` -> `TypingTopPanelState::
  edit_overlay_has_centering_centers`, `false` in create mode); the layout-editor site reads it BEFORE
  its optimistic `overlay.extra` clear.
- CENTER OWNERSHIP: `TypingOverlayRuntime.extra` is a PROJECTION of the node's
  `NodeBody::Text.extra_centers`: every text render goes through `route_to_doc(set_text_render(...,
  extra))`, which re-projects on the same call stack, so a runtime-only center would be wiped at once.
  Persisted with the PNG they describe (`layers.json` schema v4, `LayerRec.text_centers`);
  `mesh_geometry::centering_chosen_img_px`'s fallback applies only to a layer never measured. The MEDIAN
  weights every layout LINE equally (one sample per line); leading / trailing hanging punctuation is
  excluded from both centers when hanging punctuation is ON (horizontal and formula layouts; the
  vertical layout never hangs it).
- FRAME HOME: `Option<CenteringFrame>` on `TypingOverlayRuntime`, not reset on re-render, persisted via
  `NodeBody::Text.centering_frame` -> `LayerRec.centering_frame` (schema v4) with the OPPOSITE
  direction to the centers: the runtime is the live owner, the node the durable copy. WRITE only in
  `persist.rs::sync_overlay_state_into_doc` (next to `mask_clip`), never by the per-frame reconcile.
  READ in `doc_layers::sync_from_doc` ONLY while the runtime's frame is `None` (a drag must win), not
  gated on `pixels_changed` (an anchor the user placed). A frame-only edit moves no layer, so the
  corner-resize handler (equality-guarded) and the lazy creation mark the deferred save themselves.
  On disk the frame has no rotation (`CenteringFrameRec`; its angle is the overlay's total visual
  angle). TEXT layers only.
- BINDING INVARIANT: while the assist is on for the selected text overlay, the chosen center
  (`mesh_geometry::centering_chosen_center_page_px`) equals the frame center. `reconcile_centering_frame`
  (once per frame, before `draw_entries`) creates the frame lazily, makes it FOLLOW a whole-layer move
  drag, and otherwise (re-render, rotation, kind switch, corner resize) keeps the frame and moves the
  LAYER back to a FIXED POINT (`centering_reconcile_target_center`: the target pre-clamped through the
  visibility limit `clamp_translation_within_visible`, strict-pixel snapping and the apply-step page /
  box clamp, then compared with the current center), so an unreachable target converges in one move and
  a move already there marks nothing. Meshes translate rigidly. Corner handles are hit-tested inside the
  selected overlay's own `ui.interact` (`centering_frame_drag`), because the body senses
  `click_and_drag` and egui would not award the drag to a later overlapping widget. Assist-driven moves
  DEFER their save. Off, the feature costs a flag mirror plus an early-returning reconcile call. Pure
  geometry in `tab/mesh_geometry.rs`, tested in `tab/tests.rs`.
- Raw input reads that remain here: the sticky-frame click (`click_in_selected_frame`) reads egui's
  primary click — hit-test glue assuming `typing.layer.select` stays on the left button.
*/

use super::*;
use super::doc_layers::{composite_step_tint, raster_composite_item, text_composite_item};

impl TypingTextOverlayLayer {
    /// Master per-page draw for the typing tab: draws every visible text/image
    /// overlay and raster layer of `view.page_idx`, runs their selection and
    /// drag/rotate/scale interaction, transform-mode overlays, and the
    /// centering assist, honoring the per-frame `policy` snapshot built by the
    /// canvas hook. Returns the scene-space quads of the drawn overlays; the
    /// hook stores them as per-page occluders that hide on-top bubbles and
    /// aside connector lines underneath overlays. GUI-thread only; called once
    /// per visible page per frame.
    ///
    /// Pointer gestures resolve through `input` (`InputFrame::gesture_for` with the declared layer
    /// targets, `tab/input.rs`); no key is read here — the selected-layer commands run once per
    /// frame before the canvas draws (`TypingTabState::run_input_frame`).
    pub(super) fn draw_page_overlays(
        &mut self,
        ui: &mut egui::Ui,
        view: PageView,
        policy: &TypingPageInteractionPolicy,
        input: &InputFrame,
    ) -> Vec<[Pos2; 4]> {
        // `ctx` comes from `ui.ctx()`; clone once (Arc-backed, cheap) and reborrow so the rest of the
        // body keeps its `ctx: &Context` shape while `ui` stays free to be borrowed mutably below.
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        // Unpack the per-page view transform and the interaction policy into the locals the body uses,
        // so the (large) body logic below is unchanged by the signature consolidation.
        let page_idx = view.page_idx;
        let image_rect = view.image_rect;
        let zoom = view.zoom;
        let mask_panel_open = policy.mask_panel_open;
        let eyedropper_blocks_focus_clear = policy.eyedropper_blocks_focus_clear;
        let auto_typing_settings = policy.auto_typing;
        let strict_pixel_movement = policy.strict_pixel_movement;
        let centering_assist_enabled = policy.centering.enabled;
        let centering_assist_kind = policy.centering.kind;
        let centering_show_center = policy.centering.show_center;
        // Keep the layer's mirror of the centering-assist state fresh for the re-render dispatch sites
        // reached from within this draw (Ctrl+wheel rotation, width drag, vector-transform, shape
        // variant) and for the reconciliation below.
        self.centering_assist_enabled = centering_assist_enabled;
        self.centering_assist_kind = centering_assist_kind;
        self.centering_show_center = centering_show_center;
        if self
            .selected_overlay_idx
            .is_some_and(|idx| idx >= self.overlays.len())
        {
            self.selected_overlay_idx = None;
        }
        if self
            .transform_mode_overlay_idx
            .is_some_and(|idx| idx >= self.overlays.len())
        {
            self.transform_mode_overlay_idx = None;
        }
        // Whenever transform mode is not active, drop the transient VECTOR working state (mesh + drag)
        // and reset the mode kind. Covers click-away/exit/loader-reset uniformly.
        if self.transform_mode_overlay_idx.is_none()
            && (self.transform_mode_kind != TypingTransformModeKind::Raster
                || self.vector_transform_mesh.is_some()
                || self.vector_transform_drag.is_some()
                || self.vector_transform_base.is_some()
                || self.vector_transform_base_rx.is_some())
        {
            self.exit_vector_transform_mode();
        }
        if self
            .drag_state
            .as_ref()
            .is_some_and(|state| state.overlay_idx >= self.overlays.len())
        {
            self.drag_state = None;
            self.drag_has_changes = false;
        }
        // A move session whose overlay no longer exists cannot be settled (there is nothing left to
        // read or persist), so drop it rather than leaving it pointing at a shifted layer.
        if self.move_session.as_ref().is_some_and(|session| {
            matches!(session.target, TypingLayerMoveTarget::Overlay(idx) if idx >= self.overlays.len())
        }) {
            self.move_session = None;
        }
        if self
            .width_resize_drag
            .is_some_and(|state| state.overlay_idx >= self.overlays.len())
        {
            self.width_resize_drag = None;
        }
        if self
            .centering_frame_drag
            .is_some_and(|state| state.overlay_idx >= self.overlays.len())
        {
            self.centering_frame_drag = None;
        }
        // One selection at a time across the two layer kinds: an overlay selection wins (overlay
        // interaction runs before the raster pass below; `select_raster` clears overlays directly).
        if self.selected_overlay_idx.is_some() {
            self.selected_raster_idx = None;
            self.selected_raster_page = None;
            self.transform_mode_raster_idx = None;
        }
        if mask_panel_open {
            if let Some(selected_idx) = self.selected_overlay_idx {
                let should_validate = self
                    .overlays
                    .get(selected_idx)
                    .is_some_and(|overlay| overlay.page_idx == page_idx);
                if should_validate
                    && self.enforce_overlay_visibility_limit(selected_idx, view, strict_pixel_movement)
                {
                    self.mark_overlay_geometry_changed(selected_idx, false);
                    // EDIT (visibility-limit clamp): deferred.
                    self.mark_placement_save_dirty();
                }
            }
            self.clear_selection();
        }

        // A layer drag ends with the pointer button that started its gesture (`layer_gesture_button`).
        if !self.layer_gesture_button_down(ctx) {
            if self.drag_state.is_some() && self.drag_has_changes {
                if let Some(state) = self.drag_state.as_ref() {
                    self.flush_overlay_texture_if_stale(state.overlay_idx);
                }
                self.settle_overlay_drag_undo();
                // EDIT (move/rotate drag released off-widget): deferred.
                self.mark_placement_save_dirty();
            }
            self.drag_state = None;
            self.drag_has_changes = false;
            // A width-resize drag persists per-frame (each `resize_selected_overlay_width` dispatches a
            // re-render + placement save), so on button-up there is nothing to commit — just clear it so
            // it can't get stuck if the widget's `drag_stopped` was never observed.
            self.width_resize_drag = None;
            // A centering-frame corner drag only mutates the transient frame (the reconciliation moves
            // and saves the layer), so on button-up there is nothing to commit — just clear it.
            self.centering_frame_drag = None;
            // Settle a vector-transform drag whose pointer was released off-widget (the in-method
            // `drag_stopped` path handles the normal on-widget release; whichever fires first wins via
            // the `take`).
            if let Some(drag) = self.vector_transform_drag.take()
                && drag.has_changes
            {
                self.settle_vector_transform(drag.overlay_idx, ctx);
            }
        }

        let clip_rect = ui.clip_rect().intersect(image_rect);
        if self.poll_auto_typing_job(ctx) {
            ctx.request_repaint();
        }
        if !clip_rect.is_positive() {
            return Vec::new();
        }
        // Ask for the read-only PS raster layers and unified Z bands of this page; the raster quads
        // are drawn interleaved with the text overlays (one ordered pass below) so a raster moved
        // above a text group in the PS editor renders on top. The first visit decodes them on the
        // background page loader, never here: until it lands the page draws without them (and,
        // on a migrated chapter, without its text, which comes from the same doc payload).
        self.request_page_residency(ctx, page_idx);
        let layout_editor_active = self.layout_editor.is_some();
        if !mask_panel_open && !layout_editor_active {
            // Centering assist: after the frame's input (the commands ran before the canvas drew),
            // keep the bound center on the frame center (create
            // the frame lazily; move the LAYER back for anchored changes; let the frame follow a
            // layer move-drag). Runs before `draw_entries` so an anchored re-render recenters lag-free.
            self.reconcile_centering_frame(ctx, view, strict_pixel_movement);
        }
        let mut adjusted_by_visibility_limit = false;
        for idx in 0..self.overlays.len() {
            let Some(overlay) = self.overlays.get(idx) else {
                continue;
            };
            if overlay.page_idx != page_idx {
                continue;
            }
            if self
                .drag_state
                .as_ref()
                .is_some_and(|state| state.overlay_idx == idx && state.page_idx == page_idx)
            {
                continue;
            }
            // An open move session runs the limit itself, as part of its own apply step.
            if self.layer_move_session_targets(TypingLayerMoveTarget::Overlay(idx), page_idx) {
                continue;
            }
            if self.enforce_overlay_visibility_limit(idx, view, strict_pixel_movement) {
                self.mark_overlay_geometry_changed(idx, false);
                adjusted_by_visibility_limit = true;
            }
        }
        if adjusted_by_visibility_limit {
            // EDIT (per-frame visibility-limit clamp of every overlay on the page): deferred. This ran
            // on any frame a clamp moved a layer, e.g. throughout a zoom gesture.
            self.mark_placement_save_dirty();
        }
        let painter = ui.painter().with_clip_rect(clip_rect);
        let mut needs_texture_upload = Vec::new();
        for (idx, overlay) in self.overlays.iter().enumerate() {
            if overlay.page_idx == page_idx
                && (overlay.texture.is_none() || overlay.display_texture_stale)
            {
                needs_texture_upload.push(idx);
            }
        }
        for idx in needs_texture_upload {
            self.queue_overlay_texture_upload(idx);
        }
        if !self.pending_upload_indices.is_empty() {
            ctx.request_repaint();
        }

        struct OverlayDrawEntry {
            idx: usize,
            bounds_rect: Rect,
            selection_bounds_rect: Rect,
            quad_scene: [Pos2; 4],
            mesh_scene: Vec<Pos2>,
            selection_mesh_scene: Vec<Pos2>,
            mesh_cols: usize,
            mesh_rows: usize,
            occluder_quads: Vec<[Pos2; 4]>,
            texture: egui::TextureHandle,
            render_width_px: Option<u32>,
        }

        let mut draw_entries: Vec<OverlayDrawEntry> = Vec::new();
        let current_frame = ui.ctx().cumulative_frame_nr();
        for idx in 0..self.overlays.len() {
            let Some(overlay) = self.overlays.get(idx) else {
                continue;
            };
            if overlay.page_idx != page_idx || overlay.texture.is_none() {
                continue;
            }
            if self.layout_editor.as_ref().is_some_and(|editor| {
                editor.mode == TypingLayoutEditorMode::Editing
                    && editor.overlay_idx == idx
                    && editor.page_idx == page_idx
            }) {
                continue;
            }
            let geometry = overlay_scene_geometry(overlay, view);
            if geometry.bounds_rect.width() <= 0.5 || geometry.bounds_rect.height() <= 0.5 {
                continue;
            }
            if !geometry.bounds_rect.intersects(clip_rect) {
                continue;
            }
            if let Some(overlay) = self.overlays.get_mut(idx) {
                overlay.last_texture_used_frame = current_frame;
            }
            let Some(overlay) = self.overlays.get(idx) else {
                continue;
            };
            let is_selected_text =
                self.selected_overlay_idx == Some(idx) && overlay.kind == TypingOverlayKind::Text;
            let render_width_px = if overlay.kind == TypingOverlayKind::Text {
                overlay.render_data_json.as_ref().map(|render_data| {
                    overlay_render_data_width_hint(
                        Some(render_data),
                        u32::try_from(overlay.size_px[0]).unwrap_or(u32::MAX),
                    )
                })
            } else {
                None
            };
            let selection_mesh_scene = overlay_grab_mesh_scene(
                &geometry.mesh_scene,
                geometry.mesh_cols,
                geometry.mesh_rows,
                is_selected_text,
            );
            let selection_bounds_rect = if is_selected_text {
                deform_mesh_bounds(&selection_mesh_scene)
            } else {
                geometry.bounds_rect
            };
            draw_entries.push(OverlayDrawEntry {
                idx,
                bounds_rect: geometry.bounds_rect,
                selection_bounds_rect,
                quad_scene: geometry.quad_scene,
                occluder_quads: build_mesh_occluder_quads(
                    &geometry.mesh_scene,
                    geometry.mesh_cols,
                    geometry.mesh_rows,
                ),
                mesh_scene: geometry.mesh_scene,
                selection_mesh_scene,
                mesh_cols: geometry.mesh_cols,
                mesh_rows: geometry.mesh_rows,
                texture: overlay.texture.as_ref().expect("checked above").clone(),
                render_width_px,
            });
        }

        // Bottom-to-top by the owner's composite plan (`ordering::composite_plan`): the top overlay draws
        // last (on top) AND registers its egui interaction last, so on an overlap the topmost overlay
        // wins the click — the same plan the raster/text unified hit-test and the fill pass below use, so
        // draw order == manual order == click order. An overlay the plan omits (its doc node hidden, or
        // inside a hidden / zero-opacity PS group) is dropped here: it is neither drawn, nor interactive,
        // nor an occluder. `draw_entries` was built in overlay-index order, which the plan's stable sort
        // keeps among equal ranks (the pre-plan tie rule).
        let draw_entries: Vec<OverlayDrawEntry> = {
            let overlay_indices: Vec<usize> = draw_entries.iter().map(|entry| entry.idx).collect();
            let plan = self.page_fill_plan(page_idx, &overlay_indices);
            let mut slots: Vec<Option<OverlayDrawEntry>> = draw_entries.into_iter().map(Some).collect();
            plan.iter()
                .filter_map(|step| match step.item {
                    MergedFillItem::Overlay(pos) => slots.get_mut(pos).and_then(Option::take),
                    MergedFillItem::Raster(_) => None,
                })
                .collect()
        };

        // A structural change (delete / duplicate) requested by this frame's interaction. It is
        // RECORDED here and APPLIED as the very last thing this function does — see the comment at the
        // apply site. Returning early instead (which is what these arms used to do) skipped the fill
        // pass below, so the page painted no text AND no raster layers for one frame: the "everything
        // blinks out on delete/duplicate" the user reported. Creation never blinked because it lands in
        // `poll_create_overlay_jobs` at frame start, outside the draw.
        #[derive(Debug, Clone, Copy)]
        enum PendingStructuralChange {
            Delete(usize),
            Duplicate(usize),
        }
        let mut pending_structural: Option<PendingStructuralChange> = None;

        if !draw_entries.is_empty() && !mask_panel_open && !layout_editor_active {
            let mut clicked_overlay_idx: Option<usize> = None;
            let mut pending_delete_overlay_idx: Option<usize> = None;
            let mut pending_duplicate_overlay_idx: Option<usize> = None;
            let mut pending_enter_layout_editor_idx: Option<usize> = None;
            // A select click that landed on a layer widget's bounding rect but on no part of the
            // layer: an empty-canvas click (the shared deselect decision, after the loop).
            let mut click_through = false;
            let popup_open_before = ui.ctx().any_popup_open();
            // Sticky-фокус: если клик пришёлся внутрь рамки уже выделенного оверлея,
            // фокус остаётся на нём, даже если сверху лежит перекрывающий оверлей или
            // растровый слой. Считаем это один раз по позиции клика и по grab-мешу
            // выделенного оверлея (та же область, что и `pointer_inside_grab_area`).
            let click_in_selected_frame = ui
                .input(|i| i.pointer.primary_clicked())
                .then(|| ui.input(|i| i.pointer.interact_pos()))
                .flatten()
                .zip(self.selected_overlay_idx)
                .is_some_and(|(pos, selected_idx)| {
                    draw_entries.iter().any(|entry| {
                        entry.idx == selected_idx
                            && deform_mesh_contains_point(
                                &entry.selection_mesh_scene,
                                entry.mesh_cols,
                                entry.mesh_rows,
                                pos,
                            )
                    })
                });
            // Sticky-фокус на ПЕРЕТАСКИВАНИИ (по позиции курсора, без клика): курсор находится
            // внутри grab-рамки уже выделенного оверлея. Тогда перекрывающий НЕвыделенный оверлей
            // регистрируется как click-only (см. ниже), и egui отдаёт drag выделенному оверлею.
            let pointer_in_selected_overlay_frame = ui
                .input(|i| i.pointer.latest_pos())
                .zip(self.selected_overlay_idx)
                .is_some_and(|(pos, selected_idx)| {
                    draw_entries.iter().any(|entry| {
                        entry.idx == selected_idx
                            && deform_mesh_contains_point(
                                &entry.selection_mesh_scene,
                                entry.mesh_cols,
                                entry.mesh_rows,
                                pos,
                            )
                    })
                });
            for entry in &draw_entries {
                // VECTOR transform mode owns this overlay's interaction in a dedicated pass
                // (`draw_vector_transform_overlay`), so skip the normal select/move/raster-deform
                // interaction here — the two transform kinds never share drag state.
                if self.transform_mode_overlay_idx == Some(entry.idx)
                    && self.transform_mode_kind == TypingTransformModeKind::Vector
                {
                    continue;
                }
                let is_transform_mode = self.transform_mode_overlay_idx == Some(entry.idx)
                    && self.transform_mode_kind == TypingTransformModeKind::Raster;
                let show_rotate_handle =
                    self.selected_overlay_idx == Some(entry.idx) && !is_transform_mode;
                let rotate_handle_with_corner = if show_rotate_handle {
                    Some(rotation_handle_scene_with_corner(
                        &entry.quad_scene,
                        image_rect,
                    ))
                } else {
                    None
                };
                // Width-guide end ticks are draggable to resize the layer's configured width. Shown only
                // when `show_rotate_handle` (selected overlay, outside raster-transform mode), and
                // `entry.render_width_px` is `Some` only for a TEXT overlay, so together this is
                // text-only. The tick positions mirror `draw_text_overlay_width_guide` exactly.
                let width_guide_ticks = if show_rotate_handle {
                    entry.render_width_px.and_then(|render_width_px| {
                        let overlay = self.overlays.get(entry.idx)?;
                        // Rotation-invariant source->screen scale (see `draw_text_overlay_width_guide`).
                        let display_scale = zoom * overlay.user_scale.max(0.01);
                        let half_width =
                            (render_width_px.max(1) as f32 * display_scale).max(1.0) * 0.5;
                        let center_x = entry.selection_bounds_rect.center().x;
                        let line_y =
                            entry.selection_bounds_rect.top() - TEXT_OVERLAY_WIDTH_GUIDE_GAP_PX;
                        Some((
                            Pos2::new(center_x - half_width, line_y),
                            Pos2::new(center_x + half_width, line_y),
                        ))
                    })
                } else {
                    None
                };
                // Centering-assist frame corners (scene px) for the SELECTED text overlay while assist is
                // on and not in raster transform mode. The corners can lie OUTSIDE the layer footprint
                // (the frame defaults 25% larger), so their handle rects are unioned into the overlay's
                // own `interact_rect` and hit-tested within the single overlay response — the same
                // in-file idiom as the rotation/width handles — rather than as separate later-registered
                // widgets (which egui would not award the drag over the body's own `click_and_drag`).
                let centering_corners_scene: Option<[(CenteringFrameCorner, Pos2); 4]> =
                    if is_transform_mode {
                        None
                    } else {
                        self.centering_corner_handles_scene(entry.idx, view)
                    };
                // The rotation handle YIELDS to the centering-frame corner handles: it is pushed
                // further out along its own corner->outward direction so the two handle sets never
                // overlap visually or contest the same pointer position.
                let rotate_handle_pos = rotate_handle_with_corner.map(|(corner, handle)| {
                    if let Some(corners) = &centering_corners_scene {
                        let obstacles: [Pos2; 4] = std::array::from_fn(|i| corners[i].1);
                        push_rotation_handle_clear(
                            corner,
                            handle,
                            &obstacles,
                            CENTERING_ROTATE_HANDLE_CLEARANCE_PX,
                        )
                    } else {
                        handle
                    }
                });
                let mut interact_rect = if is_transform_mode {
                    entry
                        .bounds_rect
                        .expand(TEXT_OVERLAY_TRANSFORM_HANDLE_RADIUS_PX * 2.0 + 2.0)
                } else if self.selected_overlay_idx == Some(entry.idx) {
                    entry.selection_bounds_rect
                } else {
                    entry.bounds_rect
                };
                if let Some(handle_pos) = rotate_handle_pos {
                    let handle_rect = Rect::from_center_size(
                        handle_pos,
                        Vec2::splat(TEXT_OVERLAY_ROTATE_HANDLE_RADIUS_PX * 4.0),
                    );
                    interact_rect = interact_rect.union(handle_rect);
                }
                if let Some((left_tick, right_tick)) = width_guide_ticks {
                    let tick_size = Vec2::splat(TEXT_OVERLAY_WIDTH_GUIDE_HANDLE_RADIUS_PX * 2.0);
                    interact_rect = interact_rect
                        .union(Rect::from_center_size(left_tick, tick_size))
                        .union(Rect::from_center_size(right_tick, tick_size));
                }
                if let Some(corners) = centering_corners_scene {
                    let handle_size = Vec2::splat(CENTERING_FRAME_HANDLE_HIT_RADIUS_PX * 2.0);
                    for (_, pos) in corners {
                        interact_rect =
                            interact_rect.union(Rect::from_center_size(pos, handle_size));
                    }
                }
                // Если курсор внутри рамки уже выделенного оверлея, перекрывающий НЕвыделенный
                // оверлей не должен перехватывать DRAG: регистрируем его click-only, чтобы egui
                // отдал drag выделенному оверлею (его виджет sense'ит click_and_drag). Клик
                // (нажал-отпустил) по-прежнему попадает сюда и переселектит — см. блок
                // sticky-фокуса по `click_in_selected_frame`.
                // Тот же приём для ВЕКТОРНОЙ трансформации: её ручки живут в отдельном пассе
                // (`draw_vector_transform_overlay`, регистрируется ПОСЛЕ этого цикла), а ручки по
                // углам сетки лежат вне полигона оверлея, поэтому `pointer_in_selected_overlay_frame`
                // там ложно false. egui НЕ отдаёт drag позже зарегистрированному перекрывающему
                // виджету, если более ранний тоже sense'ит drag, — поэтому пока активна векторная
                // трансформация, все ОСТАЛЬНЫЕ оверлеи (сам трансформируемый уже пропущен `continue`
                // выше) регистрируем click-only, чтобы drag достался виджету ручек.
                let vector_transform_active = self.transform_mode_overlay_idx.is_some()
                    && self.transform_mode_kind == TypingTransformModeKind::Vector;
                let sense = if vector_transform_active
                    || (pointer_in_selected_overlay_frame
                        && self.selected_overlay_idx != Some(entry.idx))
                {
                    Sense::click()
                } else {
                    Sense::click_and_drag()
                };
                let response = ui.interact(
                    interact_rect,
                    Id::new(("typing_text_overlay", entry.idx)),
                    sense,
                );
                let pointer_pos = response.interact_pointer_pos();
                let pointer_inside_visual = pointer_pos.is_some_and(|pos| {
                    deform_mesh_contains_point(
                        &entry.mesh_scene,
                        entry.mesh_cols,
                        entry.mesh_rows,
                        pos,
                    )
                });
                let pointer_inside_grab_area = pointer_pos.is_some_and(|pos| {
                    let hit_mesh = if self.selected_overlay_idx == Some(entry.idx) {
                        &entry.selection_mesh_scene
                    } else {
                        &entry.mesh_scene
                    };
                    deform_mesh_contains_point(hit_mesh, entry.mesh_cols, entry.mesh_rows, pos)
                });
                let pointer_on_handle = pointer_pos.and_then(|pos| {
                    if !is_transform_mode || !self.deform_mode.is_handle_mode() {
                        return None;
                    }
                    match self.deform_mode {
                        TypingDeformMode::Perspective => {
                            hit_test_transform_handle(pos, &entry.quad_scene)
                        }
                        TypingDeformMode::Bend => hit_test_bend_handle(
                            pos,
                            &entry.mesh_scene,
                            entry.mesh_cols,
                            entry.mesh_rows,
                        ),
                        TypingDeformMode::Frame => hit_test_frame_handle(
                            pos,
                            &entry.mesh_scene,
                            entry.mesh_cols,
                            entry.mesh_rows,
                            self.frame_handle_side_points,
                        ),
                        TypingDeformMode::Grid => hit_test_grid_handle(
                            pos,
                            &entry.mesh_scene,
                            entry.mesh_cols,
                            entry.mesh_rows,
                            self.frame_handle_side_points,
                        ),
                        _ => None,
                    }
                });
                let pointer_on_rotate_handle =
                    pointer_pos
                        .zip(rotate_handle_pos)
                        .is_some_and(|(pointer, handle)| {
                            pointer.distance(handle) <= TEXT_OVERLAY_ROTATE_HANDLE_RADIUS_PX * 2.0
                        });
                // `Some(true)` -> right tick hit, `Some(false)` -> left tick, `None` -> neither.
                let pointer_on_width_handle = pointer_pos.zip(width_guide_ticks).and_then(
                    |(pointer, (left_tick, right_tick))| {
                        let radius = TEXT_OVERLAY_WIDTH_GUIDE_HANDLE_RADIUS_PX;
                        if pointer.distance(right_tick) <= radius {
                            Some(true)
                        } else if pointer.distance(left_tick) <= radius {
                            Some(false)
                        } else {
                            None
                        }
                    },
                );
                // Centering-frame corner under the pointer, if any (nearest within the hit radius).
                let pointer_on_centering_handle =
                    pointer_pos.zip(centering_corners_scene).and_then(|(pointer, corners)| {
                        corners.iter().find_map(|(corner, pos)| {
                            (pointer.distance(*pos) <= CENTERING_FRAME_HANDLE_HIT_RADIUS_PX)
                                .then_some(*corner)
                        })
                    });
                let pointer_targets_overlay = pointer_inside_grab_area
                    || pointer_on_handle.is_some()
                    || pointer_on_rotate_handle
                    || pointer_on_width_handle.is_some()
                    || pointer_on_centering_handle.is_some();
                // Show the horizontal-resize cursor while HOVERING a width tick, or while actively
                // dragging one. Hover uses `response.hover_pos()` (set on plain mouse-over), NOT
                // `interact_pointer_pos()` above (which is `Some` only during an active click/drag, so it
                // would flip the cursor only after pressing).
                let width_resize_active = self
                    .width_resize_drag
                    .is_some_and(|state| state.overlay_idx == entry.idx);
                let hover_on_width_handle = response.hover_pos().zip(width_guide_ticks).is_some_and(
                    |(pointer, (left_tick, right_tick))| {
                        let radius = TEXT_OVERLAY_WIDTH_GUIDE_HANDLE_RADIUS_PX;
                        pointer.distance(left_tick) <= radius
                            || pointer.distance(right_tick) <= radius
                    },
                );
                if hover_on_width_handle || width_resize_active {
                    ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                }

                // The layer's targets under the pointer, highest priority first in meaning (the
                // declared priorities in `tab/input.rs` order them; only hit ones compete).
                let brush_hit = is_transform_mode && self.deform_mode.is_brush_mode() && pointer_inside_visual;
                let candidates = [
                    (input::TARGET_CENTERING_CORNER, pointer_on_centering_handle.is_some()),
                    (input::TARGET_WIDTH_TICK, pointer_on_width_handle.is_some()),
                    (input::TARGET_DEFORM_HANDLE, pointer_on_handle.is_some()),
                    (input::TARGET_BRUSH, brush_hit),
                    (input::TARGET_ROTATE_HANDLE, pointer_on_rotate_handle),
                    (input::TARGET_BODY, pointer_inside_grab_area),
                ];
                let select_clicked = input
                    .gesture_for(&response, &[(input::TARGET_BODY, true)])
                    .is_some_and(|hit| hit.action == input::LAYER_SELECT && hit.phase == HitPhase::Clicked);
                if select_clicked && pointer_targets_overlay {
                    // Не перехватываем фокус перекрывающим оверлеем, если клик попал
                    // в рамку уже выделенного (нижнего) оверлея — фокус удержит
                    // блок sticky-фокуса после цикла.
                    if !(click_in_selected_frame && self.selected_overlay_idx != Some(entry.idx)) {
                        clicked_overlay_idx = Some(entry.idx);
                        self.selected_overlay_idx = Some(entry.idx);
                        self.primary_pointer_targets_overlay_this_frame = true;
                    }
                } else if select_clicked {
                    click_through = true;
                }
                // A finger long-press lifted on this layer (`touch_layers.rs`, hit-tested there with
                // the grab rule): the same side effects as the menu gesture below, then the same
                // menu, anchored at the press point.
                let touch_menu_at = self.open_touch_layer_menu(ui.ctx(), entry.idx, page_idx);
                // `None`: a secondary click the menu binding does not own — no popup this frame.
                let layer_menu = input::layer_menu_popup(input, &response, pointer_inside_visual || pointer_inside_grab_area, touch_menu_at);
                if layer_menu.as_ref().is_some_and(|(opened, _)| *opened) && pointer_inside_visual {
                    self.selected_overlay_idx = Some(entry.idx);
                    if let Some(origin) = pointer_pos {
                        self.start_shape_variant_preview_if_available(ui.ctx(), entry.idx, origin);
                    }
                }

                // Vector-transform menu availability for this overlay: `Some(true)` = text overlay
                // whose layout mode allows the vector warp; `Some(false)` = text overlay whose layout
                // mode disallows it (disabled + tooltip); `None` = image overlay (item hidden).
                let vector_menu_state = self.overlays.get(entry.idx).and_then(|overlay| {
                    (overlay.kind == TypingOverlayKind::Text).then(|| {
                        vector_transform_allowed_for_layout_mode(overlay_text_layout_mode(
                            overlay.render_data_json.as_ref(),
                        ))
                    })
                });
                // The one layer-menu path (`input::layer_menu_popup`): the menu gesture or a finger.
                if let Some((_, menu_popup)) = layer_menu {
                    menu_popup.show(|menu_ui| {
                        if self.selected_overlay_idx != Some(entry.idx) {
                            menu_ui.label(tf!("typing.canvas.select_overlay_binding_hint", binding = self.input_labels.layer_select.as_str()));
                            return;
                        }
                        if self
                            .shape_variant_preview
                            .as_ref()
                            .is_none_or(|state| state.overlay_idx != entry.idx)
                        {
                            let origin = menu_ui
                                .ctx()
                                .pointer_latest_pos()
                                .unwrap_or_else(|| menu_ui.min_rect().left_top());
                            self.start_shape_variant_preview_if_available(
                                menu_ui.ctx(),
                                entry.idx,
                                origin,
                            );
                        }
                        if menu_ui
                            .button(t!("typing.context_menu.enter_layout_edit_mode"))
                            .clicked()
                        {
                            pending_enter_layout_editor_idx = Some(entry.idx);
                            menu_ui.close();
                        }
                        menu_ui.separator();
                        // Own deform and a warp-enabled transformation-layer binding are mutually
                        // exclusive: both transform modes are offered disabled, with the reason.
                        let own_transform_blocked = Self::own_transform_blocked(self.overlay_binding(entry.idx));
                        if !is_transform_mode && own_transform_blocked {
                            transform_layer::draw_blocked_transform_mode_items(menu_ui, vector_menu_state.is_some());
                        } else if !is_transform_mode {
                            if menu_ui
                                .button(t!("typing.context_menu.enter_transform_mode_raster"))
                                .clicked()
                            {
                                if self.ensure_overlay_deform_mesh(entry.idx, view) {
                                    ms_log::trace_log!(
                                        cat::TYPING,
                                        "overlay_transform_mode enter idx={} kind=raster",
                                        entry.idx
                                    );
                                    self.transform_mode_overlay_idx = Some(entry.idx);
                                    // Raster transform edits the runtime deform mesh; ensure no vector
                                    // working state lingers.
                                    self.exit_vector_transform_mode();
                                    self.deform_mode = TypingDeformMode::Perspective;
                                    self.drag_state = None;
                                }
                                menu_ui.close();
                            }
                            // Vector transform is TEXT-only and only for layouts that compose with the
                            // post-layout warp (Normal / Shape / CustomVectorLines). Image overlays hide
                            // it; Formula / CustomRasterLines show it disabled with a tooltip.
                            match vector_menu_state {
                                Some(true) => {
                                    if menu_ui
                                        .button(t!("typing.context_menu.enter_transform_mode_vector"))
                                        .clicked()
                                    {
                                        ms_log::trace_log!(
                                            cat::TYPING,
                                            "overlay_transform_mode enter idx={} kind=vector",
                                            entry.idx
                                        );
                                        self.selected_overlay_idx = Some(entry.idx);
                                        self.transform_mode_overlay_idx = Some(entry.idx);
                                        self.transform_mode_kind = TypingTransformModeKind::Vector;
                                        self.deform_mode = TypingDeformMode::Perspective;
                                        self.drag_state = None;
                                        self.seed_vector_transform_mesh(entry.idx, view);
                                        menu_ui.close();
                                    }
                                }
                                Some(false) => {
                                    menu_ui
                                        .add_enabled(
                                            false,
                                            egui::Button::new(
                                                t!("typing.context_menu.enter_transform_mode_vector"),
                                            ),
                                        )
                                        .on_disabled_hover_text(t!("typing.context_menu.layout_not_supported"));
                                }
                                None => {}
                            }
                        } else {
                            if menu_ui
                                .button(t!("typing.context_menu.exit_transform_mode_raster"))
                                .clicked()
                            {
                                ms_log::trace_log!(
                                    cat::TYPING,
                                    "overlay_transform_mode exit idx={}",
                                    entry.idx
                                );
                                if self.transform_mode_overlay_idx == Some(entry.idx) {
                                    self.transform_mode_overlay_idx = None;
                                }
                                self.drag_state = None;
                                self.drag_has_changes = false;
                                menu_ui.close();
                            }
                            if menu_ui
                                .button(t!("typing.context_menu.reset_transform_raster"))
                                .clicked()
                            {
                                ms_log::trace_log!(
                                    cat::TYPING,
                                    "overlay_transform_reset idx={}",
                                    entry.idx
                                );
                                self.reset_overlay_deform_recorded(entry.idx);
                                self.mark_overlay_geometry_changed(entry.idx, false);
                                // EDIT (reset raster transform from the context menu): deferred.
                                self.mark_placement_save_dirty();
                                self.drag_state = None;
                                self.drag_has_changes = false;
                                menu_ui.close();
                            }
                        }
                        menu_ui.separator();
                        if let Some(overlay) = self.overlays.get(entry.idx) {
                            let toggle_label = if overlay.mask_clip_enabled {
                                t!("typing.context_menu.disable_mask_clip")
                            } else {
                                t!("typing.context_menu.enable_mask_clip")
                            };
                            if menu_ui.button(toggle_label).clicked() {
                                self.toggle_overlay_mask_clip_recorded(entry.idx);
                                menu_ui.close();
                            }
                        }
                        if self.draw_warp_menu_item(menu_ui, page_idx, transform_layer::BoundLayerRef::Overlay(entry.idx)) {
                            menu_ui.close();
                        }
                        menu_ui.separator();
                        {
                            // ▲ / ▼ move the overlay one step in the unified Z order (text + raster
                            // interleaved, shared with the PS editor). No more per-overlay text-group
                            // number — order is the shared layer stack.
                            let mut move_z_up: Option<bool> = None;
                            menu_ui.horizontal(|row| {
                                row.label(t!("typing.context_menu.order"));
                                if row.button("▲").clicked() {
                                    move_z_up = Some(true);
                                }
                                if row.button("▼").clicked() {
                                    move_z_up = Some(false);
                                }
                            });
                            if let Some(up) = move_z_up {
                                self.move_overlay_in_unified_z(page_idx, entry.idx, up);
                            }
                        }
                        menu_ui.separator();
                        // Duplication is TEXT-only: an image overlay is a placed PNG whose file lifecycle
                        // `duplicate_overlay` does not own, so the item is HIDDEN for it rather than shown
                        // disabled. The `&&` short-circuits, so the button is not added at all.
                        if self
                            .overlays
                            .get(entry.idx)
                            .is_some_and(|overlay| overlay.kind == TypingOverlayKind::Text)
                            && menu_ui
                                .button(t!("typing.context_menu.duplicate_overlay"))
                                .clicked()
                        {
                            pending_duplicate_overlay_idx = Some(entry.idx);
                            menu_ui.close();
                        }
                        if menu_ui.button(t!("typing.context_menu.delete_overlay")).clicked() {
                            pending_delete_overlay_idx = Some(entry.idx);
                            menu_ui.close();
                        }
                        self.update_shape_variant_preview_menu_rect(entry.idx, menu_ui.min_rect());
                    });
                }

                // Which layer gesture a drag that starts here drives: the bound button and chord of
                // the press, the hit target of highest priority (a drag with another button, or
                // none bound, drives nothing).
                let drag_hit = input
                    .gesture_for(&response, &candidates)
                    .filter(|hit| hit.phase == HitPhase::DragStarted);
                if let Some(drag_hit) = drag_hit {
                    self.primary_pointer_targets_overlay_this_frame = true;
                    self.begin_layer_gesture(drag_hit.button);
                    if let Some(pointer_pos) = pointer_pos {
                        // A centering-frame corner starts a frame-resize drag (mutates the transient
                        // frame; the reconciliation moves+saves the layer), NOT a placement drag.
                        if drag_hit.action == input::LAYER_RESIZE_CENTERING
                            && let Some(corner) = pointer_on_centering_handle
                        {
                            self.selected_overlay_idx = Some(entry.idx);
                            let frame_and_angle = self.overlays.get(entry.idx).and_then(|overlay| {
                                overlay.centering_frame.map(|frame| {
                                    let total_angle_deg = overlay.angle_deg
                                        + overlay_render_data_global_rotation_deg(
                                            overlay.render_data_json.as_ref(),
                                        );
                                    (frame, total_angle_deg)
                                })
                            });
                            if let Some((frame, total_angle_deg)) = frame_and_angle {
                                self.centering_frame_drag = Some(TypingCenteringFrameDragState {
                                    overlay_idx: entry.idx,
                                    page_idx,
                                    corner,
                                    start_frame: frame,
                                    total_angle_deg,
                                });
                            }
                            continue;
                        }
                        // A width-guide tick starts a width-resize drag (param edit + re-render), NOT a
                        // placement drag, so set that state and skip the placement drag setup.
                        if drag_hit.action == input::LAYER_SET_WIDTH
                            && let Some(right) = pointer_on_width_handle
                        {
                            self.selected_overlay_idx = Some(entry.idx);
                            self.width_resize_drag = Some(WidthResizeDragState {
                                overlay_idx: entry.idx,
                                page_idx,
                                pointer_start_x: pointer_pos.x,
                                start_width_px: entry.render_width_px.unwrap_or(0),
                                right,
                            });
                            continue;
                        }
                        let Some((start_angle_deg, has_mesh, start_mesh)) =
                            self.overlays.get(entry.idx).map(|overlay| {
                                (
                                    overlay.angle_deg,
                                    // Only an OWN mesh is rotated as points; a transformation-layer
                                    // binding's mesh follows the angle (re-materialized live).
                                    overlay.deform_mesh.is_some() && !transform_layer::warp_active(overlay.surface_binding.as_ref()),
                                    overlay.deform_mesh.clone().unwrap_or_else(|| {
                                        default_overlay_quad_mesh(overlay, view)
                                    }),
                                )
                            })
                        else {
                            continue;
                        };

                        ms_log::trace_log!(
                            cat::INPUT,
                            "overlay_drag_begin owner={} idx={} selected_was={:?} reason=drag_started",
                            if self.selected_overlay_idx == Some(entry.idx) {
                                "selected"
                            } else {
                                "reselect"
                            },
                            entry.idx,
                            self.selected_overlay_idx
                        );
                        self.selected_overlay_idx = Some(entry.idx);
                        let start_mesh_scene = scene_mesh_points(&start_mesh, view);
                        let start_center_scene = deform_mesh_center_scene(&start_mesh_scene);
                        let start_pointer_angle_rad =
                            pointer_angle_rad(start_center_scene, pointer_pos);

                        if self.transform_mode_overlay_idx == Some(entry.idx) {
                            let _ = self.ensure_overlay_deform_mesh(entry.idx, view);
                            if let Some(current_mesh) = self
                                .overlays
                                .get(entry.idx)
                                .and_then(|overlay| overlay.deform_mesh.clone())
                            {
                                // A handle or brush edits the mesh's SHAPE and keeps `drag_state`;
                                // anything else in raster transform mode is a whole-layer MOVE and
                                // goes to the shared move session.
                                let deform_mode = if drag_hit.action == input::LAYER_DEFORM
                                    && let Some(handle_idx) = pointer_on_handle
                                {
                                    match self.deform_mode {
                                        TypingDeformMode::Perspective => {
                                            Some(TypingOverlayDragMode::PerspectiveHandle(handle_idx))
                                        }
                                        TypingDeformMode::Bend => {
                                            Some(TypingOverlayDragMode::BendHandle(handle_idx))
                                        }
                                        TypingDeformMode::Frame => {
                                            Some(TypingOverlayDragMode::FrameHandle(handle_idx))
                                        }
                                        TypingDeformMode::Grid => {
                                            Some(TypingOverlayDragMode::GridHandle(handle_idx))
                                        }
                                        // Brush modes own no discrete handles, so a handle hit under
                                        // one of them is not a handle drag: it falls through to the
                                        // whole-layer move below.
                                        TypingDeformMode::Bulge
                                        | TypingDeformMode::Pinch
                                        | TypingDeformMode::Push
                                        | TypingDeformMode::Twirl
                                        | TypingDeformMode::Restore
                                        | TypingDeformMode::Smooth
                                        | TypingDeformMode::Stretch
                                        | TypingDeformMode::Fold => None,
                                    }
                                } else if drag_hit.action == input::LAYER_DEFORM_BRUSH {
                                    Some(TypingOverlayDragMode::BrushStroke(self.deform_mode))
                                } else {
                                    None
                                };
                                match deform_mode {
                                    Some(mode) => {
                                        ms_log::trace_log!(
                                            cat::INPUT,
                                            "overlay_drag_begin transform=true idx={} page={} mode={:?} deform_mode={:?}",
                                            entry.idx,
                                            page_idx,
                                            mode,
                                            self.deform_mode
                                        );
                                        self.drag_state = Some(TypingOverlayDragState {
                                            overlay_idx: entry.idx,
                                            page_idx,
                                            pointer_start_scene: pointer_pos,
                                            mode,
                                            start_has_mesh: has_mesh,
                                            start_angle_deg,
                                            start_pointer_angle_rad,
                                            start_mesh: current_mesh,
                                            undo_before: self.overlay_undo_geometry(entry.idx),
                                        });
                                        self.drag_has_changes = false;
                                    }
                                    None => {
                                        ms_log::trace_log!(
                                            cat::INPUT,
                                            "overlay_move_begin transform=true idx={} page={}",
                                            entry.idx,
                                            page_idx
                                        );
                                        // `false` = the overlay's geometry could not be
                                        // snapshotted; no session opens, so the press simply does
                                        // not become a drag (nothing is left half-started).
                                        if !self.begin_layer_move(
                                            TypingLayerMoveTarget::Overlay(entry.idx),
                                            page_idx,
                                            TypingLayerMoveSource::Pointer,
                                            Some(pointer_pos),
                                            view,
                                        ) {
                                            ms_log::trace_log!(
                                                cat::INPUT,
                                                "overlay_move_begin_failed transform=true idx={} page={}",
                                                entry.idx,
                                                page_idx
                                            );
                                        }
                                    }
                                }
                                continue;
                            }
                        }

                        if drag_hit.action == input::LAYER_ROTATE_DRAG {
                            ms_log::trace_log!(
                                cat::INPUT,
                                "overlay_drag_begin transform=false idx={} page={} mode=Rotate",
                                entry.idx,
                                page_idx
                            );
                            self.drag_state = Some(TypingOverlayDragState {
                                overlay_idx: entry.idx,
                                page_idx,
                                pointer_start_scene: pointer_pos,
                                mode: TypingOverlayDragMode::Rotate,
                                start_has_mesh: has_mesh,
                                start_angle_deg,
                                start_pointer_angle_rad,
                                start_mesh,
                                undo_before: self.overlay_undo_geometry(entry.idx),
                            });
                            self.drag_has_changes = false;
                        } else {
                            // Whole-layer move (with or without a deform mesh): one shared primitive,
                            // which also owns the whole-pixel snap — bound to the first DISPLACEMENT,
                            // so a bare click no longer moves or dirties the layer.
                            ms_log::trace_log!(
                                cat::INPUT,
                                "overlay_move_begin transform=false idx={} page={}",
                                entry.idx,
                                page_idx
                            );
                            // `false` = the overlay's geometry could not be snapshotted; no session
                            // opens, so the press simply does not become a drag.
                            if !self.begin_layer_move(
                                TypingLayerMoveTarget::Overlay(entry.idx),
                                page_idx,
                                TypingLayerMoveSource::Pointer,
                                Some(pointer_pos),
                                view,
                            ) {
                                ms_log::trace_log!(
                                    cat::INPUT,
                                    "overlay_move_begin_failed transform=false idx={} page={}",
                                    entry.idx,
                                    page_idx
                                );
                            }
                        }
                    }
                }

                // Centering-frame corner drag: resize the transient frame (opposite corner fixed). The
                // per-frame reconciliation (anchored branch) then moves + saves the LAYER onto the new
                // frame center, so this handler never mutates the overlay transform itself. Separate
                // state field, so it runs BEFORE the placement `dragged()` handler.
                if let Some(state) = self.centering_frame_drag
                    && state.overlay_idx == entry.idx
                    && state.page_idx == page_idx
                {
                    self.primary_pointer_targets_overlay_this_frame = true;
                    if response.dragged()
                        && let Some(pointer_pos) = pointer_pos
                    {
                        let pointer_page = page_px_from_scene(image_rect, zoom, pointer_pos);
                        let (center, half) = centering_frame_corner_drag(
                            state.start_frame.center_page_px,
                            state.start_frame.half_size_page_px,
                            state.corner,
                            pointer_page,
                            state.total_angle_deg,
                            CENTERING_FRAME_MIN_HALF_SIZE_PX,
                        );
                        let mut frame_changed = false;
                        if let Some(overlay) = self.overlays.get_mut(entry.idx) {
                            let next = CenteringFrame {
                                center_page_px: center,
                                half_size_page_px: half,
                            };
                            // The frame is persisted (schema v4), so a corner resize that moves NO
                            // layer must still mark the placement dirty — otherwise it would never be
                            // written. Equality-guarded: a drag frame where the pointer produced the
                            // same rectangle must not schedule a redundant `layers.json` rewrite.
                            frame_changed = overlay.centering_frame != Some(next);
                            overlay.centering_frame = Some(next);
                        }
                        if frame_changed {
                            // EDIT (centering-frame resize): deferred, like every other placement edit.
                            self.mark_placement_save_dirty();
                        }
                        ctx.request_repaint();
                    }
                    if response.drag_stopped() {
                        self.centering_frame_drag = None;
                    }
                    continue;
                }

                // Width-resize drag: change the layer's configured width_px and re-render (latest-wins).
                // Runs BEFORE the placement `dragged()` handler below, whose `drag_state.take()` would
                // otherwise `continue` past this block (width resize uses a separate state field).
                if let Some(state) = self.width_resize_drag
                    && state.overlay_idx == entry.idx
                    && state.page_idx == page_idx
                {
                    self.primary_pointer_targets_overlay_this_frame = true;
                    if response.dragged()
                        && let Some(pointer_pos) = pointer_pos
                    {
                        let display_scale = self
                            .overlays
                            .get(entry.idx)
                            .map_or(zoom, |overlay| zoom * overlay.user_scale.max(0.01));
                        let new_width = width_from_guide_drag(
                            state.start_width_px,
                            state.right,
                            pointer_pos.x - state.pointer_start_x,
                            display_scale,
                        );
                        self.resize_selected_overlay_width(entry.idx, new_width, ctx);
                    }
                    if response.drag_stopped() {
                        self.width_resize_drag = None;
                    }
                    continue;
                }

                if response.dragged() {
                    // A whole-layer MOVE is driven by the shared move session, not `drag_state`:
                    // check it FIRST, since the two never coexist for the same overlay.
                    if self.layer_move_session_targets(
                        TypingLayerMoveTarget::Overlay(entry.idx),
                        page_idx,
                    ) {
                        if let Some(pointer_pos) = pointer_pos {
                            self.drive_pointer_layer_move(
                                TypingLayerMoveTarget::Overlay(entry.idx),
                                page_idx,
                                pointer_pos,
                                view,
                                strict_pixel_movement,
                            );
                        }
                        continue;
                    }
                    let Some(mut state) = self.drag_state.take() else {
                        continue;
                    };
                    if state.overlay_idx != entry.idx || state.page_idx != page_idx {
                        self.drag_state = Some(state);
                        continue;
                    }
                    let Some(pointer_pos) = pointer_pos else {
                        self.drag_state = Some(state);
                        continue;
                    };

                    let page_size = page_size_from_image_rect(image_rect, zoom);
                    let raw_delta_page_px = [
                        (pointer_pos.x - state.pointer_start_scene.x) / zoom.max(f32::EPSILON),
                        (pointer_pos.y - state.pointer_start_scene.y) / zoom.max(f32::EPSILON),
                    ];
                    // Every mode left here is a NON-move gesture, so the drag delta is used raw (the
                    // whole-pixel quantization belongs to the move session).
                    let delta_page_px = raw_delta_page_px;
                    let mut overlay_changed = false;
                    if let Some(overlay) = self.overlays.get_mut(entry.idx) {
                        let prev_center_page_px = overlay.center_page_px;
                        let prev_angle = overlay.angle_deg;
                        let prev_mesh = overlay.deform_mesh.clone();
                        match state.mode {
                            // UNREACHABLE in practice, kept only so this match stays exhaustive over
                            // the project's own enum (CLAUDE.md §17 — no catch-all arm): `MoveMesh`
                            // is produced solely by `vector_transform.rs`, which drives it through
                            // its own `vector_transform_drag` state and never through `drag_state`.
                            TypingOverlayDragMode::MoveMesh => {}
                            TypingOverlayDragMode::PerspectiveHandle(handle_idx) => {
                                if handle_idx < 4 {
                                    overlay.deform_mesh = Some(apply_perspective_corner_drag(
                                        &state.start_mesh,
                                        handle_idx,
                                        delta_page_px,
                                        page_size,
                                    ));
                                    sync_overlay_center_from_deform_mesh(overlay, page_size);
                                }
                            }
                            TypingOverlayDragMode::BendHandle(handle_idx) => {
                                if handle_idx < bend_handle_count() {
                                    overlay.deform_mesh = Some(apply_bend_handle_drag(
                                        &state.start_mesh,
                                        handle_idx,
                                        delta_page_px,
                                        page_size,
                                    ));
                                    sync_overlay_center_from_deform_mesh(overlay, page_size);
                                }
                            }
                            TypingOverlayDragMode::FrameHandle(handle_idx) => {
                                if handle_idx < frame_handle_count(self.frame_handle_side_points) {
                                    overlay.deform_mesh = Some(apply_sampled_handle_drag(
                                        &state.start_mesh,
                                        SampledHandleMode::Frame,
                                        self.frame_handle_side_points,
                                        handle_idx,
                                        self.pull_neighbor_handles,
                                        delta_page_px,
                                        page_size,
                                    ));
                                    sync_overlay_center_from_deform_mesh(overlay, page_size);
                                }
                            }
                            TypingOverlayDragMode::GridHandle(handle_idx) => {
                                if handle_idx < grid_handle_count(self.frame_handle_side_points) {
                                    overlay.deform_mesh = Some(apply_sampled_handle_drag(
                                        &state.start_mesh,
                                        SampledHandleMode::Grid,
                                        self.frame_handle_side_points,
                                        handle_idx,
                                        self.pull_neighbor_handles,
                                        delta_page_px,
                                        page_size,
                                    ));
                                    sync_overlay_center_from_deform_mesh(overlay, page_size);
                                }
                            }
                            TypingOverlayDragMode::BrushStroke(mode) => {
                                let default_mesh =
                                    default_overlay_deform_mesh(overlay, view);
                                overlay.deform_mesh = Some(apply_brush_deform_drag(
                                    mode,
                                    &state.start_mesh,
                                    &default_mesh,
                                    state.pointer_start_scene,
                                    pointer_pos,
                                    view,
                                    &self.deform_tool_settings,
                                ));
                                sync_overlay_center_from_deform_mesh(overlay, page_size);
                            }
                            TypingOverlayDragMode::Rotate => {
                                let start_mesh_scene =
                                    scene_mesh_points(&state.start_mesh, view);
                                let center_scene = deform_mesh_center_scene(&start_mesh_scene);
                                let current_angle = pointer_angle_rad(center_scene, pointer_pos);
                                let delta_angle = normalize_angle_rad(
                                    current_angle - state.start_pointer_angle_rad,
                                );
                                if state.start_has_mesh {
                                    let rotated_scene = rotate_mesh_scene(
                                        &start_mesh_scene,
                                        center_scene,
                                        delta_angle,
                                    );
                                    let rotated_uv = rotated_scene
                                        .into_iter()
                                        .map(|scene| page_px_from_scene(image_rect, zoom, scene))
                                        .collect::<Vec<_>>();
                                    overlay.deform_mesh = TypingOverlayDeformMesh::new(
                                        state.start_mesh.cols,
                                        state.start_mesh.rows,
                                        rotated_uv,
                                        page_size,
                                    );
                                    sync_overlay_center_from_deform_mesh(overlay, page_size);
                                } else {
                                    overlay.angle_deg = normalize_angle_deg(
                                        state.start_angle_deg + delta_angle.to_degrees(),
                                    );
                                }
                            }
                        }
                        if overlay.center_page_px != prev_center_page_px
                            || (overlay.angle_deg - prev_angle).abs() > 1e-4
                            || overlay.deform_mesh != prev_mesh
                        {
                            self.drag_has_changes = true;
                            overlay_changed = true;
                        }
                    }
                    if self.enforce_overlay_visibility_limit(entry.idx, view, strict_pixel_movement)
                    {
                        self.drag_has_changes = true;
                        overlay_changed = true;
                    }
                    if overlay_changed {
                        self.mark_overlay_geometry_changed(entry.idx, true);
                    }
                    // A brush stroke ACCUMULATES: re-anchor the start state to what was just
                    // committed so the next frame's displacement stacks on it.
                    let brush_continue =
                        matches!(state.mode, TypingOverlayDragMode::BrushStroke(_));
                    if brush_continue
                        && let Some(overlay) = self.overlays.get(entry.idx)
                    {
                        state.page_idx = overlay.page_idx;
                        state.pointer_start_scene = pointer_pos;
                        state.start_angle_deg = overlay.angle_deg;
                        if let Some(mesh) = overlay.deform_mesh.clone() {
                            state.start_mesh = mesh;
                        }
                    }
                    self.drag_state = Some(state);
                }

                if response.drag_stopped()
                    && self
                        .drag_state
                        .as_ref()
                        .is_some_and(|state| state.overlay_idx == entry.idx)
                {
                    if ms_log::trace::trace_enabled() {
                        let (center, angle) = self
                            .overlays
                            .get(entry.idx)
                            .map(|o| (o.center_page_px, o.angle_deg))
                            .unwrap_or(([0.0, 0.0], 0.0));
                        ms_log::trace_log!(
                            cat::INPUT,
                            "overlay_drag_end idx={} committed={} center=({:.1},{:.1}) angle={:.1}",
                            entry.idx,
                            self.drag_has_changes,
                            center[0],
                            center[1],
                            angle
                        );
                    }
                    if self.drag_has_changes {
                        self.flush_overlay_texture_if_stale(entry.idx);
                        self.settle_overlay_drag_undo();
                        // EDIT (move/rotate drag end): deferred.
                        self.mark_placement_save_dirty();
                    }
                    self.drag_state = None;
                    self.drag_has_changes = false;
                }
            }

            // Клик внутри рамки выделенного оверлея считаем нацеленным на него:
            // помечаем кадр как «попал в оверлей» (чтобы растровый слой выше не
            // перехватил фокус, см. `interact_page_rasters`) и подставляем
            // выделенный индекс в `clicked_overlay_idx`, чтобы не сработал сброс
            // выделения при клике по «пустому» месту.
            if click_in_selected_frame {
                self.primary_pointer_targets_overlay_this_frame = true;
                if clicked_overlay_idx.is_none() {
                    clicked_overlay_idx = self.selected_overlay_idx;
                }
            }

            self.poll_shape_variant_preview(ui.ctx());
            if let Some(variant) = self.draw_shape_variant_preview(ui.ctx()) {
                self.apply_shape_variant_to_overlay(ctx, variant);
            }

            if let Some(delete_idx) = pending_delete_overlay_idx {
                pending_structural = Some(PendingStructuralChange::Delete(delete_idx));
            } else if let Some(duplicate_idx) = pending_duplicate_overlay_idx {
                pending_structural = Some(PendingStructuralChange::Duplicate(duplicate_idx));
            }
            // Everything below reads or mutates state by overlay INDEX, and a recorded structural change
            // is about to shift those indices — which is the job the early `return` used to do. It is the
            // only part of the frame that must be skipped; the painting below must NOT be.
            if pending_structural.is_none() {
                if let Some(editor_idx) = pending_enter_layout_editor_idx {
                    self.begin_layout_editor_for_overlay(editor_idx, view);
                    ctx.request_repaint();
                }
                let popup_open_after = ui.ctx().any_popup_open();
                let popup_open = popup_open_before || popup_open_after;
                // A select click on a layer widget's bounding rect that hit no part of any layer is a
                // click on empty canvas: the ONE deselect decision (`empty_click_deselects`), whose
                // other trigger is the canvas page click (`TypingHooks::on_page_click`).
                let gates = selection_rasters::TypingEmptyClickGates {
                    mask_panel_open,
                    layout_editor_active,
                    eyedropper_blocks: eyedropper_blocks_focus_clear,
                    layer_claimed_pointer: clicked_overlay_idx.is_some(),
                    popup_open,
                };
                if click_through && selection_rasters::empty_click_deselects(gates) {
                    self.deselect_by_empty_click(Some(view), strict_pixel_movement);
                }
                if self
                    .transform_mode_overlay_idx
                    .is_some_and(|idx| self.selected_overlay_idx != Some(idx))
                    && !popup_open
                    && pending_structural.is_none()
                {
                    self.transform_mode_overlay_idx = None;
                }
            } // end: skipped while a structural change is pending
        }

        // Unified-Z fill pass: interleave the read-only PS raster quads with the text/image overlay
        // textured meshes in one pass ordered bottom-to-top by the owner's composite plan, each tinted by
        // its step opacity (own opacity x PS group opacity). (Selection decorations and editing handles
        // are drawn afterwards so they always sit on top.) The plan is recomputed here, not reused from
        // the sort above, because this frame's interaction may have changed band Z or the raster list.
        let overlay_indices: Vec<usize> = draw_entries.iter().map(|entry| entry.idx).collect();
        let fill_plan = self.page_fill_plan(page_idx, &overlay_indices);
        for step in &fill_plan {
            match step.item {
                MergedFillItem::Raster(raster_idx) => {
                    self.draw_one_raster_layer(ui.ctx(), &painter, view, raster_idx, step.opacity);
                }
                MergedFillItem::Overlay(entry_pos) => {
                    let Some(entry) = draw_entries.get(entry_pos) else {
                        continue;
                    };
                    // Hide the plain baked PNG while the live VECTOR-transform warped preview is drawn
                    // for this overlay (`draw_vector_transform_overlay` below textures the un-warped base
                    // onto the working mesh). Skipping here avoids double-drawing the static + warped
                    // copies. Falls back to drawing the baked PNG when the preview is not active.
                    if self.vector_transform_preview_active(entry.idx) {
                        continue;
                    }
                    // A text on a «Векторный» transformation layer with a current page render: its
                    // product at its page rectangle instead of the raster warp (which stays the
                    // preview during edits and the fallback of a refused render).
                    if let Some((texture_id, [top_left, bottom_right])) = self.surface_vector_draw(entry.idx) {
                        // Unclamped: the product may reach off the page (the painter clips it).
                        let scene = |p: [f32; 2]| Pos2::new(view.image_rect.left() + p[0] * view.zoom, view.image_rect.top() + p[1] * view.zoom);
                        let (a, b) = (scene(top_left), scene(bottom_right));
                        let rect_scene = [a, Pos2::new(b.x, a.y), Pos2::new(a.x, b.y), b];
                        draw_textured_deform_mesh(&painter, texture_id, &rect_scene, 2, 2, composite_step_tint(step.opacity));
                        continue;
                    }
                    draw_textured_deform_mesh(
                        &painter,
                        entry.texture.id(),
                        &entry.mesh_scene,
                        entry.mesh_cols,
                        entry.mesh_rows,
                        composite_step_tint(step.opacity),
                    );
                }
            }
        }

        for entry in &draw_entries {
            if !mask_panel_open && self.selected_overlay_idx == Some(entry.idx) {
                let selection_path = mesh_boundary_path(
                    &entry.selection_mesh_scene,
                    entry.mesh_cols,
                    entry.mesh_rows,
                );
                draw_dashed_selection_path(&painter, &selection_path);
                // Centering assist: over the SELECTED text overlay, draw the page-anchored guide frame
                // (dashed rect + corner handles) plus the single bound-center marker. The frame rotates
                // by the TOTAL visual angle (raster + vector). Drawn after the dashed selection path.
                if self.centering_assist_enabled
                    && let Some(overlay) = self.overlays.get(entry.idx)
                    && overlay.kind == TypingOverlayKind::Text
                    && let Some(frame) = overlay.centering_frame
                {
                    let total_angle_deg = overlay.angle_deg
                        + overlay_render_data_global_rotation_deg(overlay.render_data_json.as_ref());
                    draw_centering_assist(
                        &painter,
                        view,
                        &CenteringMarker {
                            quad_scene: entry.quad_scene,
                            size_px: overlay.size_px,
                            extra: &overlay.extra,
                            frame,
                            total_angle_deg,
                        },
                        policy.centering,
                    );
                }
                if let Some(render_width_px) = entry.render_width_px {
                    // Rotation-invariant source->screen scale (matches `default_overlay_quad_scene`):
                    // the specified width must not stretch with the overlay's raster rotation.
                    let display_scale = self
                        .overlays
                        .get(entry.idx)
                        .map_or(zoom, |overlay| zoom * overlay.user_scale.max(0.01));
                    draw_text_overlay_width_guide(
                        &painter,
                        entry.selection_bounds_rect,
                        render_width_px,
                        display_scale,
                    );
                }
                // RASTER transform mode draws its handles on the overlay's runtime deform mesh here.
                // VECTOR transform mode draws its OWN handles/wireframe on the working mesh from
                // `draw_vector_transform_overlay`, so only the dashed selection path (above) is drawn
                // here for it. A plain (non-transform) selection shows the rotation handle.
                let raster_transform_here = self.transform_mode_overlay_idx == Some(entry.idx)
                    && self.transform_mode_kind == TypingTransformModeKind::Raster;
                let vector_transform_here = self.transform_mode_overlay_idx == Some(entry.idx)
                    && self.transform_mode_kind == TypingTransformModeKind::Vector;
                if raster_transform_here {
                    match self.deform_mode {
                        TypingDeformMode::Perspective => {
                            draw_perspective_handles(&painter, &entry.quad_scene)
                        }
                        TypingDeformMode::Bend => draw_bend_handles(
                            &painter,
                            &entry.mesh_scene,
                            entry.mesh_cols,
                            entry.mesh_rows,
                        ),
                        TypingDeformMode::Frame => draw_frame_handles(
                            &painter,
                            &entry.mesh_scene,
                            entry.mesh_cols,
                            entry.mesh_rows,
                            self.frame_handle_side_points,
                        ),
                        TypingDeformMode::Grid => draw_grid_handles(
                            &painter,
                            &entry.mesh_scene,
                            entry.mesh_cols,
                            entry.mesh_rows,
                            self.frame_handle_side_points,
                        ),
                        _ => {}
                    }
                } else if !vector_transform_here {
                    // Same avoidance as the interaction pass: the rotation handle yields to the
                    // centering-frame corner handles so the drawn position matches the hit test.
                    let (corner, handle) =
                        rotation_handle_scene_with_corner(&entry.quad_scene, image_rect);
                    let handle = if let Some(corners) =
                        self.centering_corner_handles_scene(entry.idx, view)
                    {
                        let obstacles: [Pos2; 4] = std::array::from_fn(|i| corners[i].1);
                        push_rotation_handle_clear(
                            corner,
                            handle,
                            &obstacles,
                            CENTERING_ROTATE_HANDLE_CLEARANCE_PX,
                        )
                    } else {
                        handle
                    };
                    draw_rotation_handle_at(&painter, corner, handle);
                }
            }
        }
        // VECTOR transform mode owns its overlay's interaction + handle/wireframe drawing in a
        // dedicated pass (drawn after the baked-PNG fill so it sits on top). Gated off while the mask
        // panel or the layout editor is active, matching the normal overlay interaction gate.
        if !mask_panel_open && !layout_editor_active {
            self.draw_vector_transform_overlay(ui, ctx, view, &painter, input);
        }
        if self.layout_editor.is_some() && !mask_panel_open {
            self.draw_layout_editor_on_page(ui, ctx, view, clip_rect, input);
        }
        if let Some(selected_idx) = self.transform_mode_overlay_idx
            && self.transform_mode_kind == TypingTransformModeKind::Raster
            && self.selected_overlay_idx == Some(selected_idx)
            && self.deform_mode.is_brush_mode()
            && let Some(selected_entry) =
                draw_entries.iter().find(|entry| entry.idx == selected_idx)
            && let Some(pointer_pos) = ui.ctx().input(|i| i.pointer.latest_pos())
            && deform_mesh_contains_point(
                &selected_entry.mesh_scene,
                selected_entry.mesh_cols,
                selected_entry.mesh_rows,
                pointer_pos,
            )
        {
            draw_brush_preview(
                &painter,
                pointer_pos,
                self.deform_tool_settings.brush_radius_px,
            );
        }
        self.draw_auto_typing_debug_visuals(&painter, page_idx, image_rect, auto_typing_settings);
        // Raster interaction is SKIPPED while a structural change is pending, exactly as the old early
        // return skipped it: it selects and moves rasters by index against a page whose layer set is
        // about to change, and it would also steal the click that requested the change.
        if !mask_panel_open && !layout_editor_active && pending_structural.is_none() {
            self.interact_page_rasters(ui, view, &painter, policy, input);
        }
        // Occluders are built from the PRE-change entries — the set this frame actually painted, which is
        // what the bubble-hiding rules must agree with.
        let occluders: Vec<[Pos2; 4]> = draw_entries
            .into_iter()
            .flat_map(|entry| entry.occluder_quads.into_iter())
            .collect();
        // THE LAST STATEMENT, deliberately: `draw_entries` is consumed above, so no `entry.idx` can
        // survive into the shifted overlay list, and the whole frame has already been painted from the
        // pre-change state. The change therefore becomes visible one frame later instead of blanking
        // this one; durability is unaffected (both paths still dispatch their eager structural save).
        if let Some(change) = pending_structural {
            match change {
                PendingStructuralChange::Delete(idx) => self.remove_overlay(idx),
                PendingStructuralChange::Duplicate(idx) => {
                    self.duplicate_overlay(idx);
                }
            }
            // egui draws nothing while idle, so ask for the frame that shows the result.
            ctx.request_repaint();
        }
        occluders
    }

    /// Whether the next frame must follow at once: a background job is in flight (its worker
    /// schedules no frame of its own, so only polling every frame picks the result up), textures
    /// wait for upload, or a layer gesture / move session is running.
    ///
    /// Merely OPEN UI is deliberately absent, because egui already redraws on every input event:
    /// the on-canvas create editor (its `TextEdit` schedules its own cursor-blink frames, and the
    /// editor-font resolve requests frames while it is pending — `poll_editor_font_request`) and
    /// the layout editor (its re-renders run through `edit_render_rx`; only its frame / point drags
    /// count). The create status toasts expire on a timer, not here: `create_status_repaint_delay`.
    pub(super) fn wants_repaint(&self) -> bool {
        self.loading_rx.is_some()
            || self.create_selection.is_some()
            || self.create_render_state.is_some()
            || self.create_raster_state.is_some()
            || self.raster_effects_state.is_some()
            || self.edit_render_rx.is_some()
            || self.auto_typing_job.is_some()
            || self.export_rx.is_some()
            || self.save_rx.is_some()
            || !self.pending_upload_indices.is_empty()
            || self.drag_state.is_some()
            // A move session must keep frames coming: a KEYBOARD session ends on the first frame
            // with no arrow held, and without a repaint that frame may never be drawn — stranding
            // the write until some unrelated interaction.
            || self.move_session.is_some()
            || self.transform_layers.drag_open()
            || self.vector_transform_drag.is_some()
            || self.vector_transform_base_rx.is_some()
            || self
                .layout_editor
                .as_ref()
                .is_some_and(|editor| editor.frame_drag.is_some() || editor.line_drag.is_some())
    }

    pub(super) fn enforce_overlay_visibility_limit(
        &mut self,
        overlay_idx: usize,
        view: PageView,
        strict_pixel_movement: bool,
    ) -> bool {
        let image_rect = view.image_rect;
        let zoom = view.zoom;
        let Some(overlay) = self.overlays.get(overlay_idx) else {
            return false;
        };
        if !image_rect.is_positive() || overlay.size_px[0] == 0 || overlay.size_px[1] == 0 {
            return false;
        }
        // A layer bound to a transformation layer is placed by its binding (the transformation
        // layer's outline keeps it where the user put it); a pull here would desynchronize the two.
        if overlay.surface_binding.is_some() {
            return false;
        }

        let bounds = if overlay.deform_mesh.is_some() {
            let deform_mesh = overlay_deform_mesh(overlay, view);
            let page_size = view.page_size_px();
            let bounds_uv = deform_mesh_bounds_uv(&deform_mesh, page_size);
            if !bounds_uv.is_positive() {
                return false;
            }
            Rect::from_min_max(
                scene_from_uv(image_rect, bounds_uv.min.x, bounds_uv.min.y),
                scene_from_uv(image_rect, bounds_uv.max.x, bounds_uv.max.y),
            )
        } else {
            quad_bounds(&default_overlay_quad_scene(overlay, view))
        };

        // Pull an off-page box back so at least TEXT_OVERLAY_MIN_VISIBLE_FRACTION stays visible. The
        // shared core (zero desired delta) is also used by `reconcile_centering_frame`, so the two
        // agree on the feasible position and cannot ping-pong.
        let (dx, dy) = clamp_translation_within_visible(
            bounds,
            image_rect,
            TEXT_OVERLAY_MIN_VISIBLE_FRACTION,
            0.0,
            0.0,
        );
        if dx.abs() <= 1e-6 && dy.abs() <= 1e-6 {
            return false;
        }

        let Some(overlay) = self.overlays.get_mut(overlay_idx) else {
            return false;
        };
        let page_size = view.page_size_px();
        if let Some(deform_mesh) = overlay.deform_mesh.as_mut() {
            let dx_px = dx / zoom.max(f32::EPSILON);
            let dy_px = dy / zoom.max(f32::EPSILON);
            deform_mesh.translate(dx_px, dy_px, page_size);
            sync_overlay_center_from_deform_mesh(overlay, page_size);
        } else {
            let dx_px = dx / zoom.max(f32::EPSILON);
            let dy_px = dy / zoom.max(f32::EPSILON);
            overlay.center_page_px = clamp_page_point(
                [
                    overlay.center_page_px[0] + dx_px,
                    overlay.center_page_px[1] + dy_px,
                ],
                page_size,
            );
        }
        snap_overlay_center_to_pixels_if_enabled(overlay, strict_pixel_movement, page_size);
        true
    }
}

/// One item of the typing canvas' unified-Z fill pass, as ordered by [`merged_fill_plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MergedFillItem {
    /// Index into the page's cached `raster_layers_by_page` vector.
    Raster(usize),
    /// Index into the overlay input of the plan (`draw_entries` position at the call sites).
    Overlay(usize),
}

/// One step of the canvas fill pass: draw `item` with the folded composite-plan `opacity` (finite and
/// in `(0, 1]`; 1.0 = the texture as is).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct MergedFillStep {
    pub(super) item: MergedFillItem,
    pub(super) opacity: f32,
}

/// Bottom-to-top fill plan of a page's cached `rasters` (cache order) and `overlays` (draw order),
/// delegated to `ordering::composite_plan` with rasters first, then overlays, as its input order.
///
/// Contract (the owner's): stable sort by `(band Z, raster below overlay)`; ties within one kind keep
/// the input order; an item that is not visible, sits in a hidden PS group, or whose folded opacity is
/// `<= 0` / NaN is omitted; every kept item appears exactly once with its folded opacity. Pure;
/// `pub(super)` so the tests of module `tab` can pin it.
pub(super) fn merged_fill_plan(
    bands: &[ms_models::layer_model::ordering::Band],
    groups: &[ms_models::layer_model::ordering::GroupFold<'_>],
    rasters: &[ms_models::layer_model::ordering::CompositeItem<'_>],
    overlays: &[ms_models::layer_model::ordering::CompositeItem<'_>],
) -> Vec<MergedFillStep> {
    let items: Vec<ms_models::layer_model::ordering::CompositeItem<'_>> =
        rasters.iter().chain(overlays.iter()).copied().collect();
    ms_models::layer_model::ordering::composite_plan(bands, groups, &items)
        .into_iter()
        .map(|step| MergedFillStep {
            // `items` is `rasters` followed by `overlays`, so the index splits at `rasters.len()`.
            item: match step.item.checked_sub(rasters.len()) {
                Some(overlay_pos) => MergedFillItem::Overlay(overlay_pos),
                None => MergedFillItem::Raster(step.item),
            },
            opacity: step.opacity,
        })
        .collect()
}

impl TypingTextOverlayLayer {
    /// The fill plan of `page_idx` over ALL its cached rasters and the overlays `overlay_indices`
    /// (indices into `self.overlays`, in draw order); `MergedFillItem::Overlay(pos)` is a position in
    /// `overlay_indices`. Items are built by the shared `raster_composite_item` / `text_composite_item`
    /// (the same mapping as the export flatten) over `page_composite_inputs`. An index naming no
    /// overlay is left out of the plan. A NaN opacity omits the item silently here (this runs every
    /// frame); the export flatten logs it.
    pub(super) fn page_fill_plan(&self, page_idx: usize, overlay_indices: &[usize]) -> Vec<MergedFillStep> {
        let (bands, groups) = self.page_composite_inputs(page_idx);
        let rasters: Vec<_> = self
            .raster_layers_by_page
            .get(&page_idx)
            .map(|rasters| {
                rasters
                    .iter()
                    .map(|r| raster_composite_item(&r.uid, r.group_uid.as_deref(), r.visible, r.opacity))
                    .collect()
            })
            .unwrap_or_default();
        let mut positions: Vec<usize> = Vec::with_capacity(overlay_indices.len());
        let mut overlays = Vec::with_capacity(overlay_indices.len());
        for (pos, idx) in overlay_indices.iter().enumerate() {
            let Some(overlay) = self.overlays.get(*idx) else {
                continue;
            };
            positions.push(pos);
            overlays.push(text_composite_item(
                &overlay.uid,
                overlay.layer_idx,
                overlay.group_uid.as_deref(),
                overlay.visible,
            ));
        }
        merged_fill_plan(bands, &groups, &rasters, &overlays)
            .into_iter()
            .filter_map(|step| match step.item {
                // Map the plan's overlay index back to its position in `overlay_indices`.
                MergedFillItem::Overlay(j) => positions.get(j).map(|pos| MergedFillStep {
                    item: MergedFillItem::Overlay(*pos),
                    opacity: step.opacity,
                }),
                MergedFillItem::Raster(_) => Some(step),
            })
            .collect()
    }

    /// One flag per cached raster of `page_idx` (cache order): `true` when the composite plan keeps the
    /// raster, i.e. when the canvas draws it. The raster hit-test considers only flagged rasters, so a
    /// hidden raster or one inside a hidden / zero-opacity PS group is not hit.
    pub(super) fn composited_raster_flags(&self, page_idx: usize) -> Vec<bool> {
        let count = self.raster_layers_by_page.get(&page_idx).map_or(0, Vec::len);
        let mut flags = vec![false; count];
        for step in self.page_fill_plan(page_idx, &[]) {
            if let MergedFillItem::Raster(raster_idx) = step.item
                && let Some(flag) = flags.get_mut(raster_idx)
            {
                *flag = true;
            }
        }
        flags
    }
}

/// The per-overlay geometry + render inputs `draw_centering_assist` needs to place the guide FRAME
/// and the bound-center MARKER for one selected text layer.
struct CenteringMarker<'a> {
    /// The overlay's on-screen quad (top-left, top-right, bottom-right, bottom-left); the marker is
    /// mapped through it so it tracks the layer's on-screen position.
    quad_scene: [Pos2; 4],
    /// The overlay's rendered image size in pixels (marker UV denominator).
    size_px: [usize; 2],
    /// Renderer extra-info carrying the mean/median centers in final-image pixels.
    extra: &'a RenderedTextExtraInfo,
    /// The transient page-anchored guide frame.
    frame: CenteringFrame,
    /// The frame's VISUAL rotation in degrees (raster `angle_deg` + vector `global_rotation_deg`).
    total_angle_deg: f32,
}

/// Paints the centering-assist overlay for a selected text layer: the page-anchored guide FRAME
/// (cyan/purple dashed rectangle + four hollow corner handles) and the single bound-center MARKER.
///
/// `view` supplies the page↔scene transform; `marker` carries the per-overlay geometry (quad, size,
/// renderer extra-info, frame, total angle); `centering` selects the marker metric (`kind`) and
/// whether the marker is shown (`show_center`).
///
/// Frame points are mapped page-px -> scene DIRECTLY (unclamped): the frame may extend off-page and
/// the painter's clip rect already bounds it (`scene_from_page_px` would wrongly clamp to page bounds).
/// The marker is mapped through the overlay's drawn quad so it tracks the layer's on-screen position
/// (an approximation under multi-cell mesh deformation — it interpolates over the four OUTER quad
/// corners only, the same approximation the visual-center logic accepts).
fn draw_centering_assist(
    painter: &egui::Painter,
    view: PageView,
    marker: &CenteringMarker<'_>,
    centering: TypingCenteringAssistConfig,
) {
    let image_rect = view.image_rect;
    let zoom = view.zoom;
    // Unclamped page-px -> scene mapping (see the doc note above).
    let to_scene =
        |p: [f32; 2]| Pos2::new(image_rect.left() + p[0] * zoom, image_rect.top() + p[1] * zoom);

    // Frame: closed cyan/purple dashed rectangle over the four rotated corners (its own color
    // pair so it never reads as the black-white selection outline).
    let corners = centering_frame_corners_page_px(&marker.frame, marker.total_angle_deg);
    let mut path: Vec<Pos2> = corners.iter().map(|p| to_scene(*p)).collect();
    if let Some(first) = path.first().copied() {
        path.push(first);
    }
    draw_dashed_path_with_colors(
        painter,
        &path,
        CENTERING_FRAME_DASH_DARK,
        CENTERING_FRAME_DASH_BRIGHT,
    );

    // Corner handles: a hollow white ring with a black outline, so the frame corner stays visible inside.
    for corner in &corners {
        let center = to_scene(*corner);
        painter.circle_stroke(
            center,
            CENTERING_FRAME_HANDLE_RADIUS_PX,
            Stroke::new(3.0, Color32::BLACK),
        );
        painter.circle_stroke(
            center,
            CENTERING_FRAME_HANDLE_RADIUS_PX,
            Stroke::new(1.5, Color32::WHITE),
        );
    }

    // The single bound-center marker (cross + circle), mapped through the overlay's drawn quad. Gated
    // by "Показывать центр": the frame + handles above always draw while assist is on, only the marker
    // is optional.
    if centering.show_center {
        let chosen_img = centering_chosen_img_px(marker.size_px, marker.extra, centering.kind);
        let width = marker.size_px[0].max(1) as f32;
        let height = marker.size_px[1].max(1) as f32;
        let marker_pos = bilinear_quad_point(
            marker.quad_scene,
            (chosen_img[0] / width).clamp(0.0, 1.0),
            (chosen_img[1] / height).clamp(0.0, 1.0),
        );
        let color = Color32::RED;
        painter.line_segment(
            [marker_pos + Vec2::new(-7.0, 0.0), marker_pos + Vec2::new(7.0, 0.0)],
            Stroke::new(1.5, color),
        );
        painter.line_segment(
            [marker_pos + Vec2::new(0.0, -7.0), marker_pos + Vec2::new(0.0, 7.0)],
            Stroke::new(1.5, color),
        );
        painter.circle_stroke(marker_pos, 10.0, Stroke::new(1.5, color));
    }
}

impl TypingTextOverlayLayer {
    /// Scene positions of the centering-frame corner handles for overlay `idx`, when the assist
    /// is active for it (assist enabled + overlay selected + text overlay with a frame). Shared
    /// by the interaction pass (hit rects / drag classification) and the decoration pass
    /// (rotation-handle avoidance) so both see identical geometry. Callers gate transform mode.
    fn centering_corner_handles_scene(
        &self,
        idx: usize,
        view: PageView,
    ) -> Option<[(CenteringFrameCorner, Pos2); 4]> {
        let image_rect = view.image_rect;
        let zoom = view.zoom;
        if !self.centering_assist_enabled || self.selected_overlay_idx != Some(idx) {
            return None;
        }
        let overlay = self.overlays.get(idx)?;
        if overlay.kind != TypingOverlayKind::Text {
            return None;
        }
        let frame = overlay.centering_frame?;
        let total_angle_deg = overlay.angle_deg
            + overlay_render_data_global_rotation_deg(overlay.render_data_json.as_ref());
        let corners_page = centering_frame_corners_page_px(&frame, total_angle_deg);
        // Unclamped page-px -> scene mapping: the frame may extend off-page (see
        // `draw_centering_assist`).
        Some(std::array::from_fn(|i| {
            (
                CenteringFrameCorner::ALL[i],
                Pos2::new(
                    image_rect.left() + corners_page[i][0] * zoom,
                    image_rect.top() + corners_page[i][1] * zoom,
                ),
            )
        }))
    }

    /// Per-frame centering-assist reconciliation for the selected text overlay on `page_idx`.
    ///
    /// Invariant (while assist is on for the selected overlay): the chosen center (page px) equals the
    /// frame center. The frame is created lazily (center = chosen center, half-size = the layer
    /// footprint scaled by `CENTERING_FRAME_DEFAULT_SCALE`). When a whole-layer MOVE drag is active the
    /// frame FOLLOWS the layer; otherwise (re-render, rotation, kind switch, corner-frame resize) the
    /// frame stays anchored and the LAYER is translated back so the binding holds. The anchored move
    /// targets a FIXED POINT of the downstream position-correcting systems (`centering_reconcile_target_center`
    /// applies the visibility limit, `strict_pixel_movement` snapping, and the apply-step page/box clamp
    /// BEFORE deciding to move), so an unreachable off-page frame center converges in one move without
    /// ping-ponging against `enforce_overlay_visibility_limit` or strict-pixel snapping. Deform meshes
    /// translate rigidly (`translate_rigid`, shape preserved). Layer moves defer their save via
    /// `mark_placement_save_dirty`; a move already at the fixed point marks nothing and requests no
    /// repaint, so it cannot busy-loop at a page edge.
    pub(super) fn reconcile_centering_frame(
        &mut self,
        ctx: &egui::Context,
        view: PageView,
        strict_pixel_movement: bool,
    ) {
        let page_idx = view.page_idx;
        if !self.centering_assist_enabled {
            return;
        }
        let Some(idx) = self.selected_overlay_idx else {
            return;
        };
        // Do not fight the on-canvas raster/vector transform mode, which owns the selected overlay's
        // geometry while active.
        if self.transform_mode_overlay_idx == Some(idx) {
            return;
        }
        let kind = self.centering_assist_kind;
        let page_size = view.page_size_px();
        let Some(overlay) = self.overlays.get(idx) else {
            return;
        };
        if overlay.kind != TypingOverlayKind::Text || overlay.page_idx != page_idx {
            return;
        }
        let chosen = centering_chosen_center_page_px(overlay, kind, page_size);
        let Some(frame) = overlay.centering_frame else {
            // Lazy creation: center on the chosen point, sized `CENTERING_FRAME_DEFAULT_SCALE` larger
            // than the layer footprint (half-size in the frame's local axes).
            let scale = overlay.user_scale.max(0.01);
            let half = [
                (overlay.size_px[0] as f32 * scale * 0.5 * CENTERING_FRAME_DEFAULT_SCALE)
                    .max(CENTERING_FRAME_MIN_HALF_SIZE_PX),
                (overlay.size_px[1] as f32 * scale * 0.5 * CENTERING_FRAME_DEFAULT_SCALE)
                    .max(CENTERING_FRAME_MIN_HALF_SIZE_PX),
            ];
            let mut frame_created = false;
            if let Some(overlay) = self.overlays.get_mut(idx) {
                overlay.centering_frame = Some(CenteringFrame {
                    center_page_px: chosen,
                    half_size_page_px: half,
                });
                frame_created = true;
            }
            if frame_created {
                // The frame is persisted (schema v4); the lazy creation is the only chance to record
                // it when the user never resizes or moves anything afterwards. Runs exactly once per
                // overlay (the branch is `centering_frame == None`), so it cannot mark per frame.
                self.mark_placement_save_dirty();
            }
            return;
        };
        // An open move session on this overlay makes the frame FOLLOW, regardless of what drives it
        // (pointer or arrows); a Rotate drag, corner-frame resize, re-render, or kind switch leaves
        // the frame anchored (the layer moves back).
        let move_drag_active = self
            .move_session
            .as_ref()
            .is_some_and(|session| session.target == TypingLayerMoveTarget::Overlay(idx));
        if move_drag_active {
            if let Some(overlay) = self.overlays.get_mut(idx)
                && let Some(frame) = overlay.centering_frame.as_mut()
            {
                frame.center_page_px = chosen;
            }
            return;
        }
        // Anchored: move the LAYER toward the frame center, but to a FIXED POINT of the downstream
        // position-correcting systems (visibility limit + strict-pixel snap + the apply-step page/box
        // clamp). Comparing the CONSTRAINED target against the current center (not chosen vs frame)
        // makes the state converge in one move even when the frame center is unreachable off-page: no
        // ping-pong with `enforce_overlay_visibility_limit`, no strict-pixel alternation, and (for a
        // deform mesh) rigid-only translation that cannot cumulatively squash the mesh at a page edge.
        let is_deform = overlay.deform_mesh.is_some();
        let bounds = centering_overlay_page_bounds(overlay, view, page_size);
        let current_center = overlay.center_page_px;
        let target = centering_reconcile_target_center(
            current_center,
            chosen,
            frame.center_page_px,
            bounds,
            is_deform,
            strict_pixel_movement,
            page_size,
        );
        let dx = target[0] - current_center[0];
        let dy = target[1] - current_center[1];
        if dx.hypot(dy) <= CENTERING_RECONCILE_EPS_PX {
            // Already at the fixed point: nothing moves, so mark nothing and request no repaint.
            return;
        }
        let mut moved = false;
        if let Some(overlay) = self.overlays.get_mut(idx) {
            let before = overlay.center_page_px;
            if let Some(mesh) = overlay.deform_mesh.as_mut() {
                mesh.translate_rigid(dx, dy, page_size);
                sync_overlay_center_from_deform_mesh(overlay, page_size);
            } else {
                overlay.center_page_px =
                    clamp_page_point([before[0] + dx, before[1] + dy], page_size);
            }
            // Belt-and-suspenders on top of the fixed-point gate above: only commit when the center
            // actually moved, so a fully-clamped frame does not mark dirty + repaint every frame.
            moved = (overlay.center_page_px[0] - before[0]).abs() > 1e-3
                || (overlay.center_page_px[1] - before[1]).abs() > 1e-3;
        }
        if moved {
            self.mark_overlay_geometry_changed(idx, true);
            // EDIT (centering-assist auto-recenter): deferred, like every other placement edit.
            self.mark_placement_save_dirty();
            ctx.request_repaint();
        }
    }

    /// Snaps the selected overlay's centering frame center onto the layer's chosen center (frame
    /// FOLLOWS the layer). Called after an explicit non-drag layer move (arrow-key nudge) so the
    /// reconciliation does not yank the frame back. No-op when assist is off or no frame exists.
    pub(super) fn sync_centering_frame_to_layer(&mut self, overlay_idx: usize, page_size: [usize; 2]) {
        if !self.centering_assist_enabled {
            return;
        }
        let kind = self.centering_assist_kind;
        let Some(overlay) = self.overlays.get(overlay_idx) else {
            return;
        };
        if overlay.kind != TypingOverlayKind::Text || overlay.centering_frame.is_none() {
            return;
        }
        let chosen = centering_chosen_center_page_px(overlay, kind, page_size);
        if let Some(overlay) = self.overlays.get_mut(overlay_idx)
            && let Some(frame) = overlay.centering_frame.as_mut()
        {
            frame.center_page_px = chosen;
        }
    }
}
