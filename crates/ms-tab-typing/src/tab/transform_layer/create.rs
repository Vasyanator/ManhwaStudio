/*
File: tab/transform_layer/create.rs

Purpose:
Creation of transformation layers and their geometry writes: a new layer at a page point (the page
menu's «Создать слой трансформации»: a square grid with a rectangle source of its pixel size), the
one funnel of grid / source / source-display writes (`write_surface_edit`, one undo step each), the
source shape presets of the dock tab (rectangle, triangle, ellipse at the current source size),
removal, the per-frame mode / request sync with the Actions panel, and the page menu's «Создать
текст» (a create editor centred on the click).

Main items:
- `default_quad_side`, `default_quad`, `quad_uv_size`, `free_default_name`, `SourcePreset` +
  `preset_source` (pure, unit-tested); `SurfaceWrite`;
- `TypingTextOverlayLayer::{create_transform_layer_at, write_surface_edit, apply_source_preset,
  remove_transform_layer, sync_transform_layer_mode, transform_layer_tab_wanted}`.
*/

use super::*;
use ms_models::layer_model::surface::{SurfaceEditError, SurfaceSpec, source};

/// Side of a new transformation layer's square quad, as a fraction of the visible canvas area's
/// shorter side (page px at the current zoom), so the layer is square and fits the view on any page
/// shape — a long webtoon page included.
const NEW_LAYER_VIEWPORT_FRACTION: f32 = 0.35;
/// Fallback when no viewport was measured yet: a fraction of the page's shorter side.
const NEW_LAYER_PAGE_FRACTION: f32 = 0.4;
/// Smallest side of a new layer's quad, page px (a tiny page still gets a usable layer).
const NEW_LAYER_MIN_SIDE_PX: f32 = 32.0;
/// Width of the create editor «Создать текст» opens, as a fraction of the page width (there is no
/// rectangle to take it from).
const CREATE_TEXT_WIDTH_FRACTION: f32 = 0.3;
/// Height of that editor relative to its width (only the editor's look; the text wraps by width).
const CREATE_TEXT_HEIGHT_RATIO: f32 = 0.5;

/// Side (page px) of a new layer's square quad: `NEW_LAYER_VIEWPORT_FRACTION` of the visible
/// canvas area's shorter side in page px (`viewport_min_side_px`, i.e. screen size / zoom), or
/// `NEW_LAYER_PAGE_FRACTION` of the page's shorter side while no viewport is known; never below
/// `NEW_LAYER_MIN_SIDE_PX`.
#[must_use]
pub(super) fn default_quad_side(viewport_min_side_px: Option<f32>, page_size: [usize; 2]) -> f32 {
    // Page sides are far below 2^24: the conversions are exact.
    let page_min_side = page_size[0].min(page_size[1]) as f32;
    let side = viewport_min_side_px
        .filter(|side| side.is_finite() && *side > 0.0)
        .map_or(page_min_side * NEW_LAYER_PAGE_FRACTION, |side| side * NEW_LAYER_VIEWPORT_FRACTION);
    side.max(NEW_LAYER_MIN_SIDE_PX)
}

/// The default mapping quad of a new layer: an axis-aligned square of side `side_px` centred on
/// `centre` (clockwise TL, TR, BR, BL).
#[must_use]
pub(super) fn default_quad(centre: [f32; 2], side_px: f32) -> [[f32; 2]; 4] {
    let half = side_px * 0.5;
    let [cx, cy] = centre;
    [[cx - half, cy - half], [cx + half, cy - half], [cx + half, cy + half], [cx - half, cy + half]]
}

/// The flat size of a quad's surface: the lengths of its top (TL -> TR) and left (TL -> BL) edges,
/// so text keeps its page-px size on an un-foreshortened layer.
#[must_use]
pub(super) fn quad_uv_size(quad: &[[f32; 2]; 4]) -> [f32; 2] {
    let len = |a: [f32; 2], b: [f32; 2]| (b[0] - a[0]).hypot(b[1] - a[1]).max(1.0);
    [len(quad[0], quad[1]), len(quad[0], quad[3])]
}

/// The default name of a new transformation layer: «Слой трансформации N» with the smallest N >= 1
/// whose name no layer of the PAGE carries (the «Слои» list the user reads is per page; a deleted
/// layer's number is reused). `name_of` formats a number.
#[must_use]
pub(super) fn free_default_name(taken: &[&str], name_of: impl Fn(usize) -> String) -> String {
    // At most `taken.len() + 1` candidates: one of them is free.
    (1..=taken.len() + 1).map(&name_of).find(|name| !taken.contains(&name.as_str())).unwrap_or_else(|| name_of(taken.len() + 1))
}

/// The source shape presets of the dock tab, each at the current source box size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourcePreset {
    Rectangle,
    /// Apex at the middle of the top edge, base on the bottom edge.
    Triangle,
    /// An ellipse inscribed in the box (`source::ELLIPSE_SEGMENTS` vertices).
    Ellipse,
}

