/*
File: tab/transform_layer/panel.rs

Purpose:
Body of the «Слой трансформации» dock tab (`typing.transform_layer`): the parameters of the
selected transformation layer — its name, its transform type («Растровый» / «Векторный»: bound
texts drawn as warped glyph outlines, `vector.rs`; a note per reason when some fell back to
raster), its mapping «Режим» («Перспектива» / «Сетка по прямоугольнику» /
«Сетка по контуру»; to perspective keeps only the four corners, the undo step restores the grid)
with, in «Сетка по прямоугольнику», the lattice size («Ручек по горизонтали» / «Ручек по вертикали»,
written once the widget interaction ends, one undo step) and «Внутренние ручки», and in «Сетка по
контуру» the handle density («Ручек на сторону» of a polygon source / «Ручек по контуру» of a smooth
one) and «Внутренние кольца», offered only within the model's handle budget (written the same
deferred way, one undo step), the SOURCE shape presets (rectangle / triangle / smooth ellipse at the
current source size) with the ellipse's «Количество ручек» and «Поворот» (remembered tab state; a
change regenerates a smooth source once the widget interaction ends, one undo step), how to add and
remove source vertices on the canvas, the two view checkboxes
(«Видимость сетки» / «Видимость исходника»: tab view preferences, not doc data), and its deletion.
Every layer change is one doc edit through `with_surface_doc` (recorded and persisted there).

Notes:
The dock owns the panel (position, size, collapse); this file only fills the `ui` it is given. All
text comes from `typing.transform_layer.*` keys; binding names come from the registry labels.
*/

use super::create::{ELLIPSE_HANDLES_MAX, ELLIPSE_HANDLES_MIN, ELLIPSE_ROTATION_RESOLUTION_DEG, SourcePreset, SurfaceWrite, clamp_ellipse_rotation, ellipse_rotation_max_deg};
use super::*;
use ms_models::layer_model::surface::contour::{self, CONTOUR_MAX_COUNT, CONTOUR_MAX_PER_SIDE, CONTOUR_MAX_RINGS, CONTOUR_MIN_COUNT};
use ms_models::layer_model::surface::mesh::{MESH_MAX_SIDE, MESH_MIN_SIDE};
use ms_models::layer_model::surface::{ContourDensity, ContourGrid, MeshGrid, SurfaceEditError, SurfaceMode, SurfaceParamsValue};
use super::vector::VectorFallback;
use ms_widgets::{WheelSlider, WheelSpinBox};

/// What the body asked for this frame (applied after drawing, outside the borrows of the drawing).
#[derive(Debug, Clone)]
enum PanelAction {
    Rename(String),
    SetKind(SurfaceTransformKind),
    Preset(SourcePreset),
    /// The ellipse parameters of this smooth source `(page, uid)` were committed: regenerate it.
    RegenerateEllipse(usize, String),
    /// A geometry write of the mapping parameters (mode, lattice size, interior handles, contour
    /// counts) to
    /// transformation layer `(page, uid)`.
    Write(usize, String, SurfaceWrite),
    Delete,
}

/// The write of the «Режим» switch: `chosen` when it differs from the layer's `current` mode (the
/// model rewrites the same grid on an unchanged mode, so that is never sent).
#[must_use]
pub(super) fn mode_write(current: SurfaceMode, chosen: SurfaceMode) -> Option<SurfaceWrite> {
    (current != chosen).then_some(SurfaceWrite::Mode(chosen))
}

/// The write of the lattice size fields: `(cols, rows)` clamped into `MESH_MIN_SIDE..=MESH_MAX_SIDE`,
/// `None` when that is the lattice's current size (a wheel up and back down writes nothing).
#[must_use]
pub(super) fn mesh_size_write(current: &MeshGrid, cols: usize, rows: usize) -> Option<SurfaceWrite> {
    let (cols, rows) = (cols.clamp(MESH_MIN_SIDE, MESH_MAX_SIDE), rows.clamp(MESH_MIN_SIDE, MESH_MAX_SIDE));
    ((cols, rows) != (current.cols, current.rows)).then_some(SurfaceWrite::MeshSize { cols, rows })
}

/// The «Режим» radios in their order.
pub(super) const MODE_CHOICES: [SurfaceMode; 3] = [SurfaceMode::Perspective, SurfaceMode::Mesh, SurfaceMode::Contour];

