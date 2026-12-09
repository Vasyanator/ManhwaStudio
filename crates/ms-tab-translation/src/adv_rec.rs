/*
FILE OVERVIEW: crates/ms-tab-translation/src/adv_rec.rs
Floating advanced-recognition window for Translation tab.

Main responsibilities:
- prepare selected page crop in a background worker so GUI thread stays responsive;
- show crop preview in a centered floating window with region-editor-style sizing and zoom;
- maintain a small transparent paint overlay above the crop for OCR-guides drawn by user;
- hold editable recognition result text and emit UI actions back to Translation tab;
- support local quick-selection OCR inside the floating preview when brush mode is disabled;
- resize its brush from the shared brush actions (`ms_tools::mask_brush`) while brush mode is on
  (`brush_input_active` / `apply_brush_input`, called by the tab before drawing); stroke masks
  are painted by the shared `ms_tools::paint_soft_line_mask` (dab centres snapped to pixels);
- take all input from the frame (`ms_input::InputFrame`): the window publishes its own view
  surface (`adv_rec_view_id`) and zooms by the shared `view.*` set (commands, wheel axis, zoom
  drag) when its focus is this view; select / paint / erase are the gestures
  `translation.adv_rec.*` on the preview (`crate::input`).

Key types:
- `AdvancedRecognitionWindow`: runtime state of the floating window and crop loader thread.
- `AdvancedRecognitionAction`: one-shot UI actions (`Recognize`, `CreateBubble`).
- `AdvancedRecognitionSelection`: metadata of the current selected region.
- `AdvancedRecognitionQuickSelection`: transient in-window selection used for quick OCR crop.

Notes:
- The preview (crop rotated on the CPU, plus the paint overlay) can be larger than one GPU
  texture: a page-tall selection, or any selection whose rotated bounding box grows. Both images
  are `ms_widgets::tiled_image::TiledImage`s drawn fitted (`sync_adv_rec_tiles`); a brush stroke
  re-uploads only the preview pixels it can reach (`TiledImage::patch_logged`; the reach is the
  owner's `ms_tools::LineSegmentPx::footprint`, mapped through the rotation here). A tiling
  failure follows the owner's log-once policy (`TiledImage::*_logged`): the preview is not drawn
  while either image is latched failed for its geometry.
- Tests: `adv_rec/tests.rs`.
- The module intentionally owns only window/crop-preview state.
- OCR dispatch and bubble creation stay in the tab (`tab.rs` + `tab/`), which already owns OCR controller/canvas logic.
*/

use ms_input::{AxisSource, HitPhase, InputFrame, ViewId, ViewSurface, publish_view_surface, view};
use ms_tools::{BrushPainter, LineSegmentPx, MaskBrush, SoftDabSampling, SoftDabTip, paint_soft_line_mask};
use ms_widgets::WheelSlider;
use ms_widgets::tiled_image::{EDIT_TILE_SIDE, PxRect, TiledImage, UploadBudget};
use eframe::egui;
use egui::color_picker::{self, Alpha};
use egui::{Color32, ColorImage, Pos2, Rect, TextureOptions};
use image::{DynamicImage, GenericImageView, ImageFormat, RgbImage, RgbaImage};
use rayon::prelude::*;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use ms_thread::{self as thread, JoinHandle};

use crate::input::{ADV_REC_ERASE, ADV_REC_PAINT, ADV_REC_SELECT_RECT, TARGET_ADV_REC_IMAGE, TranslationInputLabels};
use crate::page_crop;

const ADV_REC_TEXTURE_OPTIONS: TextureOptions = TextureOptions::LINEAR;
const ADV_REC_MIN_ZOOM: f32 = 0.1;
const ADV_REC_MAX_ZOOM: f32 = 8.0;
const ADV_REC_ZOOM_STEP: f32 = 1.1;
const ADV_REC_WINDOW_UI_PAD_X: f32 = 24.0;
const ADV_REC_WINDOW_UI_PAD_Y: f32 = 290.0;
const ADV_REC_WINDOW_MIN_W: f32 = 340.0;
const ADV_REC_WINDOW_MIN_H: f32 = 320.0;
const ADV_REC_WINDOW_MAX_W: f32 = 1800.0;
const ADV_REC_WINDOW_MAX_H: f32 = 1400.0;
const ADV_REC_WINDOW_VIEWPORT_CAP_FRAC: f32 = 0.90;
const ADV_REC_LOADING_WINDOW_W: f32 = 340.0;
const ADV_REC_LOADING_WINDOW_H: f32 = 120.0;
const ADV_REC_ROTATION_EPSILON_DEG: f32 = 0.01;
const ADV_REC_ROTATION_PARALLEL_PIXELS_THRESHOLD: usize = 262_144;
/// Horizontal drag distance (points) of the zoom drag that scales the preview by one zoom step.
const ADV_REC_ZOOM_DRAG_PT_PER_STEP: f32 = 80.0;

/// The view identity of the advanced-recognition preview (content-named: one window at a time).
#[must_use]
pub fn adv_rec_view_id() -> ViewId {
    ViewId(egui::Id::new("translation.adv_rec.view"))
}

/// Zoom factor of a zoom drag of `dx` points: one zoom step per
/// [`ADV_REC_ZOOM_DRAG_PT_PER_STEP`], to the right zooms in.
#[must_use]
fn adv_rec_zoom_drag_factor(dx: f32) -> f32 {
    ADV_REC_ZOOM_STEP.powf(dx / ADV_REC_ZOOM_DRAG_PT_PER_STEP)
}

#[derive(Debug, Clone, Copy)]
pub struct AdvancedRecognitionSelection {
    pub page_idx: usize,
    pub uv_rect: [f32; 4],
}

#[derive(Debug, Clone)]
pub enum AdvancedRecognitionAction {
    Recognize {
        image_override_png: Option<Vec<u8>>,
    },
    QuickRecognizeSelection {
        image_override_png: Vec<u8>,
    },
    CreateBubble {
        page_idx: usize,
        uv_rect: [f32; 4],
        text: String,
    },
    Close,
}

#[derive(Debug)]
struct AdvancedRecognitionLoadRequest {
    job_id: u64,
    selection: AdvancedRecognitionSelection,
    page_path: PathBuf,
}

#[derive(Debug)]
struct AdvancedRecognitionLoadResult {
    job_id: u64,
    selection: AdvancedRecognitionSelection,
    image: Result<ColorImage, String>,
}

struct AdvancedRecognitionSession {
    selection: AdvancedRecognitionSelection,
    working_base_image: ColorImage,
    working_overlay_image: ColorImage,
    preview_base_image: ColorImage,
    preview_overlay_image: ColorImage,
    /// GPU tiles of `preview_base_image` (a rotated selection may exceed one texture side).
    base_tiles: TiledImage,
    /// `preview_base_image` changed since its last upload: every base tile is re-cropped.
    base_tiles_dirty: bool,
    /// GPU tiles of `preview_overlay_image`.
    overlay_tiles: TiledImage,
    /// What of `preview_overlay_image` changed since its last upload.
    overlay_dirty: AdvRecOverlayDirty,
    text: String,
    last_quick_result: String,
    status: Option<String>,
    zoom: f32,
    scroll_id: u64,
    /// The preview view's `view.zoom_drag` (`apply_adv_rec_view_input`); the image takes no
    /// gesture while it runs.
    zoom_drag: ms_canvas::input::ZoomDrag,
    active_request_id: Option<u64>,
    brush_enabled: bool,
    brush: MaskBrush,
    brush_color: Color32,
    brush_hardness: f32,
    brush_last_drag_px: Option<(i32, i32)>,
    brush_last_drag_erase: bool,
    brush_stroke_base_image: Option<ColorImage>,
    brush_stroke_mask: Vec<f32>,
    brush_stroke_erase: bool,
    rotation_degrees: f32,
    quick_selection: Option<AdvancedRecognitionQuickSelection>,
}

/// The part of the preview overlay that still has to reach its GPU tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdvRecOverlayDirty {
    /// The tiles match `preview_overlay_image`.
    Clean,
    /// Only these preview pixels changed (brush strokes): uploaded in place (`TiledImage::patch`).
    Region(PxRect),
    /// The whole overlay changed (new session, rotation): every tile is re-cropped.
    All,
}

impl AdvRecOverlayDirty {
    /// Adds `rect` (preview pixels) to the pending change; an empty rect changes nothing.
    fn add_region(&mut self, rect: PxRect) {
        if rect.is_empty() {
            return;
        }
        *self = match *self {
            Self::Clean => Self::Region(rect),
            Self::Region(pending) => Self::Region(px_rect_union(pending, rect)),
            Self::All => Self::All,
        };
    }
}

