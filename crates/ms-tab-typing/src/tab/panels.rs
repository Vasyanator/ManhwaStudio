/*
File: tab/panels.rs

Purpose:
Dock tab BODIES of the typing tab plus the layout editor's lifecycle: the
deformation-mode body, the unified per-page layers list, the layout-editor body
(mode switch + vector-lines params + preview-opacity), the editor's enter/exit and
re-render, and the on-page editor overlay that paints the edited layer dimmed under
the frame.

Notes:
The three bodies own no panel: position, size, collapse and the tab header belong
to the panel dock (`crates/ms-widgets/src/panel_dock`), declared in `tab.rs`. A body only
fills the `ui` it is handed and returns.
Methods are `pub(super)` (or `pub(crate)` for the bodies the tab's
dock declaration calls) so `tab.rs` and sibling submodules of `tab` can use them. `use super::*;` pulls in the parent module's
types and imports. Struct/enum definitions and the rest of the big
`impl TypingTextOverlayLayer` block remain in `tab.rs`; these methods reach the
private items that stay there as descendants of module `tab`.

Contracts:
- «Слои» body (`draw_layers_tab_body(ui, page_idx)`, on `text_overlays` because the layer state lives
  there; rows from `doc_layers::unified_layer_rows`): a text/image row carries the doc visibility eye
  and a hidden row is drawn dimmed (the row is the only way back to a text the canvas no longer
  draws); ⬆/⬇ at most one move per frame; a click selects (opening the edit panel). WIDTH is whatever
  the dock panel gives (its grip is the only width control); the preview char budget is derived from
  `ui.available_width()` each frame (`mesh_geometry::preview_char_budget(panel_width - overhead,
  char_px) = max(LAYERS_PANEL_MIN_PREVIEW_CHARS (5), fits)`). HEIGHT follows content, capped at
  `LAYERS_PANEL_DEFAULT_ROWS` (8) by the inner `ScrollArea::max_height` + `auto_shrink([false, true])`.
  `char_px` / `row_height` come from a measured `оооооооооо` galley (`ctx.fonts_mut(layout_no_wrap)`).
  Labels: `Текст ({preview})` with `preview = text_preview_label(text_params.text, max_chars)` (the first
  `max_chars` chars + trailing dots brought to >= 3: `.` = 1, `…` = 3, counting existing ones), image
  rows `Картинка`, rasters `🖼 {name}`. The row text is offered to `ui_fonts::ensure_covers`.
- Layout editor: while it is open on a text overlay every re-render syncs `center_page_px` to
  `frame_page_rect.center()` (`rerender_layout_editor_overlay` for the optimistic redraw,
  `render_jobs::apply_edit_overlay_render_result` for the doc-persisted result): the quad is drawn
  `from_center_size`, so the layer would otherwise drift off the frame on a frame resize.
  `exit_layout_editor` flushes (leaving the editor is a focus loss).
*/

use super::*;