/// The «Режим» radio label of `mode`.
fn mode_label(mode: SurfaceMode) -> &'static str {
    match mode {
        SurfaceMode::Perspective => t!("typing.transform_layer.mode_perspective"),
        SurfaceMode::Mesh => t!("typing.transform_layer.mode_rect_grid"),
        SurfaceMode::Contour => t!("typing.transform_layer.mode_contour_grid"),
    }
}

/// The range of the contour density field for a source of kind `density` (its variant): extra
/// handles per side of a polygon source, or handles along a smooth one.
#[must_use]
pub(super) fn contour_density_range(density: ContourDensity) -> std::ops::RangeInclusive<usize> {
    match density {
        ContourDensity::PerSide(_) => 0..=CONTOUR_MAX_PER_SIDE,
        ContourDensity::Count(_) => CONTOUR_MIN_COUNT..=CONTOUR_MAX_COUNT,
    }
}

/// The ranges the contour fields offer on `current` with the fields at `density` / `rings`: each
/// field's own range (`contour_density_range`, `0..=CONTOUR_MAX_RINGS`) cut to the values whose grid
/// stays within the model's handle budget (`contour::within_handle_budget` of
/// `contour::boundary_handles` for the source's vertex count) with the OTHER field as it is. A range
/// whose every value is over the budget collapses to its first value (the model then refuses it).
#[must_use]
pub(super) fn contour_count_ranges(current: &ContourGrid, density: usize, rings: usize) -> (std::ops::RangeInclusive<usize>, std::ops::RangeInclusive<usize>) {
    let smooth = current.density.is_smooth();
    // A polygon source's vertices are the grid's side starts; a smooth count needs none.
    let vertices = current.side_starts().len();
    let fits = |density: usize, rings: usize| contour::boundary_handles(vertices, ContourDensity::of(smooth, density)).is_some_and(|ring_len| contour::within_handle_budget(ring_len, rings));
    let base = contour_density_range(current.density);
    let density_max = base.clone().rev().find(|d| fits(*d, rings)).unwrap_or(*base.start());
    let rings_max = (0..=CONTOUR_MAX_RINGS).rev().find(|r| fits(density, *r)).unwrap_or(0);
    (*base.start()..=density_max, 0..=rings_max)
}

/// The write of the contour count fields: `rings` clamped into `0..=CONTOUR_MAX_RINGS`, then
/// `density` and `rings` into their budget-cut ranges (`contour_count_ranges`); `None` when that is
/// the grid's current pair (a wheel up and back down writes nothing).
#[must_use]
pub(super) fn contour_counts_write(current: &ContourGrid, density: usize, rings: usize) -> Option<SurfaceWrite> {
    let rings = rings.min(CONTOUR_MAX_RINGS);
    let (density_range, _) = contour_count_ranges(current, density, rings);
    let density = density.clamp(*density_range.start(), *density_range.end());
    let (_, rings_range) = contour_count_ranges(current, density, rings);
    let rings = rings.min(*rings_range.end());
    ((density, rings) != (current.density.value(), current.rings)).then_some(SurfaceWrite::ContourCounts { density, rings })
}

/// The panel's words for why a text of a «Векторный» layer is drawn as raster.
fn vector_fallback_label(reason: VectorFallback) -> &'static str {
    match reason {
        VectorFallback::ColorGlyphs => t!("typing.transform_layer.vector_fallback_color_glyphs"),
        VectorFallback::Effect => t!("typing.transform_layer.vector_fallback_effect"),
        VectorFallback::TooLarge => t!("typing.transform_layer.vector_fallback_too_large"),
        VectorFallback::Stale => t!("typing.transform_layer.vector_fallback_stale"),
        VectorFallback::Other => t!("typing.transform_layer.vector_fallback_other"),
    }
}

/// Whether the user is still working a panel widget: pressed on or focused (typing). A deferred
/// commit waits for every widget of its group to be idle.
fn widget_interacting(response: &egui::Response) -> bool {
    response.is_pointer_button_down_on() || response.has_focus()
}