/// The source polygon of `preset` filling a box of `size` (flat units, normalized).
#[must_use]
pub(super) fn preset_source(preset: SourcePreset, size: [f32; 2]) -> Vec<[f32; 2]> {
    let [w, h] = size;
    match preset {
        SourcePreset::Rectangle => source::rectangle(w, h),
        SourcePreset::Triangle => source::triangle(w, h),
        SourcePreset::Ellipse => source::ellipse(w, h),
    }
}

/// One transformation-layer geometry write (`write_surface_edit`); each is ONE undo step.
#[derive(Debug, Clone)]
pub(super) enum SurfaceWrite {
    /// The grid quad (perspective / move): `set_surface_quad`.
    Quad([[f32; 2]; 4]),
    /// The source shape / size (flat units, any position: the doc re-normalizes and keeps the drawn
    /// polygon in place): `set_surface_source`.
    Source(Vec<[f32; 2]>),
    /// Where the source is drawn (cosmetic): `set_surface_source_display`.
    Display([f32; 2]),
}

impl TypingTextOverlayLayer {
    /// Creates a transformation layer centred on `centre` (page px) of `page_idx`: the default square
    /// grid with a rectangle source of the grid's pixel size (drawn next to it), raster kind, named «Слой трансформации N», on top of the page's
    /// stack. Records ONE add step, persists the page, selects the new layer and asks the panel to
    /// switch the edit mode on. Returns whether it was created (a failure is logged and shown).
    pub(super) fn create_transform_layer_at(&mut self, page_idx: usize, centre: [f32; 2]) -> bool {
        let page_size = self.page_size_px(page_idx);
        let quad = default_quad(centre, default_quad_side(self.transform_layers.viewport_min_side_px(), page_size));
        let uid = uuid::Uuid::new_v4().to_string();
        let taken: Vec<&str> = self.transform_layers.page_surfaces(page_idx).iter().map(|surface| surface.name.as_str()).collect();
        let name = free_default_name(&taken, |n| tf!("typing.transform_layer.default_name", n = n));
        let spec = SurfaceSpec {
            uid: uid.clone(),
            name,
            quad_px: quad,
            // A rectangle of the grid's own pixel size, so text keeps its size on a fresh layer.
            source_points: {
                let [w, h] = quad_uv_size(&quad);
                source::rectangle(w, h)
            },
            display_px: None,
            transform_kind: SurfaceTransformKind::Raster,
        };
        let created = self.with_surface_doc(page_idx, |doc| {
            let op = doc.add_surface(page_idx, spec)?;
            doc.record_edit(op);
            Ok::<(), SurfaceEditError>(())
        });
        match created {
            Some(Ok(())) => {
                ms_log::runtime_log::log_info(format!("[typing] transformation layer {uid} created on page {page_idx}"));
                self.clear_selection();
                self.transform_layers.select(Some((page_idx, uid)));
                self.transform_layers.mode_on_request = true;
                true
            }
            Some(Err(err)) => {
                ms_log::runtime_log::log_warn(format!("[typing] transformation layer not created on page {page_idx}: {err}"));
                self.pending_status_error = Some(t!("typing.transform_layer.create_failed_error").to_string());
                false
            }
            None => {
                ms_log::runtime_log::log_warn(format!("[typing] transformation layer not created: page {page_idx} is not resident in the layer document"));
                self.pending_status_error = Some(t!("typing.transform_layer.create_failed_error").to_string());
                false
            }
        }
    }

    /// Writes `write` to transformation layer `uid` of `page_idx`: ONE `SurfaceGeometry` step, bound
    /// layers re-materialized (a source size change re-places them relative to the box and shows
    /// them smaller / larger), the page persisted. A refusal (a bound layer beyond the new horizon, an
    /// invalid shape) changes nothing and is shown.
    pub(super) fn write_surface_edit(&mut self, page_idx: usize, uid: &str, write: SurfaceWrite) -> bool {
        ms_log::trace_log!(cat::TYPING, "transform_layer write page={} uid={} kind={}", page_idx, uid, match &write {
            SurfaceWrite::Quad(_) => "quad",
            SurfaceWrite::Source(_) => "source",
            SurfaceWrite::Display(_) => "display",
        });
        let written = self.with_surface_doc(page_idx, |doc| {
            let op = match &write {
                SurfaceWrite::Quad(quad) => doc.set_surface_quad(page_idx, uid, *quad)?,
                SurfaceWrite::Source(points) => doc.set_surface_source(page_idx, uid, points)?,
                SurfaceWrite::Display(display) => doc.set_surface_source_display(page_idx, uid, *display)?,
            };
            doc.record_edit(op);
            Ok::<(), SurfaceEditError>(())
        });
        match written {
            Some(Ok(())) => {
                self.mark_bound_layer_clip_dirty(page_idx, uid);
                true
            }
            Some(Err(err)) => {
                ms_log::runtime_log::log_warn(format!("[typing] transformation layer {uid} on page {page_idx}: edit refused: {err}"));
                let message = match err {
                    SurfaceEditError::BoundLayerBeyondHorizon { .. } => t!("typing.transform_layer.beyond_horizon_error"),
                    SurfaceEditError::NotResident { .. }
                    | SurfaceEditError::TargetGone { .. }
                    | SurfaceEditError::NotASurface { .. }
                    | SurfaceEditError::Conflict { .. }
                    | SurfaceEditError::Inert { .. }
                    | SurfaceEditError::Outline(_)
                    | SurfaceEditError::Mapping(_) => t!("typing.transform_layer.shape_refused_error"),
                };
                self.pending_status_error = Some(message.to_string());
                // The live preview of bound layers was runtime-only: show the doc's state again.
                self.mark_bound_layer_clip_dirty(page_idx, uid);
                false
            }
            None => false,
        }
    }