/// The smallest rect covering both non-empty rects.
fn px_rect_union(a: PxRect, b: PxRect) -> PxRect {
    let [a_max_x, a_max_y] = a.max_exclusive();
    let [b_max_x, b_max_y] = b.max_exclusive();
    PxRect::from_min_max_exclusive([a.x.min(b.x), a.y.min(b.y)], [a_max_x.max(b_max_x), a_max_y.max(b_max_y)])
}

#[derive(Debug, Clone, Copy)]
struct AdvancedRecognitionQuickSelection {
    start_px: (i32, i32),
    current_px: (i32, i32),
}

impl AdvancedRecognitionQuickSelection {
    fn pixel_rect(self, image_size: [usize; 2]) -> Option<(usize, usize, usize, usize)> {
        let width = image_size[0];
        let height = image_size[1];
        if width == 0 || height == 0 {
            return None;
        }
        let max_x = i32::try_from(width.saturating_sub(1)).ok()?;
        let max_y = i32::try_from(height.saturating_sub(1)).ok()?;
        let x0 = self
            .start_px
            .0
            .clamp(0, max_x)
            .min(self.current_px.0.clamp(0, max_x));
        let y0 = self
            .start_px
            .1
            .clamp(0, max_y)
            .min(self.current_px.1.clamp(0, max_y));
        let x1 = self
            .start_px
            .0
            .clamp(0, max_x)
            .max(self.current_px.0.clamp(0, max_x));
        let y1 = self
            .start_px
            .1
            .clamp(0, max_y)
            .max(self.current_px.1.clamp(0, max_y));
        Some((
            usize::try_from(x0).ok()?,
            usize::try_from(y0).ok()?,
            usize::try_from(x1).ok()?,
            usize::try_from(y1).ok()?,
        ))
    }

    fn scene_rect(self, image_rect: Rect, image_size: [usize; 2]) -> Option<Rect> {
        let (x0, y0, x1, y1) = self.pixel_rect(image_size)?;
        let image_w = image_size[0].max(1) as f32;
        let image_h = image_size[1].max(1) as f32;
        let left = image_rect.left() + image_rect.width() * (x0 as f32 / image_w);
        let top = image_rect.top() + image_rect.height() * (y0 as f32 / image_h);
        let right = image_rect.left() + image_rect.width() * ((x1 + 1) as f32 / image_w);
        let bottom = image_rect.top() + image_rect.height() * ((y1 + 1) as f32 / image_h);
        Some(Rect::from_min_max(
            Pos2::new(left, top),
            Pos2::new(right, bottom),
        ))
    }

    fn is_large_enough(self, image_size: [usize; 2]) -> bool {
        self.pixel_rect(image_size)
            .is_some_and(|(x0, y0, x1, y1)| x1 > x0 && y1 > y0)
    }
}

impl AdvancedRecognitionSession {
    /// A fresh session over the loaded crop `image`: no rotation, an empty overlay, zoom 1, the
    /// brush off; nothing is on the GPU until the first draw. `scroll_id` keys the preview's
    /// scroll area and its texture names.
    fn new(selection: AdvancedRecognitionSelection, image: ColorImage, scroll_id: u64) -> Self {
        Self {
            selection,
            working_overlay_image: ColorImage::filled(image.size, Color32::TRANSPARENT),
            preview_overlay_image: ColorImage::filled(image.size, Color32::TRANSPARENT),
            working_base_image: image.clone(),
            preview_base_image: image,
            base_tiles: TiledImage::new(format!("translation_adv_rec_{scroll_id}"), ADV_REC_TEXTURE_OPTIONS, EDIT_TILE_SIDE),
            base_tiles_dirty: true,
            overlay_tiles: TiledImage::new(format!("translation_adv_rec_overlay_{scroll_id}"), ADV_REC_TEXTURE_OPTIONS, EDIT_TILE_SIDE),
            overlay_dirty: AdvRecOverlayDirty::All,
            text: String::new(),
            last_quick_result: String::new(),
            status: None,
            zoom: 1.0,
            scroll_id,
            zoom_drag: ms_canvas::input::ZoomDrag::default(),
            active_request_id: None,
            brush_enabled: false,
            brush: MaskBrush::default(),
            brush_color: Color32::from_rgba_unmultiplied(255, 0, 0, 255),
            brush_hardness: 1.0,
            brush_last_drag_px: None,
            brush_last_drag_erase: false,
            brush_stroke_base_image: None,
            brush_stroke_mask: Vec::new(),
            brush_stroke_erase: false,
            rotation_degrees: 0.0,
            quick_selection: None,
        }
    }

    fn set_zoom(&mut self, value: f32) -> bool {
        let clamped = value.clamp(ADV_REC_MIN_ZOOM, ADV_REC_MAX_ZOOM);
        if (clamped - self.zoom).abs() <= f32::EPSILON {
            return false;
        }
        self.zoom = clamped;
        true
    }

    fn scale_zoom(&mut self, factor: f32) -> bool {
        if factor <= 0.0 {
            return false;
        }
        self.set_zoom(self.zoom * factor)
    }

    fn zoomed_image_size(&self) -> egui::Vec2 {
        let w = self.preview_base_image.size[0].max(1) as f32;
        let h = self.preview_base_image.size[1].max(1) as f32;
        egui::vec2((w * self.zoom).max(1.0), (h * self.zoom).max(1.0))
    }

    fn refresh_preview(&mut self) {
        let config = self.rotation_config();
        let (preview_base_image, preview_overlay_image) = rayon::join(
            || rotate_color_image_with_config(&self.working_base_image, config, false),
            || rotate_color_image_with_config(&self.working_overlay_image, config, true),
        );
        self.preview_base_image = preview_base_image;
        self.preview_overlay_image = preview_overlay_image;
        self.base_tiles_dirty = true;
        self.overlay_dirty = AdvRecOverlayDirty::All;
        self.brush_last_drag_px = None;
        self.brush_last_drag_erase = false;
        self.brush_stroke_base_image = None;
        self.brush_stroke_mask.clear();
        self.brush_stroke_erase = false;
    }

    /// Re-derives the preview overlay after a brush edit of `changed` (working pixels) and
    /// queues only the preview pixels that edit can reach for upload.
    fn refresh_preview_overlay(&mut self, changed: PxRect) {
        let config = self.rotation_config();
        self.preview_overlay_image =
            rotate_color_image_with_config(&self.working_overlay_image, config, true);
        self.overlay_dirty.add_region(config.source_rect_to_preview_rect(changed));
    }

    fn rotation_config(&self) -> RotationRasterConfig {
        RotationRasterConfig::new(&self.working_base_image, self.rotation_degrees)
    }

    fn set_rotation_degrees(&mut self, value: f32) -> bool {
        let clamped = value.clamp(-180.0, 180.0);
        if (clamped - self.rotation_degrees).abs() <= ADV_REC_ROTATION_EPSILON_DEG {
            return false;
        }
        self.rotation_degrees = clamped;
        self.refresh_preview();
        true
    }
}

pub struct AdvancedRecognitionWindow {
    pending_job_id: Option<u64>,
    next_job_id: u64,
    session_id: u64,
    window_rect: Option<Rect>,
    force_center_after_load: bool,
    load_tx: Sender<Option<AdvancedRecognitionLoadRequest>>,
    load_rx: Receiver<AdvancedRecognitionLoadResult>,
    load_thread: Option<JoinHandle<()>>,
    session: Option<AdvancedRecognitionSession>,
    load_error: Option<String>,
}

impl Default for AdvancedRecognitionWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl AdvancedRecognitionWindow {
    pub fn new() -> Self {
        let (load_tx, load_rx, load_thread) = spawn_adv_rec_loader_thread();
        Self {
            pending_job_id: None,
            next_job_id: 1,
            session_id: 0,
            window_rect: None,
            force_center_after_load: false,
            load_tx,
            load_rx,
            load_thread: Some(load_thread),
            session: None,
            load_error: None,
        }
    }

    pub fn open_selection(
        &mut self,
        selection: AdvancedRecognitionSelection,
        page_path: PathBuf,
    ) -> Result<(), String> {
        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        self.pending_job_id = Some(job_id);
        self.window_rect = None;
        self.force_center_after_load = false;
        self.session = None;
        self.load_error = None;
        self.load_tx
            .send(Some(AdvancedRecognitionLoadRequest {
                job_id,
                selection,
                page_path,
            }))
            .map_err(|_| t!("translation.adv_rec.prepare_failed_error").to_string())
    }

    pub fn is_open(&self) -> bool {
        self.pending_job_id.is_some() || self.session.is_some()
    }

    /// Whether the window's brush is on, so the tab publishes `ms_tools::mask_brush::BRUSH_ACTIVE`
    /// and the shared brush actions resize it ([`Self::apply_brush_input`]).
    #[must_use]
    pub fn brush_input_active(&self) -> bool {
        self.session.as_ref().is_some_and(|session| session.brush_enabled)
    }