/// The panel's deferred-commit rule (the ellipse parameters, the lattice size, the contour counts): the value pending in
/// `pending`, taken for writing once no widget of its group is `interacting` any more — so a wheel
/// notch commits at once, a drag on release and typed text on leaving the field, each as ONE step.
#[must_use]
pub(super) fn take_when_idle<T>(interacting: bool, pending: &mut Option<T>) -> Option<T> {
    if interacting { None } else { pending.take() }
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
        let active = surface.active_mapping.is_some();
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

        // Transform type: raster, or vector (bound texts as page vectors, `vector::vector_route`).
        ui.horizontal(|ui| {
            ui.label(t!("typing.transform_layer.kind_label"));
            let raster = matches!(surface.transform_kind, SurfaceTransformKind::Raster);
            if ui.radio(raster, t!("typing.transform_layer.kind_raster")).clicked() && !raster {
                action = Some(PanelAction::SetKind(SurfaceTransformKind::Raster));
            }
            let vector = matches!(surface.transform_kind, SurfaceTransformKind::Vector);
            if ui.radio(vector, t!("typing.transform_layer.kind_vector")).on_hover_text(t!("typing.transform_layer.kind_vector_tooltip")).clicked() && !vector {
                action = Some(PanelAction::SetKind(SurfaceTransformKind::Vector));
            }
        });
        // Which bound texts of a «Векторный» layer the vector render refused, by reason.
        if matches!(surface.transform_kind, SurfaceTransformKind::Vector) {
            for (reason, count) in self.surface_vector_fallbacks(page_idx, &uid) {
                ui.weak(tf!("typing.transform_layer.vector_fallback_note", count = count, reason = vector_fallback_label(reason)));
            }
        }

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
            let ellipse = SourcePreset::Ellipse { handles: self.transform_layers.ellipse_handles(), rotation_deg: self.transform_layers.ellipse_rotation_deg() };
            let presets = [
                (SourcePreset::Rectangle, t!("typing.transform_layer.preset_rectangle_button")),
                (SourcePreset::Triangle, t!("typing.transform_layer.preset_triangle_button")),
                (ellipse, t!("typing.transform_layer.preset_ellipse_button")),
            ];
            for (preset, label) in presets {
                if ui.add_enabled(active, egui::Button::new(label)).clicked() {
                    action = Some(PanelAction::Preset(preset));
                }
            }
        });
        if let Some(regenerate) = self.draw_ellipse_params(ui, page_idx, &uid, &surface, active) {
            action = Some(regenerate);
        }
        ui.weak(tf!(
            "typing.transform_layer.source_vertices_hint",
            add = self.input_labels.transform_layer_add_vertex.as_str(),
            remove = self.input_labels.transform_layer_vertex_menu.as_str()
        ));

        // The mapping block («Режим» and the lattice) follows the source it warps.
        ui.separator();
        if let Some(write) = self.draw_mapping_params(ui, page_idx, &uid, &surface) {
            action = Some(write);
        }

        ui.separator();
        if ui.button(t!("typing.transform_layer.delete_button")).clicked() {
            action = Some(PanelAction::Delete);
        }

        match action {
            Some(PanelAction::Rename(name)) => self.set_surface_params_recorded(page_idx, &surface, SurfaceParamsValue { name, visible: surface.visible, transform_kind: surface.transform_kind.clone() }),
            Some(PanelAction::SetKind(kind)) => self.set_surface_params_recorded(page_idx, &surface, SurfaceParamsValue { name: surface.name.clone(), visible: surface.visible, transform_kind: kind }),
            Some(PanelAction::Preset(preset)) => {
                self.apply_source_preset(page_idx, &uid, preset);
            }
            Some(PanelAction::RegenerateEllipse(page, target)) => {
                self.regenerate_smooth_ellipse(page, &target);
            }
            Some(PanelAction::Write(page, target, write)) => {
                self.write_surface_edit(page, &target, write);
            }
            Some(PanelAction::Delete) => self.remove_transform_layer(page_idx, &uid),
            None => {}
        }
    }

    /// The ellipse parameters «Количество ручек» / «Поворот». The count shows the selected source's
    /// control count while that source is smooth (and no change is pending), else the remembered
    /// count; the rotation is always the remembered one (a source stores none). A change is
    /// remembered at once (a count change clamps the rotation); on a smooth source it is also marked
    /// pending and committed as ONE regeneration when neither widget is pressed or focused any more
    /// (a wheel notch commits at once, a drag on release, typed text on leaving the field). Returns
    /// the regeneration to run.
    fn draw_ellipse_params(&mut self, ui: &mut egui::Ui, page_idx: usize, uid: &str, surface: &ProjectedSurface, active: bool) -> Option<PanelAction> {
        let smooth_count = surface.source.as_ref().filter(|src| active && src.smooth).map(|src| src.points.len());
        let pending = self.transform_layers.ellipse_commit_pending.is_some();
        let mut handles = match (pending, smooth_count) {
            (false, Some(count)) => count,
            (true, _) | (false, None) => self.transform_layers.ellipse_handles(),
        };
        let mut rotation = clamp_ellipse_rotation(self.transform_layers.ellipse_rotation_deg(), handles);
        let mut changed = false;
        let mut interacting = false;
        ui.horizontal(|ui| {
            ui.label(t!("typing.transform_layer.ellipse_handles_label"));
            let response = ui.add_enabled(active, WheelSpinBox::new(&mut handles).range(ELLIPSE_HANDLES_MIN..=ELLIPSE_HANDLES_MAX));
            changed |= response.changed();
            interacting |= widget_interacting(&response);
        });
        ui.horizontal(|ui| {
            ui.label(t!("typing.transform_layer.ellipse_rotation_label"));
            let slider = WheelSlider::new(&mut rotation, 0.0..=ellipse_rotation_max_deg(handles)).step_by(f64::from(ELLIPSE_ROTATION_RESOLUTION_DEG)).suffix("°");
            let response = ui.add_enabled(active, slider);
            changed |= response.changed();
            interacting |= widget_interacting(&response);
        });
        if changed {
            self.transform_layers.set_ellipse_params(handles, rotation);
            if smooth_count.is_some() {
                self.transform_layers.ellipse_commit_pending = Some((page_idx, uid.to_owned()));
            }
        }
        let (page, target) = take_when_idle(interacting, &mut self.transform_layers.ellipse_commit_pending)?;
        ms_log::trace_log!(cat::TYPING, "transform_layer ellipse params commit page={} uid={} handles={} rotation={:.1}", page, target, self.transform_layers.ellipse_handles(), self.transform_layers.ellipse_rotation_deg());
        Some(PanelAction::RegenerateEllipse(page, target))
    }

    /// The mapping parameters: the «Режим» switch (`MODE_CHOICES`, written at once), on a
    /// rectangle-grid layer the lattice size and «Внутренние ручки», on a contour-grid layer its
    /// counts (`draw_contour_params`). The size fields show the pending size of THIS layer while one
    /// is pending, else the lattice's; a change is kept pending and written as ONE
    /// `set_surface_mesh_size` step once neither field is pressed or focused (`take_when_idle`, as
    /// the ellipse parameters). Disabled on an inert layer. Returns the write.
    fn draw_mapping_params(&mut self, ui: &mut egui::Ui, page_idx: usize, uid: &str, surface: &ProjectedSurface) -> Option<PanelAction> {
        let grid = surface.editable().map(|(grid, _)| grid);
        let mut action = None;
        // Wrapped: the three labels do not fit a narrow dock beside «Режим».
        ui.horizontal_wrapped(|ui| {
            ui.label(t!("typing.transform_layer.mode_label"));
            let current = grid.as_ref().map(SurfaceGrid::mode);
            for mode in MODE_CHOICES {
                let selected = current == Some(mode);
                let clicked = ui.add_enabled(current.is_some(), egui::RadioButton::new(selected, mode_label(mode))).clicked();
                if clicked && let Some(write) = current.and_then(|current| mode_write(current, mode)) {
                    action = Some(PanelAction::Write(page_idx, uid.to_owned(), write));
                }
            }
        });
        // The lattice fields exist only in «Сетка по прямоугольнику»; with none drawn nothing is being worked, so a
        // size still pending (for a layer the selection left) is committed now.
        let mut interacting = false;
        if let Some(SurfaceGrid::Mesh(mesh)) = &grid {
            let (mut cols, mut rows) = match &self.transform_layers.mesh_size_pending {
                Some((page, target, cols, rows)) if *page == page_idx && target == uid => (*cols, *rows),
                Some(_) | None => (mesh.cols, mesh.rows),
            };
            let mut changed = false;
            for (label, value) in [(t!("typing.transform_layer.mesh_cols_label"), &mut cols), (t!("typing.transform_layer.mesh_rows_label"), &mut rows)] {
                ui.horizontal(|ui| {
                    ui.label(label);
                    let response = ui.add(WheelSpinBox::new(value).range(MESH_MIN_SIDE..=MESH_MAX_SIDE));
                    changed |= response.changed();
                    interacting |= widget_interacting(&response);
                });
            }
            if changed {
                self.transform_layers.mesh_size_pending = Some((page_idx, uid.to_owned(), cols, rows));
            }
            let mut interior = mesh.interior;
            if ui.checkbox(&mut interior, t!("typing.transform_layer.mesh_interior_checkbox")).changed() {
                action = Some(PanelAction::Write(page_idx, uid.to_owned(), SurfaceWrite::MeshInterior(interior)));
            }
        }
        if let Some((page, target, cols, rows)) = take_when_idle(interacting, &mut self.transform_layers.mesh_size_pending) {
            // The size is resampled from the target's CURRENT lattice (it may be another layer's,
            // when the selection moved on while the field was focused).
            let current = self.transform_layers.surface(page, &target).and_then(ProjectedSurface::editable).and_then(|(grid, _)| match grid {
                SurfaceGrid::Mesh(current) => Some(current),
                SurfaceGrid::Quad(_) | SurfaceGrid::Contour(_) => None,
            });
            if let Some(write) = current.and_then(|current| mesh_size_write(&current, cols, rows)) {
                ms_log::trace_log!(cat::TYPING, "transform_layer mesh size commit page={} uid={} cols={} rows={}", page, target, cols, rows);
                action = Some(PanelAction::Write(page, target, write));
            }
        }
        if let Some(write) = self.draw_contour_params(ui, page_idx, uid, grid.as_ref()) {
            action = Some(write);
        }
        action
    }

    /// The contour counts of a contour-grid layer: the density field — «Ручек на сторону» on a
    /// polygon source, «Ручек по контуру» on a smooth one (the grid's `ContourDensity` kind follows
    /// the source's; `contour_density_range`) — and «Внутренние кольца». Shown only in that mode;
    /// pending and committed as ONE `set_surface_contour_counts` step once neither field is pressed
    /// or focused (`take_when_idle`, as the lattice size; with no field drawn a pending pair is
    /// committed at once). Returns the write.
    fn draw_contour_params(&mut self, ui: &mut egui::Ui, page_idx: usize, uid: &str, grid: Option<&SurfaceGrid>) -> Option<PanelAction> {
        let mut interacting = false;
        if let Some(SurfaceGrid::Contour(contour)) = grid {
            let (mut density, mut rings) = match &self.transform_layers.contour_counts_pending {
                Some((page, target, density, rings)) if *page == page_idx && target == uid => (*density, *rings),
                Some(_) | None => (contour.density.value(), contour.rings),
            };
            let density_label = match contour.density {
                ContourDensity::PerSide(_) => t!("typing.transform_layer.contour_per_side_label"),
                ContourDensity::Count(_) => t!("typing.transform_layer.contour_count_label"),
            };
            let mut changed = false;
            // Each field offers only the values the handle budget allows with the other as it is.
            let (density_range, rings_range) = contour_count_ranges(contour, density, rings);
            for (label, value, range) in [(density_label, &mut density, density_range), (t!("typing.transform_layer.contour_rings_label"), &mut rings, rings_range)] {
                ui.horizontal(|ui| {
                    ui.label(label);
                    let response = ui.add(WheelSpinBox::new(value).range(range));
                    changed |= response.changed();
                    interacting |= widget_interacting(&response);
                });
            }
            if changed {
                self.transform_layers.contour_counts_pending = Some((page_idx, uid.to_owned(), density, rings));
            }
        }
        let (page, target, density, rings) = take_when_idle(interacting, &mut self.transform_layers.contour_counts_pending)?;
        // Resampled from the target's CURRENT contour grid (the selection may have moved on).
        let current = self.transform_layers.surface(page, &target).and_then(ProjectedSurface::editable).and_then(|(grid, _)| match grid {
            SurfaceGrid::Contour(current) => Some(current),
            SurfaceGrid::Quad(_) | SurfaceGrid::Mesh(_) => None,
        })?;
        let write = contour_counts_write(&current, density, rings)?;
        ms_log::trace_log!(cat::TYPING, "transform_layer contour counts commit page={} uid={} density={} rings={}", page, target, density, rings);
        Some(PanelAction::Write(page, target, write))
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