impl TypingTextOverlayLayer {
    /// Renders the «Режим деформации» dock tab BODY: the deform-tool picker, the
    /// handle-density controls of the two grid modes and the brush radius/strength
    /// of the brush modes.
    ///
    /// The surrounding panel belongs to the panel dock (`crates/ms-widgets/src/panel_dock`);
    /// this method only fills the `ui` it is given, and the dock only runs it while
    /// an overlay is in transform mode. The content keeps the red accent the
    /// stand-alone panel used to carry in its own frame: it marks a canvas mode in
    /// which every drag deforms the layer instead of moving it, and the dock's
    /// neutral panel frame cannot express that.
    pub(crate) fn draw_deformation_tab_body(&mut self, ui: &mut egui::Ui) {
        if self.transform_mode_overlay_idx.is_none() {
            return;
        }
        egui::Frame::new()
            .fill(Color32::from_rgba_unmultiplied(95, 22, 22, 235))
            .stroke(Stroke::new(1.0, Color32::from_rgb(255, 110, 110)))
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                ui.visuals_mut().override_text_color = Some(Color32::from_rgb(255, 235, 235));
                ui.horizontal_wrapped(|ui| {
                    for mode in [
                        TypingDeformMode::Perspective,
                        TypingDeformMode::Bend,
                        TypingDeformMode::Frame,
                        TypingDeformMode::Grid,
                        TypingDeformMode::Bulge,
                        TypingDeformMode::Pinch,
                        TypingDeformMode::Push,
                        TypingDeformMode::Twirl,
                        TypingDeformMode::Restore,
                        TypingDeformMode::Smooth,
                        TypingDeformMode::Stretch,
                        TypingDeformMode::Fold,
                    ] {
                        ui.selectable_value(&mut self.deform_mode, mode, mode.label());
                    }
                });
                if matches!(
                    self.deform_mode,
                    TypingDeformMode::Frame | TypingDeformMode::Grid
                ) {
                    ui.add_space(6.0);
                    ui.label(t!("typing.deform.point_density_label"));
                    ui.horizontal_wrapped(|ui| {
                        let max_side_points =
                            DEFORM_EDIT_GRID[0].min(DEFORM_EDIT_GRID[1]);
                        for side_points in 3..=max_side_points {
                            ui.selectable_value(
                                &mut self.frame_handle_side_points,
                                side_points,
                                format!("{side_points}*{side_points}"),
                            );
                        }
                    });
                    ui.checkbox(
                        &mut self.pull_neighbor_handles,
                        t!("typing.deform.drag_neighbors"),
                    );
                }
                if self.deform_mode.is_brush_mode() {
                    ui.add_space(6.0);
                    ui.add(
                        WheelSlider::new(&mut self.deform_tool_settings.brush_radius_px, 16.0..=280.0)
                            .text(t!("typing.deform.radius_label")),
                    );
                    ui.add(
                        WheelSlider::new(&mut self.deform_tool_settings.brush_strength, 0.05..=1.5)
                            .text(t!("typing.deform.strength_label")),
                    );
                }
            });
    }

    /// Renders the «Слои» dock tab BODY: one unified, interleaved list of the page's
    /// text layers, image layers and read-only PS raster layers, ordered by unified
    /// band-Z descending, with per-row ⬆/⬇ move and an 8-row inner scroll. Text/image rows also
    /// carry the doc visibility eye (`toggle_overlay_visibility`); a hidden one is drawn dimmed.
    /// Above the list sits the layer-history undo / redo row (`undo.rs::draw_undo_redo_row`), disabled
    /// while `mask_editing` (the clipping-mask tab is open), like the `typing.undo` / `redo` commands.
    ///
    /// The surrounding panel — position, size, collapse and the tab header — belongs
    /// to the panel dock (`crates/ms-widgets/src/panel_dock`); this method only fills the `ui`
    /// it is given. The text-preview character budget follows the ACTUAL width of
    /// that `ui`, so widening the dock panel widens the previews. No-op while the
    /// layout editor is active.
    pub(crate) fn draw_layers_tab_body(&mut self, ui: &mut egui::Ui, page_idx: usize, mask_editing: bool) {
        if self.layout_editor.is_some() {
            return;
        }
        // Non-blocking: a page whose layers are still decoding lists what is resident so far.
        self.request_page_residency(ui.ctx(), page_idx);
        // Undo / redo of the chapter's layer history (shared with the PS editor), above the list.
        self.draw_undo_redo_row(ui, mask_editing);

        // ONE unified, interleaved row list (text + image overlays + rasters), top of the stack first,
        // in exactly the canvas composite order (`unified_layer_rows` -> the ordering owner).
        let ordered_rows = self.unified_layer_rows(page_idx);

        // A single move per frame across BOTH kinds; the row identity carries the kind.
        let mut move_row: Option<(TypingLayerRow, bool)> = None;
        let mut select_overlay: Option<usize> = None;
        let mut select_raster: Option<usize> = None;
        // A transformation-layer row clicked this frame (uid; selected and the edit mode switched on).
        let mut select_surface: Option<String> = None;
        // An overlay whose eye was clicked this frame (applied after the list, like the moves).
        let mut toggle_overlay_visible: Option<usize> = None;

        // Representative glyph width + row height from the current font/spacing (not magic numbers).
        // egui's `Fonts*::glyph_width`/`row_height` need a &mut view (only `Painter`/`Ui` text
        // measuring gives it), so measure a 10-glyph run via a galley and divide.
        //
        // NOT localizable: this is a measurement probe, not a label. Its length must stay exactly
        // `PROBE_GLYPHS` or `char_px` below is wrong, and a locale file is user-editable — routing
        // it through `t!` would let a translation silently break this panel's layout.
        const MEASURE_PROBE: &str = "oooooooooo";
        const PROBE_GLYPHS: f32 = 10.0;
        let font_id = egui::TextStyle::Body.resolve(&ui.ctx().global_style());
        let probe = ui.ctx().fonts_mut(|f| {
            f.layout_no_wrap(MEASURE_PROBE.to_string(), font_id.clone(), Color32::WHITE)
        });
        let char_px = (probe.rect.width() / PROBE_GLYPHS).max(1.0);
        let line_height = probe.rect.height().max(1.0);
        // A row is a line plus the vertical item spacing between rows.
        let row_height = (line_height + ui.ctx().global_style().spacing.item_spacing.y).max(1.0);
        let list_height = row_height * LAYERS_PANEL_DEFAULT_ROWS as f32;

        // Preview char budget from the width the dock panel actually gave us: how many
        // chars fit after the fixed row overhead. `preview_char_budget` floors at
        // `LAYERS_PANEL_MIN_PREVIEW_CHARS`, so a panel narrower than that degrades to
        // the 5-char preview instead of collapsing the label away. The panel WIDTH is
        // resized on the dock's own grip now — there is no inner `egui::Resize` left,
        // and therefore no `id_salt` revision to keep in sync.
        let max_chars =
            preview_char_budget(ui.available_width() - LAYERS_PANEL_ROW_OVERHEAD_PX, char_px);

        // HEIGHT follows content, capped at ~8 rows by this scroll area (`auto_shrink`
        // lets a short list hug). The dock's own body scroll area handles whatever is
        // still too tall for the panel.
        egui::ScrollArea::vertical()
            .id_salt("typing_layers_list_vscroll")
            .max_height(list_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                if ordered_rows.is_empty() {
                    ui.weak(t!("typing.layers.no_layers_hint"));
                }
                for row in &ordered_rows {
                    match *row {
                        TypingLayerRow::Overlay(ov_idx) => {
                            let Some(overlay) = self.overlays.get(ov_idx) else {
                                continue;
                            };
                            let label = match overlay.kind {
                                TypingOverlayKind::Text => {
                                    let text = overlay
                                        .render_data_json
                                        .as_ref()
                                        .and_then(|rd| rd.get("text_params"))
                                        .and_then(|tp| tp.get("text"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    let preview = text_preview_label(text, max_chars);
                                    if preview.is_empty() {
                                        t!("typing.layers.text_row_label").to_string()
                                    } else {
                                        tf!("typing.layers.text_row_with_preview_label", preview = preview)
                                    }
                                }
                                TypingOverlayKind::Image => t!("typing.layers.image_row_label").to_string(),
                            };
                            let selected = self.selected_overlay_idx == Some(ov_idx);
                            // The row carries a preview of the overlay's own
                            // chapter text, drawn with the UI font chain, so it
                            // needs the extended tier for the same reason the
                            // text field does. One call per assembled row label;
                            // cheap and idempotent (`ui_fonts::ensure_covers`).
                            ms_widgets::ui_fonts::ensure_covers(ui.ctx(), &label);
                            // A text hidden in the doc (PS eye, or the eye below) is not drawn on
                            // the canvas, so its row is the only place the user can find it again:
                            // dim it, and offer the eye that un-hides it.
                            let visible = overlay.visible;
                            let label = if visible {
                                egui::RichText::new(label)
                            } else {
                                egui::RichText::new(label).weak()
                            };
                            ui.horizontal(|ui| {
                                let mut eye = visible;
                                // Stable per-layer id (the doc uid), independent of row position.
                                let eye_response = ui
                                    .push_id(("typing.layers.visibility", overlay.uid.as_str()), |ui| ui.checkbox(&mut eye, ""))
                                    .inner
                                    .on_hover_text(t!("typing.layers.visibility_tooltip"));
                                if eye_response.changed() {
                                    toggle_overlay_visible = Some(ov_idx);
                                }
                                if ui.button("⬆").clicked() {
                                    move_row = Some((*row, true));
                                }
                                if ui.button("⬇").clicked() {
                                    move_row = Some((*row, false));
                                }
                                if ui.selectable_label(selected, label).clicked() {
                                    select_overlay = Some(ov_idx);
                                }
                            });
                        }
                        TypingLayerRow::Surface(surface_idx) => {
                            if let Some(clicked) = self.draw_transform_layer_row(ui, page_idx, surface_idx, *row, &mut move_row) {
                                select_surface = Some(clicked);
                            }
                        }
                        TypingLayerRow::Raster(raster_idx) => {
                            let Some(layer) = self
                                .raster_layers_by_page
                                .get(&page_idx)
                                .and_then(|v| v.get(raster_idx))
                            else {
                                continue;
                            };
                            let selected = self.selected_raster_idx == Some(raster_idx);
                            let label = format!("🖼 {}", layer.name);
                            ui.horizontal(|ui| {
                                if ui.button("⬆").clicked() {
                                    move_row = Some((*row, true));
                                }
                                if ui.button("⬇").clicked() {
                                    move_row = Some((*row, false));
                                }
                                if ui.selectable_label(selected, label).clicked() {
                                    select_raster = Some(raster_idx);
                                }
                            });
                        }
                    }
                }
            });

        if let Some(idx) = select_overlay {
            self.selected_overlay_idx = Some(idx);
            self.selected_raster_idx = None;
            self.selected_raster_page = None;
            self.transform_mode_raster_idx = None;
        }
        if let Some(idx) = select_raster {
            self.select_raster(page_idx, idx);
        }
        if let Some(uid) = select_surface {
            self.select_transform_layer_from_list(page_idx, &uid);
        }
        if let Some(idx) = toggle_overlay_visible {
            self.toggle_overlay_visibility(page_idx, idx);
        }
        // Apply at most one Z change per frame, routing by row kind. Both move helpers route through the
        // shared doc band reorder, so text and rasters interleave correctly. ⬆ raises one step, ⬇ lowers.
        if let Some((row, up)) = move_row {
            match row {
                TypingLayerRow::Overlay(idx) => {
                    self.move_overlay_in_unified_z(page_idx, idx, up)
                }
                TypingLayerRow::Raster(idx) => {
                    self.move_raster_in_unified_z(page_idx, idx, up)
                }
                TypingLayerRow::Surface(idx) => {
                    if let Some(uid) = self.transform_layers.page_surfaces(page_idx).get(idx).map(|surface| surface.uid.clone()) {
                        self.move_node_in_unified_z(page_idx, &uid, up);
                    }
                }
            }
        }
    }

    /// Renders the «Редактирование раскладки» dock tab BODY: the Editing/Preview mode
    /// switch, a red "Выйти", and — only in Editing — the "Векторные" vector-lines params
    /// plus a "Прозрачность превью" slider bound to
    /// `TypingLayoutEditorState::preview_opacity`.
    ///
    /// The surrounding panel belongs to the panel dock (`crates/ms-widgets/src/panel_dock`); this
    /// method only fills the `ui` it is given, and the dock only runs it while the editor
    /// is open. The Editing/Preview switch stays a MODE switch inside the body and is
    /// deliberately not modelled as two dock tabs: the two modes have different side
    /// effects (entering Preview re-renders the layer), which a tab header cannot carry.
    ///
    /// A settled line-param edit (smoothing / direction / distance mode / flip / add-remove
    /// line) re-renders the layer via `rerender_layout_editor_overlay`, like an on-canvas
    /// frame resize.
    pub(crate) fn draw_layout_editor_tab_body(&mut self, ui: &mut egui::Ui) {
        if self.layout_editor.is_none() {
            return;
        }
        let editing = self.layout_editor_editing_active();
        // Set by the vector-lines params sub-panel when a line param settles this frame; the layer
        // is re-rendered afterwards, once the `&mut self` borrows the drawing takes have ended.
        let mut params_changed = false;
        ui.horizontal(|ui| {
            let mode = self
                .layout_editor
                .as_ref()
                .map(|editor| editor.mode)
                .unwrap_or(TypingLayoutEditorMode::Editing);
            if ui
                .selectable_label(
                    mode == TypingLayoutEditorMode::Editing,
                    t!("typing.layout_editor.edit_mode_tab"),
                )
                .clicked()
            {
                self.enter_layout_editor_editing();
            }
            if ui
                .selectable_label(
                    mode == TypingLayoutEditorMode::Preview,
                    t!("typing.layout_editor.preview_mode_tab"),
                )
                .clicked()
            {
                self.enter_layout_editor_preview(ui.ctx());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let exit = egui::Button::new(
                    egui::RichText::new(t!("typing.layout_editor.exit_button"))
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(180, 38, 38));
                if ui.add(exit).clicked() {
                    self.exit_layout_editor();
                }
            });
        });
        // The vector-lines params and the on-canvas preview-opacity control live in this
        // body, but only in Editing mode. No inner scroll area: the dock panel's own body
        // scroll owns the overflow, and a second bounded one would trap the wheel.
        if editing {
            ui.separator();
            ui.label(egui::RichText::new(t!("typing.layout_editor.vector_mode_tab")).strong());
            if let Some(editor) = self.layout_editor.as_mut() {
                params_changed |= draw_layout_editor_vector_lines_tab(ui, editor);
            }
            ui.separator();
            ui.label(t!("typing.layout_editor.preview_opacity_label"));
            if let Some(editor) = self.layout_editor.as_mut() {
                ui.add(
                    WheelSlider::new(&mut editor.preview_opacity, 0.0..=1.0)
                        .wheel_step(0.05)
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                        .show_value(true),
                );
            }
        }
        // A settled line-param edit re-renders the layer, matching the on-canvas
        // frame-resize / point-edit path.
        if params_changed {
            self.rerender_layout_editor_overlay(ui.ctx());
        }
    }

    pub(super) fn begin_layout_editor_for_overlay(&mut self, overlay_idx: usize, view: PageView) {
        let Some(overlay) = self.overlays.get(overlay_idx) else {
            return;
        };
        let geometry = overlay_scene_geometry(overlay, view);
        let page_size = view.page_size_px();
        let saved_vector_layout = overlay.render_data_json.as_ref().and_then(|render_data| {
            text_render_params_from_render_data(render_data)
                .map(|params| params.vector_lines_layout)
        });
        let frame_page_rect = saved_vector_layout
            .as_ref()
            .filter(|layout| {
                layout.width_px > 1 || layout.height_px > 1 || !layout.lines.is_empty()
            })
            .map(|layout| {
                let center = geometry.bounds_rect.center();
                let center_page = view.page_px_from_scene(center);
                frame_rect_from_center_and_size(
                    Pos2::new(center_page[0], center_page[1]),
                    Vec2::new(
                        layout.width_px.max(1) as f32,
                        layout.height_px.max(1) as f32,
                    ),
                    page_size,
                )
            })
            .unwrap_or_else(|| {
                let min_page = view.page_px_from_scene(geometry.bounds_rect.min);
                let max_page = view.page_px_from_scene(geometry.bounds_rect.max);
                Rect::from_min_max(
                    Pos2::new(
                        min_page[0].clamp(0.0, page_size[0].max(1) as f32),
                        min_page[1].clamp(0.0, page_size[1].max(1) as f32),
                    ),
                    Pos2::new(
                        max_page[0].clamp(0.0, page_size[0].max(1) as f32),
                        max_page[1].clamp(0.0, page_size[1].max(1) as f32),
                    ),
                )
            });
        let loaded_lines = saved_vector_layout
            .map(layout_editor_lines_from_vector_layout)
            .filter(|lines| !lines.is_empty())
            .unwrap_or_else(|| {
                vec![TypingLayoutEditorLine::new(
                    t!("typing.layout_editor.line_first_label").to_string(),
                )]
            });
        self.layout_editor = Some(TypingLayoutEditorState {
            overlay_idx,
            page_idx: overlay.page_idx,
            frame_page_rect,
            mode: TypingLayoutEditorMode::Editing,
            active_line_idx: 0,
            lines: loaded_lines,
            frame_drag: None,
            line_drag: None,
            preview_opacity: 0.5,
        });
        self.selected_overlay_idx = Some(overlay_idx);
        self.transform_mode_overlay_idx = None;
        self.drag_state = None;
        self.drag_has_changes = false;
    }

    /// Leaves the vector-line layout editor, writing any pending edit first.
    ///
    /// Leaving the editor IS a focus loss, so this stays an eager flush point. It goes through the
    /// shared `flush_placement_save_if_dirty` so it clears BOTH dirty axes (a layout-editor session can
    /// mark placement dirty as well as `edit_render_data_dirty`) rather than only the render-data one.
    pub(super) fn exit_layout_editor(&mut self) {
        self.flush_placement_save_if_dirty(TypingSaveFlushReason::LayoutEditorExit);
        self.layout_editor = None;
    }

    pub(super) fn enter_layout_editor_editing(&mut self) {
        if let Some(editor) = self.layout_editor.as_mut() {
            editor.mode = TypingLayoutEditorMode::Editing;
        }
    }

    pub(super) fn enter_layout_editor_preview(&mut self, ctx: &egui::Context) {
        let Some(editor) = self.layout_editor.as_mut() else {
            return;
        };
        editor.mode = TypingLayoutEditorMode::Preview;
        self.rerender_layout_editor_overlay(ctx);
    }

    /// Re-renders the edited overlay from the layout editor's current frame + vector lines
    /// and starts a background edit render job, so the on-canvas layer (Preview text, or the
    /// dimmed Editing-mode preview) reflects the new layout. No-op if the editor is closed or
    /// the overlay is not text. Called both when entering Preview and after a completed
    /// Editing-mode line/frame edit.
    ///
    /// While the editor is open the layer's `center_page_px` is synced to the frame center (here
    /// and in `apply_edit_overlay_render_result`) so the resized layer follows the frame instead
    /// of staying centered on its previous position.
    pub(super) fn rerender_layout_editor_overlay(&mut self, ctx: &egui::Context) {
        let (overlay_idx, vector_layout, frame_center) = match self.layout_editor.as_ref() {
            Some(editor) => (
                editor.overlay_idx,
                vector_lines_layout_from_editor(editor),
                editor.frame_page_rect.center(),
            ),
            None => return,
        };
        // Snapshot the centering-assist flag before borrowing the overlay below, so the gated
        // `extra_info` set does not conflict with the `&mut overlay` borrow.
        let centering_assist_enabled = self.centering_assist_enabled;
        let Some(overlay) = self.overlays.get_mut(overlay_idx) else {
            self.layout_editor = None;
            return;
        };
        if overlay.kind != TypingOverlayKind::Text {
            return;
        }
        let Some(render_data_json) = overlay
            .render_data_json
            .as_ref()
            .and_then(|render_data| render_data_with_vector_layout(render_data, &vector_layout))
        else {
            self.set_create_error(ctx, t!("typing.layout_editor.update_vector_params_error"));
            return;
        };
        let Some(mut render_params) = text_render_params_from_render_data(&render_data_json) else {
            self.set_create_error(ctx, t!("typing.layout_editor.build_preview_params_error"));
            return;
        };
        // This re-render lands in the live overlay runtime, so request the renderer's mean/median
        // centers while centering assist is on OR this layer already HAS stored centers ("sticky
        // centers" — they are persisted, and a None result would erase them). Read here, BEFORE the
        // optimistic `overlay.extra` clear further down, which would otherwise hide the sticky bit.
        if centering_assist_enabled || overlay.has_centering_centers() {
            render_params.extra_info = RenderExtraInfoRequest {
                mean_center: true,
                median_center: true,
            };
        }
        let Some(text_images_dir) = self.text_images_save_dir.clone() else {
            self.set_create_error(
                ctx,
                t!("typing.layout_editor.text_images_dir_missing_error"),
            );
            return;
        };

        overlay.render_data_json = Some(render_data_json.clone());
        overlay.user_scale = 1.0;
        overlay.size_px = [
            usize::try_from(vector_layout.width_px).unwrap_or(usize::MAX),
            usize::try_from(vector_layout.height_px).unwrap_or(usize::MAX),
        ];
        // The optimistic resize above invalidates any renderer-computed centers: they were
        // measured against the previous image size, so drawing them against the new size_px
        // would mislead. Cleared here; the matching render result restores fresh extras
        // together with the real size in `apply_edit_overlay_render_result`.
        overlay.extra = RenderedTextExtraInfo::default();
        // While the layout editor is open, the layer must FOLLOW the editor frame instead of
        // staying centered on its previous position. The on-canvas quad is rebuilt as
        // `Rect::from_center_size(center_page_px, size_px)`, so a size change (frame resize, line
        // edit, or Editing->Preview) that leaves `center_page_px` stale drifts the layer off the
        // frame. Sync the center to the frame center here for the optimistic redraw; the authored
        // center is pushed to the doc when the render result lands (`apply_edit_overlay_render_result`).
        overlay.center_page_px = [frame_center.x, frame_center.y];
        self.edit_render_data_dirty = true;
        let edit_request = TypingEditOverlayRequest {
            token: 0,
            latest_token: Arc::clone(&self.edit_render_latest_token),
            overlay_idx,
            file_name: overlay.file_name.clone(),
            text_images_dir,
            user_scale: 1.0,
            rotation_deg: overlay.angle_deg,
            render_params,
            render_data_json,
            font_provider: Arc::clone(&self.font_provider),
        };
        self.start_edit_overlay_render_job(edit_request);
    }

    /// `typing.layout.delete_point` (default Delete): removes the LAST point of the layout editor's
    /// active vector line and re-renders the edited layer. Editing sub-mode only (the command's
    /// context). Returns whether a point was removed.
    pub(super) fn layout_editor_delete_last_point(&mut self, ctx: &egui::Context) -> bool {
        let Some(editor) = self.layout_editor.as_mut() else {
            return false;
        };
        if editor.mode != TypingLayoutEditorMode::Editing {
            return false;
        }
        let line_idx = editor.active_line_idx.min(editor.lines.len().saturating_sub(1));
        let removed = editor.lines.get_mut(line_idx).is_some_and(|line| line.points.pop().is_some());
        if removed {
            self.rerender_layout_editor_overlay(ctx);
        }
        removed
    }

    /// Draws the on-canvas layout-editor overlay for `page_idx` (Editing sub-mode only): the frame
    /// handles, vector lines/dots, and — painted UNDER the frame at `preview_opacity` — the edited
    /// overlay's current rendered text layer, so the artist can trace vector lines over the real text.
    /// No-op when the editor is closed, in Preview, or bound to a different page. Point and frame
    /// gestures resolve through `input` (`tab/input.rs`, sub-context `typing.layout_editor.editing`).
    pub(super) fn draw_layout_editor_on_page(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        view: PageView,
        clip_rect: Rect,
        input: &InputFrame,
    ) {
        let page_idx = view.page_idx;
        let zoom = view.zoom;
        let Some(editor) = self.layout_editor.as_mut() else {
            return;
        };
        if editor.page_idx != page_idx {
            return;
        }
        if editor.mode != TypingLayoutEditorMode::Editing {
            return;
        }
        if editor.overlay_idx >= self.overlays.len() {
            self.layout_editor = None;
            return;
        }
        ensure_layout_editor_has_line(editor);
        let page_size = view.page_size_px();
        let frame_scene = layout_editor_frame_scene_rect(editor.frame_page_rect, view);
        let line_rect_response = ui.interact(
            frame_scene,
            Id::new(("typing_layout_editor_lines", editor.overlay_idx)),
            Sense::click_and_drag(),
        );
        let active_line_idx = editor
            .active_line_idx
            .min(editor.lines.len().saturating_sub(1));
        editor.active_line_idx = active_line_idx;
        // Re-render the overlay only once a discrete layout edit settles this frame
        // (point add/move/delete, or frame resize below), never mid-drag.
        let mut needs_rerender = handle_layout_editor_vector_canvas_input(
            editor,
            active_line_idx,
            frame_scene,
            view,
            &line_rect_response,
            ctx,
            input,
        );

        let frame_scene = layout_editor_frame_scene_rect(editor.frame_page_rect, view);
        for (handle, handle_pos) in layout_frame_handle_points(frame_scene) {
            let handle_rect = Rect::from_center_size(
                handle_pos,
                Vec2::splat(TEXT_LAYOUT_EDITOR_FRAME_HANDLE_RADIUS_PX * 4.0),
            );
            let response = ui.interact(
                handle_rect,
                Id::new((
                    "typing_layout_editor_frame_handle",
                    editor.overlay_idx,
                    handle,
                )),
                Sense::drag(),
            );
            let pointer_page = response.interact_pointer_pos().map(|pos| {
                let page = view.page_px_from_scene(pos);
                Pos2::new(page[0], page[1])
            });
            let resize_started = input
                .gesture_for(&response, &[(input::TARGET_LAYOUT_HANDLE, true)])
                .is_some_and(|hit| hit.action == input::LAYOUT_RESIZE_FRAME && hit.phase == HitPhase::DragStarted);
            if resize_started
                && let Some(pointer_page) = pointer_page
            {
                editor.frame_drag = Some(TypingLayoutFrameDragState {
                    handle,
                    pointer_start_page_px: pointer_page,
                    start_rect: editor.frame_page_rect,
                });
            }
            if response.dragged()
                && let (Some(drag), Some(pointer_page)) = (editor.frame_drag, pointer_page)
                && drag.handle == handle
            {
                let delta = pointer_page - drag.pointer_start_page_px;
                editor.frame_page_rect =
                    apply_layout_frame_drag(drag.start_rect, drag.handle, delta, page_size);
                clamp_layout_editor_points_to_frame(editor);
                ctx.request_repaint();
            }
            if response.drag_stopped()
                && editor.frame_drag.is_some_and(|drag| drag.handle == handle)
            {
                editor.frame_drag = None;
                // Frame resize changes the layout box -> re-render the preview layer.
                needs_rerender = true;
            }
        }

        // Copy the disjoint editor fields before touching `self.overlays`: `editor`
        // borrows `self.layout_editor`, so reading `self.overlays` alongside it is
        // allowed under NLL only because these are separate fields of `self`.
        let overlay_idx = editor.overlay_idx;
        let preview_opacity = editor.preview_opacity;

        let painter = ui.painter().with_clip_rect(clip_rect);
        // Render the edited overlay's current rendered text layer dimmed UNDER the
        // frame+dots so the artist can trace the vector lines over the real text.
        // Clamp is proven to keep the product in [0,255]; the cast cannot lose data.
        let alpha = (preview_opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
        if alpha > 0
            && let Some(overlay) = self.overlays.get_mut(overlay_idx)
        {
            let geometry = overlay_scene_geometry(overlay, view);
            if let Some(tiles) = overlay.texture.as_mut() {
                tiles.paint_scene_mesh(
                    &painter,
                    &geometry.mesh_scene,
                    geometry.mesh_cols,
                    geometry.mesh_rows,
                    Color32::from_white_alpha(alpha),
                );
            }
        }
        draw_layout_editor_frame(&painter, frame_scene);
        draw_layout_editor_vector_lines(&painter, frame_scene, zoom, editor);

        // `editor` (and `painter`) are no longer borrowed past this point, so re-rendering
        // (which needs `&mut self`) is safe. Runs after a completed line/frame edit so the
        // dimmed preview texture updates once the drag finishes.
        if needs_rerender {
            self.rerender_layout_editor_overlay(ctx);
        }
    }
}
