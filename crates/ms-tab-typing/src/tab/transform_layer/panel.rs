/*
File: tab/transform_layer/panel.rs

Purpose:
Body of the «Слой трансформации» dock tab (`typing.transform_layer`): the parameters of the
selected transformation layer — its name, its transform type (raster; vector shown but disabled
until vector warping exists), the SOURCE shape presets (rectangle / triangle / ellipse at the current
source size), how to add and remove source vertices on the canvas, the two view checkboxes
(«Видимость сетки» / «Видимость исходника»: tab view preferences, not doc data), and its deletion.
Every layer change is one doc edit through `with_surface_doc` (recorded and persisted there).

Notes:
The dock owns the panel (position, size, collapse); this file only fills the `ui` it is given. All
text comes from `typing.transform_layer.*` keys; binding names come from the registry labels.
*/

use super::create::SourcePreset;
use super::*;
use ms_models::layer_model::surface::{SurfaceEditError, SurfaceParamsValue};

/// What the body asked for this frame (applied after drawing, outside the borrows of the drawing).
#[derive(Debug, Clone)]
enum PanelAction {
    Rename(String),
    SetKind(SurfaceTransformKind),
    Preset(SourcePreset),
    Delete,
}

impl TypingTextOverlayLayer {
    /// Renders the «Слой трансформации» dock tab body for the selected transformation layer (a
    /// hint when it is gone).
    pub(in crate::tab) fn draw_transform_layer_tab_body(&mut self, ui: &mut egui::Ui) {
        let Some((page_idx, uid)) = self.transform_layers.selected().map(|(page, uid)| (page, uid.to_owned())) else {
            ui.weak(t!("typing.transform_layer.no_selection_hint"));
            return;
        };
        let Some(surface) = self.transform_layers.surface(page_idx, &uid).cloned() else {
            ui.weak(t!("typing.transform_layer.no_selection_hint"));
            return;
        };
        let mut action: Option<PanelAction> = None;
        let active = surface.homography.is_some();
        if !active {
            ui.colored_label(ms_theme::status::WARNING, t!("typing.transform_layer.inert_warning"));
        }

        // Name: edited in a buffer, written when the field loses focus (one step per rename).
        ui.horizontal(|ui| {
            ui.label(t!("typing.transform_layer.name_label"));
            let buffer = match &mut self.transform_layers.name_edit {
                Some((page, edit_uid, text)) if *page == page_idx && *edit_uid == uid => text,
                slot => &mut slot.insert((page_idx, uid.clone(), surface.name.clone())).2,
            };
            let response = ui.add(egui::TextEdit::singleline(buffer).id_salt(("typing.transform_layer.name_label", uid.as_str())).desired_width(f32::INFINITY));
            if response.lost_focus() && *buffer != surface.name {
                action = Some(PanelAction::Rename(buffer.clone()));
            }
        });

        // Transform type: raster now; vector is shown, disabled, with the reason.
        ui.horizontal(|ui| {
            ui.label(t!("typing.transform_layer.kind_label"));
            let raster = matches!(surface.transform_kind, SurfaceTransformKind::Raster);
            if ui.radio(raster, t!("typing.transform_layer.kind_raster")).clicked() && !raster {
                action = Some(PanelAction::SetKind(SurfaceTransformKind::Raster));
            }
            let vector = matches!(surface.transform_kind, SurfaceTransformKind::Vector);
            ui.add_enabled(false, egui::RadioButton::new(vector, t!("typing.transform_layer.kind_vector")))
                .on_disabled_hover_text(t!("typing.transform_layer.vector_later_hint"));
        });

        // View preferences of the canvas editor (not doc data): the selected layer's outline is drawn
        // even with both off.
        ui.separator();
        let mut grid_visible = self.transform_layers.grid_visible();
        let mut source_visible = self.transform_layers.source_visible();
        let grid_changed = ui.checkbox(&mut grid_visible, t!("typing.transform_layer.grid_visible_checkbox")).changed();
        let source_changed = ui.checkbox(&mut source_visible, t!("typing.transform_layer.source_visible_checkbox")).changed();
        if grid_changed || source_changed {
            self.transform_layers.set_view(grid_visible, source_visible);
        }

        ui.separator();
        ui.label(t!("typing.transform_layer.source_shape_label"));
        ui.horizontal_wrapped(|ui| {
            let presets = [
                (SourcePreset::Rectangle, t!("typing.transform_layer.preset_rectangle_button")),
                (SourcePreset::Triangle, t!("typing.transform_layer.preset_triangle_button")),
                (SourcePreset::Ellipse, t!("typing.transform_layer.preset_ellipse_button")),
            ];
            for (preset, label) in presets {
                if ui.add_enabled(active, egui::Button::new(label)).clicked() {
                    action = Some(PanelAction::Preset(preset));
                }
            }
        });
        ui.weak(tf!(
            "typing.transform_layer.source_vertices_hint",
            add = self.input_labels.transform_layer_add_vertex.as_str(),
            remove = self.input_labels.transform_layer_vertex_menu.as_str()
        ));

        ui.separator();
        if ui.button(t!("typing.transform_layer.delete_button")).clicked() {
            action = Some(PanelAction::Delete);
        }

        match action {
            Some(PanelAction::Rename(name)) => self.set_surface_params_recorded(page_idx, &surface, SurfaceParamsValue { name, visible: surface.visible, transform_kind: surface.transform_kind.clone() }),
            Some(PanelAction::SetKind(kind)) => self.set_surface_params_recorded(page_idx, &surface, SurfaceParamsValue { name: surface.name.clone(), visible: surface.visible, transform_kind: kind }),
            Some(PanelAction::Preset(preset)) => self.apply_source_preset(page_idx, &uid, preset),
            Some(PanelAction::Delete) => self.remove_transform_layer(page_idx, &uid),
            None => {}
        }
    }