    /// Applies this frame's shared brush actions (`brush.size` / `smaller` / `larger`) to the
    /// window's brush while it is on. Returns whether its radius changed.
    pub fn apply_brush_input(&mut self, input: &ms_input::InputFrame) -> bool {
        match self.session.as_mut() {
            Some(session) if session.brush_enabled => session.brush.apply_input(input),
            Some(_) | None => false,
        }
    }

    pub fn set_request_running(&mut self, request_id: u64) {
        if let Some(session) = self.session.as_mut() {
            session.active_request_id = Some(request_id);
            session.status = Some(t!("translation.adv_rec.recognizing_status").to_string());
        }
    }

    pub fn apply_recognition_result(&mut self, request_id: u64, text: String) -> bool {
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        if session.active_request_id != Some(request_id) {
            return false;
        }
        session.active_request_id = None;
        session.text = text;
        session.status = Some(t!("translation.adv_rec.recognition_done_status").to_string());
        true
    }

    pub fn apply_quick_recognition_result(
        &mut self,
        request_id: u64,
        text: String,
        status: String,
    ) -> bool {
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        if session.active_request_id != Some(request_id) {
            return false;
        }
        session.active_request_id = None;
        session.last_quick_result = text;
        session.status = Some(status);
        true
    }

    pub fn apply_recognition_error(&mut self, request_id: u64, error: String) -> bool {
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        if session.active_request_id != Some(request_id) {
            return false;
        }
        session.active_request_id = None;
        session.status = Some(error);
        true
    }

    /// Draws the window for one frame from this frame's `input` (`None` outside the tab's draw:
    /// nothing zooms, selects or paints) and returns the action the user took. `labels` names
    /// the bindings in the controls hint.
    pub fn draw(&mut self, ctx: &egui::Context, input: Option<&InputFrame>, labels: &TranslationInputLabels) -> Option<AdvancedRecognitionAction> {
        self.poll_loaded_region();
        if self.pending_job_id.is_some() {
            ctx.request_repaint();
        }
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.active_request_id.is_some())
        {
            ctx.request_repaint();
        }

        let prev_window_rect = self.window_rect;
        self.window_rect = None;

        if let Some(session) = self.session.as_mut() {
            if let Some(input) = input
                && apply_adv_rec_view_input(session, input)
            {
                ctx.request_repaint();
            }
            let viewport = ctx.content_rect();
            let viewport_cap = viewport.size() * ADV_REC_WINDOW_VIEWPORT_CAP_FRAC;
            let window_size = adv_rec_target_window_size(session.zoomed_image_size(), viewport_cap);
            let window_pos = adv_rec_window_pos(
                prev_window_rect,
                window_size,
                viewport,
                self.force_center_after_load,
            );
            self.force_center_after_load = false;

            let mut keep_open = true;
            let mut action = None;
            let mut request_close = false;
            let shown = egui::Window::new(t!("translation.recognition.advanced_title")).id(egui::Id::new("translation.recognition.advanced_title"))
                .id(egui::Id::new(("translation_adv_rec", self.session_id)))
                .fixed_size(window_size)
                .current_pos(window_pos)
                .resizable(false)
                .collapsible(false)
                .open(&mut keep_open)
                .show(ctx, |ui| {
                    action = draw_adv_rec_window_contents(ui, session, &mut request_close, input, labels);
                });
            if let Some(resp) = shown {
                let window_rect = resp.response.rect;
                self.window_rect = Some(window_rect);
                // The whole window is the view (zoom keys and wheel act anywhere over it); its
                // own layer does not occlude it, any layer above it does.
                publish_view_surface(
                    ctx,
                    ViewSurface { id: adv_rec_view_id(), rect: window_rect, holes: Vec::new(), capture_layer: Some(resp.response.layer_id), primary: false, touch_owner: None },
                );
            }
            if request_close || !keep_open {
                self.close();
                if matches!(action, Some(AdvancedRecognitionAction::CreateBubble { .. })) {
                    return action;
                }
                return Some(AdvancedRecognitionAction::Close);
            }
            return action;
        }