    /// The dock tab's source presets: rectangle / triangle / ellipse at the current source box size.
    pub(super) fn apply_source_preset(&mut self, page_idx: usize, uid: &str, preset: SourcePreset) {
        let Some(size) = self.transform_layers.surface(page_idx, uid).and_then(|surface| surface.editable()).map(|(_, source)| source::source_size(&source.points)) else {
            return;
        };
        ms_log::trace_log!(cat::TYPING, "transform_layer preset page={} uid={} preset={:?}", page_idx, uid, preset);
        self.write_surface_edit(page_idx, uid, SurfaceWrite::Source(preset_source(preset, size)));
    }

    /// Deletes transformation layer `uid` of `page_idx` (its bound layers stay where they show,
    /// unbound): ONE delete step, the page persisted.
    pub(super) fn remove_transform_layer(&mut self, page_idx: usize, uid: &str) {
        ms_log::trace_log!(cat::TYPING, "transform_layer remove page={} uid={}", page_idx, uid);
        let removed = self.with_surface_doc(page_idx, |doc| {
            let op = doc.remove_surface(page_idx, uid)?;
            doc.record_edit(op);
            Ok::<(), SurfaceEditError>(())
        });
        match removed {
            Some(Ok(())) => {
                if self.transform_layers.selected().is_some_and(|(page, selected)| page == page_idx && selected == uid) {
                    self.transform_layers.select(None);
                }
                self.mark_bound_layer_clip_dirty(page_idx, uid);
            }
            Some(Err(err)) => {
                ms_log::runtime_log::log_warn(format!("[typing] transformation layer {uid} on page {page_idx} not removed: {err}"));
                self.pending_status_error = Some(t!("typing.transform_layer.shape_refused_error").to_string());
            }
            None => {}
        }
    }

    /// Whether the «Слой трансформации» dock tab is wanted: the edit mode is on and one is selected.
    #[must_use]
    pub(in crate::tab) fn transform_layer_tab_wanted(&self) -> bool {
        self.transform_layers.mode_open() && self.transform_layers.selected().is_some()
    }

    /// Per-frame sync with the Actions panel (called by the top-left hook before the dock): applies a
    /// page-menu request to switch the edit mode on, mirrors the panel's flag, keeps the layer and
    /// transformation-layer selections exclusive, and opens the create editor «Создать текст» asked
    /// for (centred on its page point, `CREATE_TEXT_WIDTH_FRACTION` of the page wide).
    pub(in crate::tab) fn sync_transform_layer_mode(&mut self, top_panel: &mut TypingTopPanelState, canvas: &CanvasView, project: &ProjectData, ctx: &egui::Context) {
        if self.transform_layers.take_mode_on_request() {
            top_panel.set_transform_layers_open(true);
        }
        self.transform_layers.set_mode_open(top_panel.is_transform_layers_open());
        let zoom = canvas.zoom();
        // The visible canvas area is in screen points; dividing by the zoom gives page px.
        let viewport_min_side = canvas.visible_scene_rect().filter(|_| zoom > 0.0).map(|rect| rect.width().min(rect.height()) / zoom);
        self.transform_layers.set_viewport_min_side_px(viewport_min_side);
        if self.has_selected_overlay() || self.has_selected_raster() {
            self.transform_layers.select(None);
        }
        let Some((page_idx, centre)) = self.transform_layers.take_create_text_request() else {
            return;
        };
        let Some(page_rect) = canvas.page_scene_rect(page_idx) else {
            return;
        };
        let page_size = self.page_size_px(page_idx);
        // Page sides are far below 2^24: the conversion is exact.
        let width_scene = page_size[0] as f32 * CREATE_TEXT_WIDTH_FRACTION * zoom;
        let centre_scene = Pos2::new(page_rect.left() + centre[0] * zoom, page_rect.top() + centre[1] * zoom);
        let rect = Rect::from_center_size(centre_scene, Vec2::new(width_scene, width_scene * CREATE_TEXT_HEIGHT_RATIO));
        ms_log::trace_log!(cat::TYPING, "page_menu create_text page={} centre=({:.1},{:.1})", page_idx, centre[0], centre[1]);
        self.open_text_editor_for_selection(ctx, canvas, project, top_panel, rect);
    }
}