    /// One «Слои» row of transformation layer `surface_idx` of `page_idx`: ⬆/⬇ (unified Z, into
    /// `move_row`) and its selectable name, dimmed while the edit mode is off; it has no eye (it
    /// renders nothing). Returns the uid when the name was clicked.
    pub(in crate::tab) fn draw_transform_layer_row(
        &self,
        ui: &mut egui::Ui,
        page_idx: usize,
        surface_idx: usize,
        row: TypingLayerRow,
        move_row: &mut Option<(TypingLayerRow, bool)>,
    ) -> Option<String> {
        let surface = self.transform_layers.page_surfaces(page_idx).get(surface_idx)?;
        let selected = self.transform_layers.selected().is_some_and(|(page, uid)| page == page_idx && uid == surface.uid);
        let label = tf!("typing.layers.surface_row_label", name = surface.name.as_str());
        let label = if self.transform_layers.mode_open() { egui::RichText::new(label) } else { egui::RichText::new(label).weak() };
        let mut clicked = None;
        ui.horizontal(|ui| {
            if ui.button("⬆").clicked() {
                *move_row = Some((row, true));
            }
            if ui.button("⬇").clicked() {
                *move_row = Some((row, false));
            }
            if ui.selectable_label(selected, label).on_hover_text(t!("typing.layers.surface_row_hint")).clicked() {
                clicked = Some(surface.uid.clone());
            }
        });
        clicked
    }

    /// A click on a transformation layer's «Слои» row: selects it and switches the edit mode on (the
    /// panel owns the flag; applied by the next mode sync).
    pub(in crate::tab) fn select_transform_layer_from_list(&mut self, page_idx: usize, uid: &str) {
        self.select_transform_layer(page_idx, uid);
        self.transform_layers.mode_on_request = true;
    }

    /// Writes the name / visibility / transform kind of `surface` (one `SurfaceParams` step, page
    /// persisted). The name buffer is dropped so the field shows the doc's value again.
    fn set_surface_params_recorded(&mut self, page_idx: usize, surface: &ProjectedSurface, params: SurfaceParamsValue) {
        ms_log::trace_log!(cat::TYPING, "transform_layer params page={} uid={}", page_idx, surface.uid);
        let uid = surface.uid.clone();
        let written = self.with_surface_doc(page_idx, |doc| {
            let op = doc.set_surface_params(page_idx, &uid, params)?;
            doc.record_edit(op);
            Ok::<(), SurfaceEditError>(())
        });
        if let Some(Err(err)) = written {
            ms_log::runtime_log::log_warn(format!("[typing] transformation layer {uid} on page {page_idx}: parameters not written: {err}"));
            self.pending_status_error = Some(t!("typing.transform_layer.shape_refused_error").to_string());
        }
        self.transform_layers.name_edit = None;
    }
}