        if let Some(job_id) = self.pending_job_id {
            let viewport = ctx.content_rect();
            let loading_size = egui::vec2(ADV_REC_LOADING_WINDOW_W, ADV_REC_LOADING_WINDOW_H);
            let window_pos = adv_rec_window_pos(prev_window_rect, loading_size, viewport, false);
            let mut keep_open = true;
            let mut close_clicked = false;
            let shown = egui::Window::new(t!("translation.recognition.advanced_title")).id(egui::Id::new("translation.recognition.advanced_title"))
                .id(egui::Id::new(("translation_adv_rec_loading", job_id)))
                .fixed_size(loading_size)
                .current_pos(window_pos)
                .resizable(false)
                .collapsible(false)
                .open(&mut keep_open)
                .show(ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(4.0);
                        ui.spinner();
                        ui.add_space(6.0);
                        ui.label(t!("translation.common.preparing_selection_status"));
                        ui.add_space(6.0);
                        if ui.button(t!("translation.common.cancel_button")).clicked() {
                            close_clicked = true;
                        }
                    });
                });
            if let Some(resp) = shown {
                self.window_rect = Some(resp.response.rect);
            }
            if close_clicked || !keep_open {
                self.close();
            }
        }

        if let Some(error) = self.load_error.as_ref() {
            let viewport = ctx.content_rect();
            let error_size = egui::vec2(420.0, 160.0);
            let window_pos = adv_rec_window_pos(prev_window_rect, error_size, viewport, true);
            let mut keep_open = true;
            let mut close_clicked = false;
            let shown = egui::Window::new(t!("translation.recognition.advanced_title")).id(egui::Id::new("translation.recognition.advanced_title"))
                .id(egui::Id::new("translation_adv_rec_error"))
                .fixed_size(error_size)
                .current_pos(window_pos)
                .resizable(false)
                .collapsible(false)
                .open(&mut keep_open)
                .show(ctx, |ui| {
                    ui.label(error);
                    ui.add_space(8.0);
                    if ui.button(t!("translation.adv_rec.close_button")).clicked() {
                        close_clicked = true;
                    }
                });
            if let Some(resp) = shown {
                self.window_rect = Some(resp.response.rect);
            }
            if close_clicked || !keep_open {
                self.load_error = None;
                return Some(AdvancedRecognitionAction::Close);
            }
        }

        None
    }

    fn poll_loaded_region(&mut self) {
        loop {
            match self.load_rx.try_recv() {
                Ok(result) => {
                    if self.pending_job_id != Some(result.job_id) {
                        continue;
                    }
                    self.pending_job_id = None;
                    self.window_rect = None;
                    self.force_center_after_load = false;
                    match result.image {
                        Ok(image) => {
                            self.session_id = self.session_id.saturating_add(1);
                            self.session = Some(AdvancedRecognitionSession::new(result.selection, image, self.session_id));
                            self.force_center_after_load = true;
                            self.load_error = None;
                        }
                        Err(error) => {
                            self.session = None;
                            self.load_error = Some(error);
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending_job_id = None;
                    self.session = None;
                    self.load_error = Some(
                        t!("translation.adv_rec.loader_thread_crashed_error").to_string(),
                    );
                    break;
                }
            }
        }
    }

    fn close(&mut self) {
        self.pending_job_id = None;
        self.window_rect = None;
        self.force_center_after_load = false;
        self.session = None;
    }
}

impl Drop for AdvancedRecognitionWindow {
    fn drop(&mut self) {
        let _ = self.load_tx.send(None);
        if let Some(handle) = self.load_thread.take() {
            let _ = handle.join();
        }
    }
}

fn draw_adv_rec_window_contents(
    ui: &mut egui::Ui,
    session: &mut AdvancedRecognitionSession,
    request_close: &mut bool,
    input: Option<&InputFrame>,
    labels: &TranslationInputLabels,
) -> Option<AdvancedRecognitionAction> {
    let mut action = None;

    ui.horizontal(|ui| {
        let mut rotation = session.rotation_degrees;
        if ui
            .add(
                WheelSlider::new(&mut rotation, -180.0..=180.0)
                    .step_by(1.0)
                    .wheel_step(1.0)
                    .fixed_decimals(0)
                    .text(t!("translation.common.rotation_label")),
            )
            .changed()
        {
            session.set_rotation_degrees(rotation);
        }
        ui.label(format!("{:.0}°", session.rotation_degrees));
    });

    ui.horizontal(|ui| {
        if ui.small_button("-").clicked() {
            session.scale_zoom(1.0 / ADV_REC_ZOOM_STEP);
        }
        let mut zoom = session.zoom;
        if ui
            .add(
                WheelSlider::new(&mut zoom, ADV_REC_MIN_ZOOM..=ADV_REC_MAX_ZOOM)
                    .logarithmic(true)
                    .text(t!("translation.common.zoom_label")),
            )
            .changed()
        {
            session.set_zoom(zoom);
        }
        if ui.small_button("+").clicked() {
            session.scale_zoom(ADV_REC_ZOOM_STEP);
        }
        if ui.small_button("1:1").clicked() {
            session.set_zoom(1.0);
        }
        ui.label(format!("{:.0}%", session.zoom * 100.0));
    });

    ui.separator();
    sync_adv_rec_tiles(session, ui.ctx());

    ui.horizontal(|ui| {
        let brush_button = ui.add(egui::Button::new(t!("translation.common.brush_label")).selected(session.brush_enabled));
        if brush_button.clicked() {
            session.brush_enabled = !session.brush_enabled;
            reset_adv_rec_brush_stroke(session);
        }
        color_picker::color_edit_button_srgba(ui, &mut session.brush_color, Alpha::OnlyBlend);
        let mut radius = session.brush.radius_px();
        if ui
            .add(WheelSlider::new(&mut radius, 1..=200).text(t!("translation.common.size_label")))
            .changed()
        {
            session.brush.set_radius_px(radius);
        }
        ui.add(
            WheelSlider::new(&mut session.brush_hardness, 0.0..=1.0)
                .text(t!("translation.common.hardness_label"))
                .custom_formatter(|value, _| format!("{:.0}%", value * 100.0)),
        );
    });
    ui.small(tf!(
        "translation.adv_rec.controls_binding_hint",
        select = labels.adv_rec_select,
        paint = labels.adv_rec_paint,
        erase = labels.adv_rec_erase
    ));

    let preview_size = session.zoomed_image_size();
    egui::ScrollArea::both()
        .id_salt(("translation_adv_rec_scroll", session.scroll_id))
        .auto_shrink([false, false])
        .max_width(preview_size.x.max(1.0).min(ui.available_width().max(1.0)))
        .max_height((ui.available_height() - 210.0).max(120.0))
        .show(ui, |ui| {
            ui.vertical_centered(|ui| {
                // Either image latched failed (owner's log-once policy): neither is drawn, and
                // the preview takes no input, as with a missing preview.
                if session.base_tiles.is_failed() || session.overlay_tiles.is_failed() {
                    return;
                }
                // The rect and sense of the former `egui::Image` widget; base, then overlay over
                // the same rect, both fitted and culled to the scroll area's clip rect.
                let response = session.base_tiles.show(ui, preview_size, egui::Sense::click_and_drag(), Color32::WHITE);
                session.overlay_tiles.paint_fitted_clipped(ui.painter(), response.rect, Color32::WHITE);
                if let Some(image_action) = handle_adv_rec_image_input(ui, session, &response, input) {
                    action = Some(image_action);
                }
            });
        });

    ui.separator();
    let can_recognize = session.active_request_id.is_none();
    let recognize_label = if session.active_request_id.is_some() {
        t!("translation.adv_rec.recognizing_short_status")
    } else {
        t!("translation.adv_rec.recognize_button")
    };
    if ui
        .add_enabled(can_recognize, egui::Button::new(recognize_label))
        .clicked()
    {
        match encode_adv_rec_image_override_png(session) {
            Ok(image_override_png) => {
                action = Some(AdvancedRecognitionAction::Recognize { image_override_png });
            }
            Err(error) => {
                session.status = Some(error);
            }
        }
    }

    if let Some(status) = session.status.as_ref() {
        ui.small(status);
    } else {
        ui.small(" ");
    }

    let last_recognition = if session.last_quick_result.trim().is_empty() {
        t!("translation.adv_rec.none_value").to_string()
    } else {
        session.last_quick_result.clone()
    };
    ui.label(tf!(
        "translation.adv_rec.last_recognition_label",
        text = last_recognition
    ));

    ui.add(
        egui::TextEdit::multiline(&mut session.text)
            .desired_rows(6)
            .hint_text(t!("translation.adv_rec.result_placeholder")),
    );

    ui.separator();
    ui.horizontal(|ui| {
        if ui.button(t!("translation.common.cancel_button")).clicked() {
            *request_close = true;
        }
        if ui.button(t!("translation.adv_rec.create_bubble_button")).clicked() {
            *request_close = true;
            action = Some(AdvancedRecognitionAction::CreateBubble {
                page_idx: session.selection.page_idx,
                uv_rect: session.selection.uv_rect,
                text: session.text.clone(),
            });
        }
    });

    action
}

/// Brings the preview's GPU tiles up to date before they are drawn: every base tile after a
/// rotation or a new session, the whole overlay likewise, and after brush strokes only the
/// changed overlay pixels, uploaded in place into resident tiles (`TiledImage::patch`). Tiles are
/// at most `EDIT_TILE_SIDE` and never above the backend's `max_texture_side`. A grid that cannot
/// be built, or a refused patch, follows the owner's log-once policy (`TiledImage::*_logged`):
/// that image is latched failed for its geometry and the preview is not drawn while it is.
fn sync_adv_rec_tiles(session: &mut AdvancedRecognitionSession, ctx: &egui::Context) {
    let page = session.selection.page_idx;
    let rotation = session.rotation_degrees;
    if session.base_tiles_dirty {
        // A new rotation may keep the preview size, so an unchanged grid is re-cropped too.
        session.base_tiles.mark_all_dirty();
        session.base_tiles_dirty = false;
    }
    let overlay_dirty = std::mem::replace(&mut session.overlay_dirty, AdvRecOverlayDirty::Clean);
    match overlay_dirty {
        AdvRecOverlayDirty::Clean => {}
        AdvRecOverlayDirty::Region(rect) => {
            if !session.overlay_tiles.patch_logged(&session.preview_overlay_image, rect, || format!("adv-rec preview overlay of page {page}, rotation {rotation:.0} deg")) {
                return;
            }
        }
        AdvRecOverlayDirty::All => session.overlay_tiles.mark_all_dirty(),
    }
    // Unlimited budget: the preview is shown whole on its first frame, as the single texture
    // was; later frames upload only tiles a rebuild or `mark_all_dirty` left pending.
    let mut budget = UploadBudget::unlimited();
    if session.base_tiles.sync_logged(ctx, &session.preview_base_image, &mut budget, || format!("adv-rec preview base of page {page}, rotation {rotation:.0} deg")).is_none() {
        return;
    }
    // The report is not needed: the overlay draws whatever is resident, and a failure is latched
    // in the owner and read by the draw through `is_failed`.
    session.overlay_tiles.sync_logged(ctx, &session.preview_overlay_image, &mut budget, || format!("adv-rec preview overlay of page {page}, rotation {rotation:.0} deg"));
}

/// The preview's pointer gestures for one frame: the quick-selection rect while the brush is off
/// (`ADV_REC_SELECT_RECT`, committed on its drag stop when large enough), paint / erase strokes
/// (from the press point) and click dabs while it is on (`ADV_REC_PAINT` / `ADV_REC_ERASE`);
/// nothing while a zoom drag runs. Also paints
/// the selection rect and the brush cursor. Returns the quick-recognition action of a committed
/// selection.
fn handle_adv_rec_image_input(
    ui: &mut egui::Ui,
    session: &mut AdvancedRecognitionSession,
    response: &egui::Response,
    input: Option<&InputFrame>,
) -> Option<AdvancedRecognitionAction> {
    let image_rect = response.rect;
    let hover_pos = response.hover_pos();

    if session.brush_enabled {
        if let Some(pointer_pos) = hover_pos.filter(|p| image_rect.contains(*p)) {
            session.brush.draw_circle_cursor_on_image(ui, image_rect, session.preview_base_image.size, pointer_pos);
        }
    } else if let Some(selection) = session.quick_selection
        && let Some(selection_rect) = selection.scene_rect(image_rect, session.preview_base_image.size)
    {
        ui.painter().rect_filled(selection_rect, 0.0, ms_theme::canvas::SELECTION.gamma_multiply_u8(60));
        ui.painter().rect_stroke(selection_rect, 0.0, egui::Stroke::new(2.0, ms_theme::canvas::SELECTION), egui::StrokeKind::Outside);
    }

    let gesture = if session.zoom_drag.active() { None } else { input.and_then(|input| input.gesture_for(response, &[(TARGET_ADV_REC_IMAGE, true)])) };
    let pointer = response.interact_pointer_pos();
    match gesture.map(|gesture| (gesture.action, gesture.phase)) {
        Some((ADV_REC_SELECT_RECT, phase)) => {
            reset_adv_rec_brush_stroke(session);
            if phase == HitPhase::DragStarted {
                // The selection starts where the button went down, not where the drag threshold
                // was crossed.
                let press = ui.ctx().input(|i| i.pointer.press_origin()).or(pointer).filter(|p| image_rect.contains(*p));
                session.quick_selection = press.map(|press| {
                    let start_px = adv_rec_pointer_to_image_px(press, image_rect, session.preview_base_image.size);
                    AdvancedRecognitionQuickSelection { start_px, current_px: start_px }
                });
                ui.ctx().request_repaint();
            }
            if let Some(selection) = session.quick_selection.as_mut()
                && let Some(pointer_pos) = pointer.filter(|p| image_rect.contains(*p))
            {
                selection.current_px = adv_rec_pointer_to_image_px(pointer_pos, image_rect, session.preview_base_image.size);
            }
            if phase == HitPhase::DragStopped
                && let Some(selection) = session.quick_selection.take()
            {
                ui.ctx().request_repaint();
                if selection.is_large_enough(session.preview_base_image.size) {
                    match encode_adv_rec_selection_png(session, selection) {
                        Ok(image_override_png) => return Some(AdvancedRecognitionAction::QuickRecognizeSelection { image_override_png }),
                        Err(error) => session.status = Some(error),
                    }
                }
            }
            None
        }
        Some((action @ (ADV_REC_PAINT | ADV_REC_ERASE), HitPhase::Clicked)) => {
            // A click dabs one brush footprint at the press point, as its own stroke.
            session.quick_selection = None;
            let press = ui.ctx().input(|i| i.pointer.press_origin()).or(pointer).filter(|p| image_rect.contains(*p));
            if let Some(press) = press {
                reset_adv_rec_brush_stroke(session);
                paint_adv_rec_brush_to(session, press, image_rect, action == ADV_REC_ERASE);
                reset_adv_rec_brush_stroke(session);
                ui.ctx().request_repaint();
            }
            None
        }
        Some((action @ (ADV_REC_PAINT | ADV_REC_ERASE), phase @ (HitPhase::DragStarted | HitPhase::Dragging))) => {
            session.quick_selection = None;
            let erase = action == ADV_REC_ERASE;
            // A new stroke starts at the press point, not where the drag threshold was crossed.
            if phase == HitPhase::DragStarted
                && let Some(press) = ui.ctx().input(|i| i.pointer.press_origin()).filter(|p| image_rect.contains(*p))
            {
                session.brush_last_drag_px = None;
                paint_adv_rec_brush_to(session, press, image_rect, erase);
            }
            if let Some(pointer_pos) = pointer.filter(|p| image_rect.contains(*p)) {
                paint_adv_rec_brush_to(session, pointer_pos, image_rect, erase);
                ui.ctx().request_repaint();
            }
            None
        }
        _ => {
            // No gesture of the preview runs (released, a zoom drag, or an unbound button).
            if !response.dragged() {
                session.quick_selection = None;
                reset_adv_rec_brush_stroke(session);
            } else {
                session.brush_last_drag_px = None;
                session.brush_last_drag_erase = false;
            }
            None
        }
    }
}

/// Extends the running brush stroke (paint or `erase`) to `pointer_pos` (screen points inside
/// `image_rect`), continuing from its last point while the stroke kind stays the same.
fn paint_adv_rec_brush_to(session: &mut AdvancedRecognitionSession, pointer_pos: Pos2, image_rect: Rect, erase: bool) {
    let preview_px = adv_rec_pointer_to_image_px(pointer_pos, image_rect, session.preview_base_image.size);
    let Some((to_x, to_y)) = adv_rec_preview_px_to_working_px(session, preview_px) else {
        session.brush_last_drag_px = None;
        session.brush_last_drag_erase = erase;
        return;
    };
    let (from_x, from_y) = match session.brush_last_drag_px {
        Some((from_x, from_y)) if session.brush_last_drag_erase == erase => (from_x, from_y),
        _ => (to_x, to_y),
    };
    begin_adv_rec_brush_stroke(session, erase);
    // The working image is an integer pixel grid: dab centres snap to whole pixels. Pixel
    // coordinates stay far below 2^24, so the `as f32` conversions are exact.
    paint_soft_line_mask(
        &mut session.brush_stroke_mask,
        session.working_overlay_image.size,
        Pos2::new(from_x as f32, from_y as f32),
        Pos2::new(to_x as f32, to_y as f32),
        SoftDabTip {
            radius: i32::try_from(session.brush.radius_px().max(1)).unwrap_or(i32::MAX),
            hardness: session.brush_hardness,
            sampling: SoftDabSampling::SnappedPixelCentres,
        },
    );
    apply_adv_rec_brush_stroke(session);
    session.refresh_preview_overlay(adv_rec_segment_footprint(session.working_overlay_image.size, (from_x, from_y), (to_x, to_y), session.brush.radius_px()));
    session.brush_last_drag_px = Some((to_x, to_y));
    session.brush_last_drag_erase = erase;
}

/// The working pixels a soft brush segment `from` -> `to` of `radius` px (dab centres snapped to
/// pixels, as `paint_soft_line_mask` is called here) can change in an image of `size`: the
/// brush owner's footprint (`ms_tools::LineSegmentPx::footprint`), or an empty rect when the
/// segment misses the image. The caller maps it through the rotation into preview pixels.
fn adv_rec_segment_footprint(size: [usize; 2], from: (i32, i32), to: (i32, i32), radius: usize) -> PxRect {
    LineSegmentPx { x0: from.0, y0: from.1, x1: to.0, y1: to.1 }
        .footprint(radius, BrushPainter::Soft(SoftDabSampling::SnappedPixelCentres), PxRect::new(0, 0, size[0], size[1]))
        .unwrap_or_default()
}

/// Applies this frame's shared `view.*` input aimed at the preview (`adv_rec_view_id`): zoom
/// commands and the wheel zoom axis whose focus is this view (wheel notches of every wheel
/// sample), and its zoom-drag claim (`ms_canvas::input::ZoomDrag`, the window's own drag law).
/// Returns whether the zoom changed. A pinch sample is not applied here (the window never zoomed
/// by pinch).
fn apply_adv_rec_view_input(session: &mut AdvancedRecognitionSession, input: &InputFrame) -> bool {
    let view_id = adv_rec_view_id();
    let mut changed = false;
    for fired in input.fired_commands().iter().filter(|fired| fired.focus.is_some_and(|focus| focus.view == view_id)) {
        match fired.action {
            view::ZOOM_IN => changed |= session.scale_zoom(ADV_REC_ZOOM_STEP),
            view::ZOOM_OUT => changed |= session.scale_zoom(1.0 / ADV_REC_ZOOM_STEP),
            view::ZOOM_RESET => changed |= session.set_zoom(1.0),
            _ => {}
        }
    }
    let steps = input
        .axis_samples_for_view(view::ZOOM, view_id)
        .filter(|sample| matches!(sample.source, AxisSource::WheelY | AxisSource::WheelX))
        .fold(0_i32, |sum, sample| sum.saturating_add(sample.steps));
    if steps != 0 {
        changed |= session.scale_zoom(ADV_REC_ZOOM_STEP.powi(steps));
    }
    let dx = session.zoom_drag.step(input.claimed(view_id));
    if dx.abs() > f32::EPSILON {
        changed |= session.scale_zoom(adv_rec_zoom_drag_factor(dx));
    }
    changed
}

fn adv_rec_pointer_to_image_px(
    pointer_pos: Pos2,
    image_rect: Rect,
    image_size: [usize; 2],
) -> (i32, i32) {
    let img_w = image_size[0].max(1) as f32;
    let img_h = image_size[1].max(1) as f32;
    let rel_x = ((pointer_pos.x - image_rect.left()) / image_rect.width()).clamp(0.0, 1.0);
    let rel_y = ((pointer_pos.y - image_rect.top()) / image_rect.height()).clamp(0.0, 1.0);
    let x = (rel_x * (img_w - 1.0)).round() as i32;
    let y = (rel_y * (img_h - 1.0)).round() as i32;
    (x, y)
}

fn adv_rec_preview_px_to_working_px(
    session: &AdvancedRecognitionSession,
    preview_px: (i32, i32),
) -> Option<(i32, i32)> {
    let config = session.rotation_config();
    let preview_x = usize::try_from(preview_px.0).ok()?;
    let preview_y = usize::try_from(preview_px.1).ok()?;
    config.preview_px_to_source_px(preview_x, preview_y)
}

fn encode_adv_rec_image_override_png(
    session: &AdvancedRecognitionSession,
) -> Result<Option<Vec<u8>>, String> {
    let rotation_active = !rotation_is_effectively_zero(session.rotation_degrees);
    let overlay_has_pixels = if rotation_active {
        adv_rec_overlay_has_pixels(&session.preview_overlay_image)
    } else {
        adv_rec_overlay_has_pixels(&session.working_overlay_image)
    };
    if !rotation_active && !overlay_has_pixels {
        return Ok(None);
    }

    let image = if overlay_has_pixels {
        let (base, overlay) = if rotation_active {
            (&session.preview_base_image, &session.preview_overlay_image)
        } else {
            (&session.working_base_image, &session.working_overlay_image)
        };
        let composited = composite_adv_rec_image(base, overlay)?;
        DynamicImage::ImageRgb8(composited)
    } else {
        let base = if rotation_active {
            &session.preview_base_image
        } else {
            &session.working_base_image
        };
        let rgba = color_image_to_rgba_image(base)?;
        DynamicImage::ImageRgba8(rgba)
    };

    let mut cursor = Cursor::new(Vec::new());
    image
        .write_to(&mut cursor, ImageFormat::Png)
        .map_err(|err| tf!("translation.adv_rec.serialize_image_error", err = err))?;
    Ok(Some(cursor.into_inner()))
}

fn encode_adv_rec_selection_png(
    session: &AdvancedRecognitionSession,
    selection: AdvancedRecognitionQuickSelection,
) -> Result<Vec<u8>, String> {
    let (x0, y0, x1, y1) = selection
        .pixel_rect(session.preview_base_image.size)
        .ok_or_else(|| t!("translation.adv_rec.selection_bounds_error").to_string())?;
    if x1 <= x0 || y1 <= y0 {
        return Err(t!("translation.adv_rec.selection_too_small_error").to_string());
    }

    let crop_w = x1 - x0 + 1;
    let crop_h = y1 - y0 + 1;
    let overlay_has_pixels =
        adv_rec_overlay_crop_has_pixels(&session.preview_overlay_image, x0, y0, x1, y1);
    let image = if overlay_has_pixels {
        let composited = composite_adv_rec_image_crop(
            &session.preview_base_image,
            &session.preview_overlay_image,
            x0,
            y0,
            crop_w,
            crop_h,
        )?;
        DynamicImage::ImageRgb8(composited)
    } else {
        let rgba =
            color_image_crop_to_rgba_image(&session.preview_base_image, x0, y0, crop_w, crop_h)?;
        DynamicImage::ImageRgba8(rgba)
    };

    let mut cursor = Cursor::new(Vec::new());
    image
        .write_to(&mut cursor, ImageFormat::Png)
        .map_err(|err| tf!("translation.adv_rec.serialize_selection_error", err = err))?;
    Ok(cursor.into_inner())
}

fn adv_rec_overlay_has_pixels(overlay: &ColorImage) -> bool {
    overlay.pixels.iter().any(|px| px.a() > 0)
}

fn adv_rec_overlay_crop_has_pixels(
    overlay: &ColorImage,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) -> bool {
    let width = overlay.size[0];
    if width == 0 || overlay.size[1] == 0 {
        return false;
    }
    for y in y0..=y1 {
        let row_start = y * width;
        for x in x0..=x1 {
            if overlay.pixels[row_start + x].a() > 0 {
                return true;
            }
        }
    }
    false
}

fn composite_adv_rec_image(base: &ColorImage, overlay: &ColorImage) -> Result<RgbImage, String> {
    if base.size != overlay.size {
        return Err(t!("translation.adv_rec.overlay_size_mismatch_error").to_string());
    }
    let width = u32::try_from(base.size[0])
        .map_err(|_| t!("translation.adv_rec.image_width_too_large_error").to_string())?;
    let height = u32::try_from(base.size[1])
        .map_err(|_| t!("translation.adv_rec.image_height_too_large_error").to_string())?;
    let mut out = RgbImage::new(width, height);
    for (idx, pixel) in out.pixels_mut().enumerate() {
        let base_px = base.pixels[idx];
        let overlay_px = overlay.pixels[idx];
        let [base_r, base_g, base_b, _] = base_px.to_srgba_unmultiplied();
        let [overlay_r, overlay_g, overlay_b, overlay_a] = overlay_px.to_srgba_unmultiplied();
        let alpha = overlay_a as f32 / 255.0;
        let inv_alpha = 1.0 - alpha;
        let r = (base_r as f32 * inv_alpha + overlay_r as f32 * alpha)
            .round()
            .clamp(0.0, 255.0) as u8;
        let g = (base_g as f32 * inv_alpha + overlay_g as f32 * alpha)
            .round()
            .clamp(0.0, 255.0) as u8;
        let b = (base_b as f32 * inv_alpha + overlay_b as f32 * alpha)
            .round()
            .clamp(0.0, 255.0) as u8;
        *pixel = image::Rgb([r, g, b]);
    }
    Ok(out)
}

fn composite_adv_rec_image_crop(
    base: &ColorImage,
    overlay: &ColorImage,
    x0: usize,
    y0: usize,
    width: usize,
    height: usize,
) -> Result<RgbImage, String> {
    if base.size != overlay.size {
        return Err(t!("translation.adv_rec.overlay_size_mismatch_error").to_string());
    }
    let out_w =
        u32::try_from(width).map_err(|_| t!("translation.adv_rec.selection_width_too_large_error").to_string())?;
    let out_h =
        u32::try_from(height).map_err(|_| t!("translation.adv_rec.selection_height_too_large_error").to_string())?;
    let src_w = base.size[0];
    let mut out = RgbImage::new(out_w, out_h);
    for dy in 0..height {
        for dx in 0..width {
            let src_idx = (y0 + dy) * src_w + (x0 + dx);
            let base_px = base.pixels[src_idx];
            let overlay_px = overlay.pixels[src_idx];
            let [base_r, base_g, base_b, _] = base_px.to_srgba_unmultiplied();
            let [overlay_r, overlay_g, overlay_b, overlay_a] = overlay_px.to_srgba_unmultiplied();
            let alpha = overlay_a as f32 / 255.0;
            let inv_alpha = 1.0 - alpha;
            out.put_pixel(
                u32::try_from(dx)
                    .map_err(|_| t!("translation.adv_rec.selection_coord_too_large_error").to_string())?,
                u32::try_from(dy)
                    .map_err(|_| t!("translation.adv_rec.selection_coord_too_large_error").to_string())?,
                image::Rgb([
                    (base_r as f32 * inv_alpha + overlay_r as f32 * alpha)
                        .round()
                        .clamp(0.0, 255.0) as u8,
                    (base_g as f32 * inv_alpha + overlay_g as f32 * alpha)
                        .round()
                        .clamp(0.0, 255.0) as u8,
                    (base_b as f32 * inv_alpha + overlay_b as f32 * alpha)
                        .round()
                        .clamp(0.0, 255.0) as u8,
                ]),
            );
        }
    }
    Ok(out)
}

fn color_image_crop_to_rgba_image(
    image: &ColorImage,
    x0: usize,
    y0: usize,
    width: usize,
    height: usize,
) -> Result<RgbaImage, String> {
    let out_w =
        u32::try_from(width).map_err(|_| t!("translation.adv_rec.selection_width_too_large_error").to_string())?;
    let out_h =
        u32::try_from(height).map_err(|_| t!("translation.adv_rec.selection_height_too_large_error").to_string())?;
    let src_w = image.size[0];
    let mut out = RgbaImage::new(out_w, out_h);
    for dy in 0..height {
        for dx in 0..width {
            let src_idx = (y0 + dy) * src_w + (x0 + dx);
            let [r, g, b, a] = image.pixels[src_idx].to_srgba_unmultiplied();
            out.put_pixel(
                u32::try_from(dx)
                    .map_err(|_| t!("translation.adv_rec.selection_coord_too_large_error").to_string())?,
                u32::try_from(dy)
                    .map_err(|_| t!("translation.adv_rec.selection_coord_too_large_error").to_string())?,
                image::Rgba([r, g, b, a]),
            );
        }
    }
    Ok(out)
}

fn begin_adv_rec_brush_stroke(session: &mut AdvancedRecognitionSession, erase: bool) {
    let pixel_count = session.working_overlay_image.pixels.len();
    let needs_reset = session
        .brush_stroke_base_image
        .as_ref()
        .is_none_or(|image| image.size != session.working_overlay_image.size)
        || session.brush_stroke_erase != erase;

    if !needs_reset {
        return;
    }

    session.brush_stroke_base_image = Some(session.working_overlay_image.clone());
    session.brush_stroke_mask.clear();
    session.brush_stroke_mask.resize(pixel_count, 0.0);
    session.brush_stroke_erase = erase;
}

fn reset_adv_rec_brush_stroke(session: &mut AdvancedRecognitionSession) {
    session.brush_last_drag_px = None;
    session.brush_last_drag_erase = false;
    session.brush_stroke_base_image = None;
    session.brush_stroke_mask.clear();
    session.brush_stroke_erase = false;
}

fn apply_adv_rec_brush_stroke(session: &mut AdvancedRecognitionSession) {
    let Some(base_image) = session.brush_stroke_base_image.as_ref() else {
        return;
    };
    if base_image.size != session.working_overlay_image.size
        || session.brush_stroke_mask.len() != session.working_overlay_image.pixels.len()
    {
        return;
    }

    for ((dst, base), strength) in session
        .working_overlay_image
        .pixels
        .iter_mut()
        .zip(base_image.pixels.iter().copied())
        .zip(session.brush_stroke_mask.iter().copied())
    {
        if strength <= f32::EPSILON {
            *dst = base;
            continue;
        }
        let mut pixel = base;
        paint_overlay_pixel(
            &mut pixel,
            session.brush_color,
            strength,
            session.brush_stroke_erase,
        );
        *dst = pixel;
    }
}

fn paint_overlay_pixel(dst: &mut Color32, src: Color32, strength: f32, erase: bool) {
    let pressure = strength.clamp(0.0, 1.0);
    if pressure <= f32::EPSILON {
        return;
    }

    if erase {
        erase_overlay_pixel(dst, pressure);
        return;
    }

    let [src_r, src_g, src_b, src_a] = src.to_srgba_unmultiplied();
    let [dst_r, dst_g, dst_b, dst_a] = dst.to_srgba_unmultiplied();
    let brush_alpha = src_a as f32 / 255.0;
    let src_alpha = brush_alpha * pressure;
    if src_alpha <= f32::EPSILON {
        return;
    }
    let dst_alpha = dst_a as f32 / 255.0;
    let src_r = src_r as f32 / 255.0;
    let src_g = src_g as f32 / 255.0;
    let src_b = src_b as f32 / 255.0;
    let dst_r = dst_r as f32 / 255.0;
    let dst_g = dst_g as f32 / 255.0;
    let dst_b = dst_b as f32 / 255.0;

    let raw_alpha = src_alpha + dst_alpha * (1.0 - src_alpha);
    let mut premul_r = src_r * src_alpha + dst_r * dst_alpha * (1.0 - src_alpha);
    let mut premul_g = src_g * src_alpha + dst_g * dst_alpha * (1.0 - src_alpha);
    let mut premul_b = src_b * src_alpha + dst_b * dst_alpha * (1.0 - src_alpha);

    // Limit alpha growth so semi-transparent strokes stay semi-transparent,
    // while keeping the premultiplied color contribution from both layers.
    let capped_alpha = raw_alpha.min(dst_alpha.max(brush_alpha));
    if raw_alpha > f32::EPSILON && capped_alpha < raw_alpha {
        let scale = capped_alpha / raw_alpha;
        premul_r *= scale;
        premul_g *= scale;
        premul_b *= scale;
    }
    let out_alpha = capped_alpha;
    if out_alpha <= f32::EPSILON {
        *dst = Color32::TRANSPARENT;
        return;
    }

    let out_r = (premul_r / out_alpha).clamp(0.0, 1.0);
    let out_g = (premul_g / out_alpha).clamp(0.0, 1.0);
    let out_b = (premul_b / out_alpha).clamp(0.0, 1.0);
    *dst = Color32::from_rgba_unmultiplied(
        (out_r * 255.0).round().clamp(0.0, 255.0) as u8,
        (out_g * 255.0).round().clamp(0.0, 255.0) as u8,
        (out_b * 255.0).round().clamp(0.0, 255.0) as u8,
        (out_alpha * 255.0).round().clamp(0.0, 255.0) as u8,
    );
}

fn erase_overlay_pixel(dst: &mut Color32, pressure: f32) {
    let [dst_r, dst_g, dst_b, dst_a] = dst.to_srgba_unmultiplied();
    let dst_alpha = dst_a as f32 / 255.0;
    if dst_alpha <= f32::EPSILON {
        return;
    }
    let keep = 1.0 - pressure.clamp(0.0, 1.0);
    *dst = Color32::from_rgba_unmultiplied(
        dst_r,
        dst_g,
        dst_b,
        (dst_alpha * keep * 255.0).round().clamp(0.0, 255.0) as u8,
    );
}

fn adv_rec_target_window_size(content_size: egui::Vec2, max_size: egui::Vec2) -> egui::Vec2 {
    let content_w = content_size.x.max(1.0);
    let content_h = content_size.y.max(1.0);
    let mut out = egui::vec2(
        content_w + ADV_REC_WINDOW_UI_PAD_X,
        content_h + ADV_REC_WINDOW_UI_PAD_Y,
    );
    let hard_max_x = max_size.x.clamp(1.0, ADV_REC_WINDOW_MAX_W);
    let hard_max_y = max_size.y.clamp(1.0, ADV_REC_WINDOW_MAX_H);
    let hard_min_x = ADV_REC_WINDOW_MIN_W.min(hard_max_x);
    let hard_min_y = ADV_REC_WINDOW_MIN_H.min(hard_max_y);
    out.x = out.x.clamp(hard_min_x, hard_max_x);
    out.y = out.y.clamp(hard_min_y, hard_max_y);
    out
}

fn clamp_window_pos_to_viewport(pos: Pos2, size: egui::Vec2, viewport: Rect) -> Pos2 {
    let min_x = viewport.left();
    let min_y = viewport.top();
    let max_x = (viewport.right() - size.x).max(min_x);
    let max_y = (viewport.bottom() - size.y).max(min_y);
    egui::pos2(pos.x.clamp(min_x, max_x), pos.y.clamp(min_y, max_y))
}

fn adv_rec_window_pos(
    prev_window_rect: Option<Rect>,
    size: egui::Vec2,
    viewport: Rect,
    force_center: bool,
) -> Pos2 {
    if !force_center && let Some(prev_rect) = prev_window_rect {
        return clamp_window_pos_to_viewport(prev_rect.min, prev_rect.size(), viewport);
    }
    let centered = viewport.center() - size * 0.5;
    clamp_window_pos_to_viewport(centered, size, viewport)
}

fn spawn_adv_rec_loader_thread() -> (
    Sender<Option<AdvancedRecognitionLoadRequest>>,
    Receiver<AdvancedRecognitionLoadResult>,
    JoinHandle<()>,
) {
    let (request_tx, request_rx) = mpsc::channel::<Option<AdvancedRecognitionLoadRequest>>();
    let (result_tx, result_rx) = mpsc::channel::<AdvancedRecognitionLoadResult>();
    let handle = thread::spawn(move || {
        let mut cached_page: Option<(PathBuf, RgbaImage)> = None;
        while let Ok(message) = request_rx.recv() {
            let Some(request) = message else {
                break;
            };
            let image = if cached_page
                .as_ref()
                .is_some_and(|(path, _)| *path == request.page_path)
            {
                if let Some((_, rgba)) = cached_page.as_ref() {
                    crop_page_image_to_color_image(
                        &DynamicImage::ImageRgba8(rgba.clone()),
                        request.selection.uv_rect,
                        &request.page_path,
                    )
                } else {
                    Err(t!("translation.adv_rec.cache_internal_error").to_string())
                }
            } else {
                match ms_page_ops::page_decode::open_page_image(&request.page_path) {
                    Ok(decoded) => {
                        cached_page = Some((request.page_path.clone(), decoded.to_rgba8()));
                        crop_page_image_to_color_image(
                            &decoded,
                            request.selection.uv_rect,
                            &request.page_path,
                        )
                    }
                    Err(ms_page_ops::page_decode::PageDecodeError::TooLarge(size)) => {
                        ms_log::runtime_log::log_warn(format!("[adv_rec] page {} refused by the page limits: {size}", request.page_path.display()));
                        Err(ms_project::page_too_large_message(&request.page_path, size))
                    }
                    Err(err @ (ms_page_ops::page_decode::PageDecodeError::Io(_) | ms_page_ops::page_decode::PageDecodeError::Image(_))) => Err(tf!("translation.adv_rec.open_image_error", request = request.page_path.display(), err = err)),
                }
            };
            if result_tx
                .send(AdvancedRecognitionLoadResult {
                    job_id: request.job_id,
                    selection: request.selection,
                    image,
                })
                .is_err()
            {
                break;
            }
        }
    });
    (request_tx, result_rx, handle)
}

fn crop_page_image_to_color_image(
    source: &DynamicImage,
    uv_rect: [f32; 4],
    page_path: &Path,
) -> Result<ColorImage, String> {
    let (img_w, img_h) = source.dimensions();
    if img_w == 0 || img_h == 0 {
        return Err(tf!("translation.adv_rec.empty_image_error", page_path = page_path.display()));
    }

    // The one uv -> pixel rule (`page_crop`), so this preview crops exactly the pixels the OCR
    // worker and the region detection crop for the same selection.
    let Some(rect) = page_crop::uv_rect_to_pixel_rect(uv_rect, img_w, img_h) else {
        return Err(t!("translation.adv_rec.selection_too_small_window_error").to_string());
    };

    let crop = source.crop_imm(rect.x, rect.y, rect.width, rect.height).to_rgba8();
    Ok(ColorImage::from_rgba_unmultiplied(
        [crop.width() as usize, crop.height() as usize],
        crop.as_raw(),
    ))
}

fn rotation_is_effectively_zero(rotation_degrees: f32) -> bool {
    rotation_degrees.abs() <= ADV_REC_ROTATION_EPSILON_DEG
}

#[derive(Clone, Copy)]
struct RotationRasterConfig {
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    src_center: egui::Vec2,
    dst_center: egui::Vec2,
    cos_a: f32,
    sin_a: f32,
    identity: bool,
}

impl RotationRasterConfig {
    fn new(image: &ColorImage, rotation_degrees: f32) -> Self {
        let src_w = image.size[0];
        let src_h = image.size[1];
        if src_w == 0 || src_h == 0 || rotation_is_effectively_zero(rotation_degrees) {
            return Self {
                src_w,
                src_h,
                dst_w: src_w,
                dst_h: src_h,
                src_center: egui::Vec2::ZERO,
                dst_center: egui::Vec2::ZERO,
                cos_a: 1.0,
                sin_a: 0.0,
                identity: true,
            };
        }

        let angle = rotation_degrees.to_radians();
        let cos_a = angle.cos();
        let sin_a = angle.sin();
        let src_center = egui::vec2((src_w as f32 - 1.0) * 0.5, (src_h as f32 - 1.0) * 0.5);
        let corners = [
            egui::vec2(0.0, 0.0),
            egui::vec2(src_w as f32 - 1.0, 0.0),
            egui::vec2(0.0, src_h as f32 - 1.0),
            egui::vec2(src_w as f32 - 1.0, src_h as f32 - 1.0),
        ];
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for corner in corners {
            let rel_x = corner.x - src_center.x;
            let rel_y = corner.y - src_center.y;
            let rot_x = rel_x * cos_a - rel_y * sin_a;
            let rot_y = rel_x * sin_a + rel_y * cos_a;
            min_x = min_x.min(rot_x);
            min_y = min_y.min(rot_y);
            max_x = max_x.max(rot_x);
            max_y = max_y.max(rot_y);
        }
        let dst_w = (max_x - min_x).ceil().max(0.0) as usize + 1;
        let dst_h = (max_y - min_y).ceil().max(0.0) as usize + 1;
        let dst_center = egui::vec2((dst_w as f32 - 1.0) * 0.5, (dst_h as f32 - 1.0) * 0.5);

        Self {
            src_w,
            src_h,
            dst_w,
            dst_h,
            src_center,
            dst_center,
            cos_a,
            sin_a,
            identity: false,
        }
    }

    /// The preview pixels whose nearest source sample (`fill_rotated_row`) can lie in `rect`
    /// (source pixels), clipped to the preview: the rect grown by one pixel, its corners rotated
    /// forward, the bounding box grown by one more pixel. Conservative (covers every such pixel);
    /// the identity rotation answers `rect` clipped.
    fn source_rect_to_preview_rect(self, rect: PxRect) -> PxRect {
        if rect.is_empty() {
            return PxRect::new(0, 0, 0, 0);
        }
        if self.identity {
            return rect.intersect(PxRect::new(0, 0, self.dst_w, self.dst_h));
        }
        let [max_x, max_y] = rect.max_exclusive();
        // Pixel coordinates of a page crop stay far below 2^24, so the f32 conversions are exact.
        let (x0, y0) = (rect.x as f32 - 1.0, rect.y as f32 - 1.0);
        let (x1, y1) = (max_x as f32, max_y as f32);
        let mut lo = egui::vec2(f32::INFINITY, f32::INFINITY);
        let mut hi = egui::vec2(f32::NEG_INFINITY, f32::NEG_INFINITY);
        for (sx, sy) in [(x0, y0), (x1, y0), (x0, y1), (x1, y1)] {
            let rel_x = sx - self.src_center.x;
            let rel_y = sy - self.src_center.y;
            // Forward rotation: the inverse of `fill_rotated_row`'s preview -> source map.
            let px = rel_x * self.cos_a - rel_y * self.sin_a + self.dst_center.x;
            let py = rel_x * self.sin_a + rel_y * self.cos_a + self.dst_center.y;
            lo = lo.min(egui::vec2(px, py));
            hi = hi.max(egui::vec2(px, py));
        }
        let min = [preview_px_floor(lo.x - 1.0, self.dst_w), preview_px_floor(lo.y - 1.0, self.dst_h)];
        let max = [preview_px_floor(hi.x + 2.0, self.dst_w), preview_px_floor(hi.y + 2.0, self.dst_h)];
        PxRect::from_min_max_exclusive(min, max)
    }

    fn preview_px_to_source_px(self, preview_x: usize, preview_y: usize) -> Option<(i32, i32)> {
        if self.dst_w == 0 || self.dst_h == 0 {
            return None;
        }
        let x = preview_x.min(self.dst_w.saturating_sub(1));
        let y = preview_y.min(self.dst_h.saturating_sub(1));
        let rel_x = x as f32 - self.dst_center.x;
        let rel_y = y as f32 - self.dst_center.y;
        let src_rel_x = rel_x * self.cos_a + rel_y * self.sin_a;
        let src_rel_y = -rel_x * self.sin_a + rel_y * self.cos_a;
        let src_x = src_rel_x + self.src_center.x;
        let src_y = src_rel_y + self.src_center.y;
        let rounded_x = src_x.round() as i32;
        let rounded_y = src_y.round() as i32;
        if rounded_x < 0
            || rounded_y < 0
            || rounded_x >= self.src_w as i32
            || rounded_y >= self.src_h as i32
        {
            return None;
        }
        Some((rounded_x, rounded_y))
    }
}

/// `value.floor()` clamped to `0..=limit`; NaN maps to 0.
fn preview_px_floor(value: f32, limit: usize) -> usize {
    if value.is_nan() || value <= 0.0 {
        return 0;
    }
    // `f32 as usize` saturates; the value is non-negative and clamped to `limit` right after.
    (value.floor() as usize).min(limit)
}

fn rotate_color_image_with_config(
    image: &ColorImage,
    config: RotationRasterConfig,
    transparent_outside: bool,
) -> ColorImage {
    if config.identity {
        return image.clone();
    }

    let mut out = ColorImage::filled(
        [config.dst_w.max(1), config.dst_h.max(1)],
        if transparent_outside {
            Color32::TRANSPARENT
        } else {
            image.pixels[0]
        },
    );

    if out.pixels.len() >= ADV_REC_ROTATION_PARALLEL_PIXELS_THRESHOLD {
        out.pixels
            .par_chunks_mut(out.size[0])
            .enumerate()
            .for_each(|(y, row)| fill_rotated_row(row, image, y, config, transparent_outside));
    } else {
        for (y, row) in out.pixels.chunks_mut(out.size[0]).enumerate() {
            fill_rotated_row(row, image, y, config, transparent_outside);
        }
    }
    out
}

fn fill_rotated_row(
    row: &mut [Color32],
    image: &ColorImage,
    y: usize,
    config: RotationRasterConfig,
    transparent_outside: bool,
) {
    let rel_y = y as f32 - config.dst_center.y;
    for (x, pixel) in row.iter_mut().enumerate() {
        let rel_x = x as f32 - config.dst_center.x;
        let src_rel_x = rel_x * config.cos_a + rel_y * config.sin_a;
        let src_rel_y = -rel_x * config.sin_a + rel_y * config.cos_a;
        let src_x = src_rel_x + config.src_center.x;
        let src_y = src_rel_y + config.src_center.y;
        *pixel = sample_rotated_color_pixel(image, src_x, src_y, transparent_outside);
    }
}

fn sample_rotated_color_pixel(
    image: &ColorImage,
    src_x: f32,
    src_y: f32,
    transparent_outside: bool,
) -> Color32 {
    let src_w = image.size[0] as i32;
    let src_h = image.size[1] as i32;
    let x = src_x.round() as i32;
    let y = src_y.round() as i32;
    if transparent_outside && (x < 0 || y < 0 || x >= src_w || y >= src_h) {
        return Color32::TRANSPARENT;
    }
    let clamped_x = x.clamp(0, src_w.saturating_sub(1)) as usize;
    let clamped_y = y.clamp(0, src_h.saturating_sub(1)) as usize;
    image.pixels[clamped_y.saturating_mul(image.size[0]) + clamped_x]
}

fn color_image_to_rgba_image(image: &ColorImage) -> Result<RgbaImage, String> {
    let width = u32::try_from(image.size[0])
        .map_err(|_| t!("translation.adv_rec.image_width_too_large_error").to_string())?;
    let height = u32::try_from(image.size[1])
        .map_err(|_| t!("translation.adv_rec.image_height_too_large_error").to_string())?;
    let mut raw = Vec::with_capacity(image.pixels.len().saturating_mul(4));
    for pixel in &image.pixels {
        raw.extend_from_slice(&pixel.to_srgba_unmultiplied());
    }
    RgbaImage::from_raw(width, height, raw)
        .ok_or_else(|| t!("translation.adv_rec.build_rgba_error").to_string())
}

#[cfg(test)]
mod tests;
