/*
FILE HEADER (tabs/typing/mask.rs)
- Назначение: бинарная маска обрезки (`mask_page_{idx}.png`) для вкладки `Текст`.
- Ключевые сущности:
  - `TypingMaskLayer`: загрузка/хранение/редактирование/сохранение масок по страницам,
    the yellow mask overlay as GPU tiles through `ms_widgets::tiled_image::TiledImage` (tile side
    `EDIT_TILE_SIDE` capped at `max_texture_side`, empty tiles hold no texture, unbudgeted
    uploads, fitted draw culled by the clip rect),
    LRU snapshots/eviction for reconstructable mask overlay GPU tiles,
    панель инструментов маски, режим кисти и режим заливки по цвету.
  - `TypingPageMask`: runtime state of one page's mask (0/255 bytes, painted count, the overlay's
    `TiledImage` whose dirty tiles are marked by strokes and fills).
- Ключевые методы:
  - `ensure_loader_started` + `poll_loader`: фоновая загрузка всех `mask_page_*.png`.
  - `has_jobs_in_flight` / `status_error_hide_at`: what the tab's repaint rule needs — the mask
    workers wake no frame, and the status line has a deadline; an open panel alone needs no frames.
  - `set_panel_open` + `draw_mask_tab_body`: открытие/закрытие маски и содержимое
    вкладки `typing.mask` панельного дока (кнопки, переключение режима заливки,
    слайдер допуска цвета). Саму панель — позицию, размер, сворачивание и заголовок
    вкладки — рисует док (`crates/ms-widgets/src/panel_dock`); `expire_status_error`
    вызывается каждый кадр, чтобы TTL статуса истекал и при закрытой панели.
  - `draw_page_mask_overlay_and_handle_input`: draws the mask over the page and runs the brush
    without blocking the GUI. Input is the declared gestures of the `typing.mask_edit`
    sub-context (`tab/input.rs`): `typing.mask.paint` / `typing.mask.erase` (erase decided at the
    stroke's press, e.g. RMB or the `typing.mask.erase_mode` modifier + LMB) and, in fill mode,
    `typing.mask.fill`. The brush size is the shared `MaskBrush` actions (`brush.size`,
    `brush.smaller` / `brush.larger`, applied by `apply_brush_input` while the tab publishes
    `ms_tools::mask_brush::BRUSH_ACTIVE`); the cursor is a ring with the correct scene radius.
    Returns `true` only when the page's bit mask really changed. In fill mode it starts a flood
    fill on a worker over the composited colour (`page + clean overlay`) from the shared cache.
  - `set_input_labels`: the binding texts of the tab's hints (`TypingInputLabels`).
  - `clip_overlay_rgba_if_needed`: бинарное обрезание RGBA-текста по маске страницы.
  - `export_masks_snapshot`: отдаёт снимок масок (по страницам) для фонового экспорта
    финальных изображений без доступа к внутреннему mutable-состоянию слоя.
  - `masks_loaded`: готовность all-pages маски (загрузчик всей главы завершён) — гейт
    для whole-project экспорта/сохранения, чтобы снимок масок не был неполным.
  - `edit_count`: monotonic count of user mask edits (one per brush gesture, applied fill or
    page clear). The mask is outside the autosave gate's writers, so the single-image session
    compares this counter with its saved baseline to tell whether the mask changed since.

- Контракты:
  - Mask data is binary alpha (`0` / `255`); RGBA buffers must match `width * height * 4`, mask buffers
    `width * height`, and public helpers reject invalid sizes instead of panicking.
  - Mask files live in the COMMITTED `text_images/` (not the `_unsaved` staging dir), page-indexed
    independently of the layer PNGs; they are written directly there on panel close, so mask edits
    persist at once and unvisited pages' masks stay on disk untouched — project save
    (`copy_dir_overwrite_except`) needs no mask handling (and gates on layers only, not on masks). The
    whole-chapter eager loader loads every mask at chapter open; `masks_loaded(project)` gates the
    whole-project export so `export_masks_snapshot` is never partial
    (`masks_loaded_is_false_until_loader_finishes_for_the_chapter` pins `masks_loaded_for_dir`).
  - The clip maps a layer's own `(u, v)` onto page UV through the shared mesh sampler
    (`ms_models::layer_model::geometry::MeshGrid`, run on the UV control points); export and live
    rendering use the same sampling. Clipping applies only when the layer enables its mask clip.
  - A CLIP NEVER FALLS BACK TO THE UNCLIPPED LAYER: a layer with no pixel inside the page mask (mask clip
    on) is drawn and exported EMPTY; a page whose mask has no painted pixel clips nothing
    (`page_mask_active`; "has a painted pixel" is an O(1) count kept here).
*/
use ms_log::trace::cat;
use ms_memory::{
    CacheEvictionReport, CacheEvictionRequest, CacheReloadCost, CacheResourceInfo,
    CacheResourceKind, select_eviction_candidates,
};
use ms_models::clean_overlays_model::CleanOverlaysModel;
use ms_models::layer_model::geometry::MeshGrid;
use ms_project::ProjectData;
use crate::tab::PageView;
use crate::tab::input::{self, TypingInputLabels};
use ms_input::{HitPhase, InputFrame};
use ms_tools::{BinaryMaskMut, LineSegmentPx, MaskBrush};
use ms_widgets::WheelSlider;
use ms_widgets::tiled_image::{EDIT_TILE_SIDE, PxRect, TileContent, TileGrid, TiledImage, UploadBudget};
use eframe::egui;
use egui::{Color32, CursorIcon, Id, Pos2, Rect, Sense};
// `write_image` is a `PngEncoder` method from this trait; needed for the in-memory
// PNG encode that replaces `image::save_buffer` on the storage seam.
use image::ImageEncoder;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use ms_thread as thread;

const MASK_FILE_PREFIX: &str = "mask_page_";
const MASK_FILE_SUFFIX: &str = ".png";
const MASK_BRUSH_SLIDER_MIN_RADIUS_PX: usize = 1;
const MASK_BRUSH_SLIDER_MAX_RADIUS_PX: usize = 200;
const MASK_STATUS_ERROR_SECONDS: f64 = 4.0;
const MASK_OVERLAY_RGBA: [u8; 4] = [245, 210, 60, 120];
const MASK_FILL_TOLERANCE_DEFAULT: u8 = 18;
const MASK_FILL_TOLERANCE_MIN: u8 = 0;
const MASK_FILL_TOLERANCE_MAX: u8 = 255;

type TypingMaskLoadResponse = (PathBuf, Result<Vec<TypingMaskLoadedPage>, String>);

struct TypingMaskLoadedPage {
    page_idx: usize,
    width: usize,
    height: usize,
    data: Vec<u8>,
}

struct TypingMaskSavePage {
    page_idx: usize,
    width: usize,
    height: usize,
    data: Vec<u8>,
}

struct TypingMaskFillJobResult {
    page_idx: usize,
    width: usize,
    height: usize,
    data: Vec<u8>,
    dirty_rect: Option<(usize, usize, usize, usize)>,
}

#[derive(Clone)]
pub(crate) struct TypingMaskExportPage {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy)]
struct TypingMaskStrokeState {
    page_idx: usize,
    erase: bool,
    last_scene_pos: Pos2,
    /// This gesture already counted as one mask edit (`TypingMaskLayer::edit_count`).
    counted: bool,
}

struct TypingPageMask {
    width: usize,
    height: usize,
    /// Row-major mask bytes (0 = off). Written only through the methods below, which keep
    /// `painted` exact.
    data: Vec<u8>,
    /// Number of non-zero bytes of `data`: the O(1) answer of `has_active_pixels`, asked every frame
    /// by the clip passes. Recounted on load / fill result, adjusted by the stroke's rectangle on
    /// paint and erase, zeroed by a clear.
    painted: usize,
    /// The yellow overlay as GPU tiles (`ms_widgets::tiled_image`, preferred side
    /// `EDIT_TILE_SIDE`, capped at the backend's `max_texture_side`). Tiles without a painted
    /// pixel hold no texture. Every tile is pending on the first sync and after `clear`; edits
    /// mark only the tiles they touch. Synced only through the owner's logged policy
    /// (`sync_with_logged`), which also holds the grid-failure latch.
    overlay: TiledImage,
    /// `cumulative_frame_nr` of the last overlay draw with a resident tile (eviction LRU input).
    last_texture_used_frame: u64,
}

impl TypingPageMask {
    /// The mask of page `page_idx`, `width` x `height` with `data`, its painted count taken once;
    /// no overlay texture until the first draw (which uploads only the non-empty tiles).
    fn new(page_idx: usize, width: usize, height: usize, data: Vec<u8>) -> Self {
        let painted = count_painted(&data);
        // Texture names stay "typing-mask-overlay-page-{page}-tile-{index}" (the owner appends "-{index}").
        let overlay = TiledImage::new(format!("typing-mask-overlay-page-{page_idx}-tile"), egui::TextureOptions::LINEAR, EDIT_TILE_SIDE);
        Self { width, height, data, painted, overlay, last_texture_used_frame: 0 }
    }

    /// Whether any pixel is painted (O(1)).
    fn has_active_pixels(&self) -> bool {
        self.painted > 0
    }

    /// Replaces the whole mask contents (a flood-fill result), recounting once.
    fn replace_data(&mut self, data: Vec<u8>) {
        self.painted = count_painted(&data);
        self.data = data;
    }

    /// Erases every pixel.
    fn clear_pixels(&mut self) {
        self.data.fill(0);
        self.painted = 0;
    }

    /// Painted bytes inside the half-open box `[x0, x1) x [y0, y1)` (clamped to the mask).
    fn painted_in(&self, x0: usize, y0: usize, x1: usize, y1: usize) -> usize {
        let (x1, y1) = (x1.min(self.width), y1.min(self.height));
        (y0.min(y1)..y1).map(|y| count_painted(self.data.get(y * self.width + x0.min(x1)..y * self.width + x1).unwrap_or(&[]))).sum()
    }
}

/// Number of non-zero bytes of `data`.
fn count_painted(data: &[u8]) -> usize {
    data.iter().filter(|v| **v > 0).count()
}

pub struct TypingMaskLayer {
    panel_open: bool,
    fill_mode: bool,
    fill_tolerance: u8,
    loaded_project_dir: Option<PathBuf>,
    loaded_text_images_dir: Option<PathBuf>,
    loading_project_dir: Option<PathBuf>,
    loading_rx: Option<Receiver<TypingMaskLoadResponse>>,
    save_rx: Option<Receiver<Result<(), String>>>,
    fill_job_rx: Option<Receiver<Result<TypingMaskFillJobResult, String>>>,
    save_requested_while_busy: bool,
    overlays_model: Option<Arc<Mutex<CleanOverlaysModel>>>,
    masks: HashMap<usize, TypingPageMask>,
    changed_pages: HashSet<usize>,
    active_stroke: Option<TypingMaskStrokeState>,
    mask_brush: MaskBrush,
    status_error: Option<(String, f64)>,
    /// Monotonic count of user mask edits: one per brush gesture that changed pixels, per applied
    /// fill and per page clear (never per frame; loading a chapter's masks is not an edit). The mask
    /// is outside the autosave gate's writers, so this is how a caller tells "edited since X".
    edit_count: u64,
    /// Binding texts of the tab's hints (pushed by the tab when they change).
    input_labels: TypingInputLabels,
}

impl Default for TypingMaskLayer {
    fn default() -> Self {
        Self {
            panel_open: false,
            fill_mode: false,
            fill_tolerance: MASK_FILL_TOLERANCE_DEFAULT,
            loaded_project_dir: None,
            loaded_text_images_dir: None,
            loading_project_dir: None,
            loading_rx: None,
            save_rx: None,
            fill_job_rx: None,
            save_requested_while_busy: false,
            overlays_model: None,
            masks: HashMap::new(),
            changed_pages: HashSet::new(),
            active_stroke: None,
            mask_brush: MaskBrush::default(),
            status_error: None,
            edit_count: 0,
            input_labels: TypingInputLabels::default(),
        }
    }
}

impl TypingMaskLayer {
    pub fn set_overlays_model(&mut self, model: Arc<Mutex<CleanOverlaysModel>>) {
        self.overlays_model = Some(model);
    }

    pub fn is_panel_open(&self) -> bool {
        self.panel_open
    }

    /// Whether a mask worker (chapter load, save or colour fill) is still running. Its worker
    /// schedules no frame of its own, so the tab keeps frames coming while this is true and the
    /// result is picked up by `poll_loader` / `poll_save_jobs` / `poll_fill_jobs`.
    #[must_use]
    pub fn has_jobs_in_flight(&self) -> bool {
        self.loading_rx.is_some() || self.save_rx.is_some() || self.fill_job_rx.is_some()
    }

    /// Hide deadline (egui input time) of the panel's status line, if one is shown; the tab
    /// wakes the GUI then so `expire_status_error` can take it down on time.
    #[must_use]
    pub fn status_error_hide_at(&self) -> Option<f64> {
        self.status_error.as_ref().map(|(_, hide_at)| *hide_at)
    }

    /// Sets the binding texts the mask tab's hints show (`tab/input.rs`).
    pub(crate) fn set_input_labels(&mut self, labels: TypingInputLabels) {
        self.input_labels = labels;
    }

    pub fn gpu_memory_snapshot(&self, pinned_pages: &BTreeSet<usize>) -> Vec<CacheResourceInfo> {
        self.masks
            .iter()
            .filter(|(_, mask)| mask.overlay.resident_bytes() > 0)
            .map(|(page_idx, mask)| CacheResourceInfo {
                id: format!("typing-mask-gpu:{page_idx}"),
                kind: CacheResourceKind::TypingMaskGpu,
                page_idx: Some(*page_idx),
                estimated_bytes: u64::try_from(mask.overlay.resident_bytes()).unwrap_or(u64::MAX),
                last_used_frame: mask.last_texture_used_frame,
                reload_cost: CacheReloadCost::RebuildFromModel,
                dirty: false,
                visible: pinned_pages.contains(page_idx),
                reconstructable: true,
            })
            .collect()
    }

    pub fn evict_gpu_cache(&mut self, request: &CacheEvictionRequest) -> CacheEvictionReport {
        let snapshot = self.gpu_memory_snapshot(&request.pinned_pages);
        let candidates = select_eviction_candidates(&snapshot, request);
        let mut evicted = Vec::new();
        let mut freed = 0_u64;
        for resource in candidates.resources {
            let Some(page_idx) = resource.page_idx else {
                continue;
            };
            let Some(mask) = self.masks.get_mut(&page_idx) else {
                continue;
            };
            if mask.overlay.resident_bytes() == 0 {
                continue;
            }
            // The next draw rebuilds the grid with every tile pending.
            mask.overlay.clear();
            mask.last_texture_used_frame = 0;
            freed = freed.saturating_add(resource.estimated_bytes);
            evicted.push(resource);
        }
        CacheEvictionReport {
            resources: evicted,
            estimated_freed_bytes: freed,
        }
    }

    pub fn set_panel_open(&mut self, ctx: &egui::Context, is_open: bool) {
        if self.panel_open == is_open {
            return;
        }
        self.panel_open = is_open;
        self.active_stroke = None;
        self.fill_mode = false;
        self.fill_job_rx = None;
        if !is_open {
            self.request_save_all();
        }
        if is_open {
            ctx.request_repaint();
        }
    }

    pub fn ensure_loader_started(&mut self, project: &ProjectData) {
        let project_dir = project.project_dir.clone();
        if self.loaded_project_dir.as_ref() == Some(&project_dir) {
            return;
        }
        if self.loading_project_dir.as_ref() == Some(&project_dir) {
            return;
        }

        self.masks.clear();
        self.changed_pages.clear();
        self.active_stroke = None;
        self.status_error = None;
        self.save_rx = None;
        self.fill_job_rx = None;
        self.fill_mode = false;
        self.save_requested_while_busy = false;
        self.loaded_project_dir = None;
        self.loaded_text_images_dir = None;

        let text_images_dir = project.paths.text_images_dir.clone();
        let (tx, rx) = mpsc::channel::<TypingMaskLoadResponse>();
        let project_dir_for_thread = project_dir.clone();
        let text_images_dir_for_thread = text_images_dir.clone();
        thread::spawn(move || {
            let result = load_masks_from_text_images_dir(&text_images_dir_for_thread);
            // A closed channel means the mask layer was dropped (tab reset / project switch); the
            // loaded masks only feed that layer. Nobody is left to report to, so the send result is
            // deliberately ignored.
            let _ = tx.send((project_dir_for_thread, result));
        });

        self.loading_project_dir = Some(project_dir);
        self.loading_rx = Some(rx);
        self.loaded_text_images_dir = Some(text_images_dir);
    }

    pub fn poll_loader(&mut self, ctx: &egui::Context) -> bool {
        let Some(rx) = self.loading_rx.as_ref() else {
            return false;
        };
        match rx.try_recv() {
            Ok((project_dir, result)) => {
                self.loading_rx = None;
                self.loading_project_dir = None;
                self.loaded_project_dir = Some(project_dir);
                match result {
                    Ok(loaded_pages) => {
                        self.masks.clear();
                        self.changed_pages.clear();
                        for page in loaded_pages {
                            self.changed_pages.insert(page.page_idx);
                            self.masks.insert(
                                page.page_idx,
                                TypingPageMask::new(page.page_idx, page.width, page.height, page.data),
                            );
                        }
                        true
                    }
                    Err(err) => {
                        self.masks.clear();
                        self.changed_pages.clear();
                        self.set_error(ctx, err);
                        true
                    }
                }
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.loading_rx = None;
                self.loading_project_dir = None;
                self.set_error(ctx, t!("typing.mask.load_result_error"));
                true
            }
        }
    }

    pub fn poll_save_jobs(&mut self, ctx: &egui::Context) -> bool {
        let recv_result = {
            let Some(rx) = self.save_rx.as_ref() else {
                return false;
            };
            match rx.try_recv() {
                Ok(result) => Some(Ok(result)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(
                    t!("typing.mask.save_channel_error").to_string(),
                )),
            }
        };
        let Some(recv_result) = recv_result else {
            return false;
        };
        self.save_rx = None;
        match recv_result {
            Ok(Ok(())) => {}
            Ok(Err(err)) | Err(err) => self.set_error(ctx, err),
        }
        if self.save_requested_while_busy {
            self.save_requested_while_busy = false;
            self.request_save_all();
        }
        true
    }

    pub fn poll_fill_jobs(&mut self, ctx: &egui::Context) -> bool {
        let recv_result = {
            let Some(rx) = self.fill_job_rx.as_ref() else {
                return false;
            };
            match rx.try_recv() {
                Ok(result) => Some(Ok(result)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(
                    t!("typing.mask.fill_channel_error").to_string(),
                )),
            }
        };
        let Some(recv_result) = recv_result else {
            return false;
        };
        self.fill_job_rx = None;
        match recv_result {
            Ok(Ok(job)) => {
                let Some(mask) = self.masks.get_mut(&job.page_idx) else {
                    return true;
                };
                if mask.width != job.width
                    || mask.height != job.height
                    || mask.data.len() != job.data.len()
                {
                    self.set_error(
                        ctx,
                        t!("typing.mask.fill_result_stale_error"),
                    );
                    return true;
                }
                let changed = job.dirty_rect.is_some();
                ms_log::trace_log!(
                    cat::TYPING,
                    "mask_fill result=ok page={} changed={}",
                    job.page_idx,
                    changed
                );
                if changed {
                    mask.replace_data(job.data);
                    if let Some((x, y, w, h)) = job.dirty_rect {
                        mark_mask_dirty_rect(mask, x, y, w, h);
                    } else {
                        mark_mask_dirty_full(mask);
                    }
                    self.changed_pages.insert(job.page_idx);
                    self.note_edit();
                }
                true
            }
            Ok(Err(err)) | Err(err) => {
                ms_log::trace_log!(cat::TYPING, "mask_fill result=err err={}", err);
                self.set_error(ctx, err);
                true
            }
        }
    }

    pub fn take_changed_pages(&mut self) -> Vec<usize> {
        self.changed_pages.drain().collect()
    }

    /// Drops the panel's status line once its display time has elapsed.
    ///
    /// Called once per frame by the typing tab, independently of whether the mask
    /// dock tab is drawn: the tab's body only runs while the panel is open, so an
    /// error raised right before closing it would otherwise still be waiting there
    /// when the user reopens the panel minutes later.
    pub fn expire_status_error(&mut self, ctx: &egui::Context) {
        let now_s = ctx.input(|i| i.time);
        if self
            .status_error
            .as_ref()
            .is_some_and(|(_, hide_at)| now_s >= *hide_at)
        {
            self.status_error = None;
        }
    }

    /// Renders the «Маска» dock tab BODY: the brush radius (in brush mode), the
    /// fill colour tolerance, the fill-mode toggle, the per-page clear button, the
    /// mode hints and the status line.
    ///
    /// The surrounding panel — position, size, collapse and the tab header —
    /// belongs to the panel dock (`crates/ms-widgets/src/panel_dock`); this method only fills
    /// the `ui` it is given, and the dock only runs it while the panel is open
    /// (`is_panel_open`). `current_page_idx` is the 0-based page the clear button
    /// acts on; it is shown 1-based.
    pub fn draw_mask_tab_body(&mut self, ui: &mut egui::Ui, current_page_idx: usize) {
        ui.label(tf!(
            "typing.mask.page_status",
            current_page_idx = current_page_idx.saturating_add(1)
        ));
        if !self.fill_mode {
            let mut radius = self.mask_brush.radius_px();
            if ui
                .add(
                    WheelSlider::new(
                        &mut radius,
                        MASK_BRUSH_SLIDER_MIN_RADIUS_PX..=MASK_BRUSH_SLIDER_MAX_RADIUS_PX,
                    )
                    .text(t!("typing.mask.brush_px_label")),
                )
                .changed()
            {
                self.mask_brush.set_radius_px(radius);
            }
        }
        let mut tolerance = self.fill_tolerance;
        if ui
            .add(
                WheelSlider::new(
                    &mut tolerance,
                    MASK_FILL_TOLERANCE_MIN..=MASK_FILL_TOLERANCE_MAX,
                )
                .text(t!("typing.mask.color_tolerance_label")),
            )
            .changed()
        {
            self.fill_tolerance = tolerance;
        }
        let fill_button_label = if self.fill_mode {
            t!("typing.mask.undo_fill_button")
        } else {
            t!("typing.mask.fill_button")
        };
        if ui.button(fill_button_label).clicked() {
            self.fill_mode = !self.fill_mode;
            self.active_stroke = None;
            if !self.fill_mode {
                self.fill_job_rx = None;
            }
            ui.ctx().request_repaint();
        }
        if self.fill_job_rx.is_some() {
            ui.label(t!("typing.mask.fill_processing_status"));
        }
        let clear_enabled = self.masks.contains_key(&current_page_idx);
        if ui
            .add_enabled(
                clear_enabled,
                egui::Button::new(t!("typing.mask.clear_page_button")),
            )
            .clicked()
        {
            self.clear_mask_page(current_page_idx);
        }
        ui.separator();
        if self.fill_mode {
            ui.label(tf!("typing.mask.fill_hint", binding = self.input_labels.mask_fill.as_str()));
            ui.label(t!("typing.mask.hint_cursor_crosshair"));
        } else {
            ui.label(tf!("typing.mask.paint_hint", binding = self.input_labels.mask_paint.as_str()));
            ui.label(tf!("typing.mask.erase_hint", binding = self.input_labels.mask_erase.as_str()));
        }
        if let Some((message, _)) = self.status_error.as_ref() {
            ui.separator();
            ui.colored_label(ms_theme::status::ERROR, message);
        }
    }

    /// Draws the mask of `view`'s page and runs the mask gestures of `input` on it (see the file
    /// header). The brush senses DRAGS only, so its stroke starts at the press (a click paints a
    /// dot); fill mode senses CLICKS only. A stroke paints or erases as decided at its press.
    pub fn draw_page_mask_overlay_and_handle_input(&mut self, ui: &mut egui::Ui, view: PageView, input: &InputFrame) -> bool {
        let page_idx = view.page_idx;
        let image_rect = view.image_rect;
        if !self.panel_open {
            self.active_stroke = None;
            return false;
        }

        let mut mask_changed = false;
        let sense = if self.fill_mode { Sense::click() } else { Sense::drag() };
        let response = ui.interact(
            image_rect,
            Id::new(("typing_mask_overlay_page", page_idx)),
            sense,
        );
        if response.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::Crosshair);
        }

        let pointer_pos = response
            .interact_pointer_pos()
            .or_else(|| response.hover_pos());
        let hover_pos = response.hover_pos();
        let gesture = input.gesture_for(&response, &[(input::TARGET_MASK_PAGE, true)]);
        if self.fill_mode {
            self.active_stroke = None;
            let fill_clicked = gesture.as_ref().is_some_and(|hit| hit.action == input::MASK_FILL && hit.phase == HitPhase::Clicked);
            if fill_clicked
                && self.fill_job_rx.is_none()
                && pointer_pos.is_some_and(|pos| image_rect.contains(pos))
                && let Some(pos) = pointer_pos
                && let Err(err) = self.start_fill_job(ui.ctx(), view, pos)
            {
                self.set_error(ui.ctx(), err);
            }
        } else {
            // `Some(erase)` while a paint / erase stroke runs (its press decided which).
            let mode = gesture.filter(|hit| matches!(hit.phase, HitPhase::DragStarted | HitPhase::Dragging)).and_then(|hit| {
                if hit.action == input::MASK_ERASE {
                    Some(true)
                } else if hit.action == input::MASK_PAINT {
                    Some(false)
                } else {
                    None
                }
            });

            if mode.is_none() {
                self.active_stroke = None;
            }

            if let (Some(erase), Some(pos)) = (mode, pointer_pos)
                && image_rect.contains(pos)
            {
                let stroke_continues = matches!(
                    self.active_stroke,
                    Some(state) if state.page_idx == page_idx && state.erase == erase
                );
                if !stroke_continues {
                    ms_log::trace_log!(
                        cat::TYPING,
                        "mask_stroke_begin page={} erase={} radius={}",
                        page_idx,
                        erase,
                        self.mask_brush.radius_px()
                    );
                }
                let (start_pos, already_counted) = match self.active_stroke {
                    Some(state) if state.page_idx == page_idx && state.erase == erase => {
                        (state.last_scene_pos, state.counted)
                    }
                    _ => (pos, false),
                };
                let mut counted = already_counted;
                let mask_brush = self.mask_brush.clone();
                let brush_radius = mask_brush.radius_px();
                let page_mask = self.ensure_mask_for_paint(view);
                if let Some(mask) = page_mask {
                    let dirty_rect =
                        stroke_bounds_mask_rect(mask, image_rect, start_pos, pos, brush_radius);
                    let was_changed = paint_mask_segment(
                        &mask_brush,
                        mask,
                        image_rect,
                        start_pos,
                        pos,
                        brush_radius,
                        erase,
                    );
                    if was_changed {
                        if let Some((x, y, w, h)) = dirty_rect {
                            mark_mask_dirty_rect(mask, x, y, w, h);
                        } else {
                            mark_mask_dirty_full(mask);
                        }
                        mask_changed = true;
                        counted = true;
                    }
                    self.active_stroke = Some(TypingMaskStrokeState {
                        page_idx,
                        erase,
                        last_scene_pos: pos,
                        counted,
                    });
                }
                if mask_changed {
                    self.changed_pages.insert(page_idx);
                    // One edit per gesture: only the first frame of a stroke that changes pixels.
                    if !already_counted {
                        self.note_edit();
                    }
                }
            }
        }

        if let Some(mask) = self.masks.get_mut(&page_idx) {
            sync_mask_overlay(ui.ctx(), page_idx, mask);
            draw_mask_overlay(ui, image_rect, mask);
        }

        if !self.fill_mode
            && let Some(pointer) = hover_pos
            && image_rect.contains(pointer)
        {
            let [mask_w, mask_h] = self.effective_mask_size_for_page(view);
            self.mask_brush
                .draw_circle_cursor_on_image(ui, image_rect, [mask_w, mask_h], pointer);
        }

        mask_changed
    }

    /// Clips `image` IN PLACE against this page's binary mask and returns whether it clipped (the
    /// clipped image replaces the layer's, EVEN when no pixel survived: a layer fully outside the
    /// mask shows empty). `false`, with `image` untouched, when the page has no mask with a painted
    /// pixel (a cleared mask clips nothing; `false` mirrors the `None` of
    /// [`Self::clip_overlay_rgba_if_needed`]) or the mesh is malformed.
    ///
    /// Exists for the LIVE per-frame path (a raster being dragged re-clips every frame it moves).
    /// The `&[u8]` variant costs three full W×H×4 buffers per call — an un-premultiply pass into a
    /// `Vec`, the clip's own `to_vec`, and a re-multiply pass back into a `ColorImage` — which on a
    /// full-page raster is tens of megabytes of copying per frame on the GUI thread. Masking out a
    /// pixel means alpha = 0, and a premultiplied `Color32` with alpha 0 is exactly
    /// `Color32::TRANSPARENT`, so the same result is reached by writing the pixels directly. That
    /// also drops the lossy unmultiply→multiply round trip the old path performed on every SURVIVING
    /// pixel.
    ///
    /// `deform_mesh_points_uv` maps the layer's own (u, v) onto page UV, exactly as in the `&[u8]`
    /// variant; `image` must be the UNCLIPPED source pixels.
    pub fn clip_overlay_color_image_in_place(
        &self,
        page_idx: usize,
        image: &mut egui::ColorImage,
        deform_mesh_cols: usize,
        deform_mesh_rows: usize,
        deform_mesh_points_uv: &[[f32; 2]],
    ) -> bool {
        let Some(mask) = self.masks.get(&page_idx) else {
            return false;
        };
        let [width, height] = image.size;
        if width == 0 || height == 0 || image.pixels.len() != width * height {
            return false;
        }
        if mask.data.is_empty() || mask.width == 0 || mask.height == 0 || !mask.has_active_pixels() {
            return false;
        }
        // The shared owner validates the grid shape once; its sampler maps the layer's own (tu, tv)
        // straight onto page UV (bilinear interpolation is linear, so sampling the UV control points
        // equals sampling page px and dividing by the page size, without the extra rounding).
        let Some(grid) = MeshGrid::new(deform_mesh_cols, deform_mesh_rows, deform_mesh_points_uv) else {
            return false;
        };

        for y in 0..height {
            let tv = (y as f32 + 0.5) / height as f32;
            for x in 0..width {
                let px_idx = y * width + x;
                // Already fully transparent: the mask cannot change it, and skipping avoids the
                // (dominant) mesh sample for the large empty margins a rendered layer usually has.
                if image.pixels[px_idx].a() == 0 {
                    continue;
                }
                let tu = (x as f32 + 0.5) / width as f32;
                let uv = grid.sample(tu, tv);
                if !sample_mask_active(mask, uv[0], uv[1]) {
                    // Premultiplied alpha: zero alpha zeroes the whole pixel.
                    image.pixels[px_idx] = Color32::TRANSPARENT;
                }
            }
        }
        true
    }

    /// Clips straight `overlay_rgba` (`overlay_size`) against this page's binary mask through the
    /// layer's mesh (`deform_mesh_points_uv`: the layer's own (u, v) onto page UV). `Some` with the
    /// clipped pixels — EVEN when none survived (a layer fully outside the mask shows empty, S-141);
    /// `None` when the page has no mask with a painted pixel, or the shapes do not match (the caller
    /// shows the layer unclipped).
    pub fn clip_overlay_rgba_if_needed(
        &self,
        page_idx: usize,
        overlay_size: [usize; 2],
        overlay_rgba: &[u8],
        deform_mesh_cols: usize,
        deform_mesh_rows: usize,
        deform_mesh_points_uv: &[[f32; 2]],
    ) -> Option<Vec<u8>> {
        let mask = self.masks.get(&page_idx)?;
        if overlay_size[0] == 0 || overlay_size[1] == 0 {
            return None;
        }
        if overlay_rgba.len() != overlay_size[0] * overlay_size[1] * 4 {
            return None;
        }
        // A page whose mask has no painted pixel clips nothing (a cleared mask is no mask).
        if mask.data.is_empty() || mask.width == 0 || mask.height == 0 || !mask.has_active_pixels() {
            return None;
        }
        // The shared owner validates the grid shape once; its sampler maps the layer's own (tu, tv)
        // straight onto page UV (bilinear interpolation is linear, so sampling the UV control points
        // equals sampling page px and dividing by the page size, without the extra rounding).
        let grid = MeshGrid::new(deform_mesh_cols, deform_mesh_rows, deform_mesh_points_uv)?;

        let mut out = overlay_rgba.to_vec();
        for y in 0..overlay_size[1] {
            let tv = (y as f32 + 0.5) / overlay_size[1] as f32;
            for x in 0..overlay_size[0] {
                let tu = (x as f32 + 0.5) / overlay_size[0] as f32;
                let px_idx = (y * overlay_size[0] + x) * 4;
                if out[px_idx + 3] == 0 {
                    continue;
                }
                let uv = grid.sample(tu, tv);
                if !sample_mask_active(mask, uv[0], uv[1]) {
                    out[px_idx + 3] = 0;
                }
            }
        }
        // Returned even when no pixel survived: a layer fully outside the mask shows EMPTY.
        Some(out)
    }

    /// Whether page `page_idx` has a mask with at least one painted pixel (O(1): the mask keeps a
    /// painted-pixel count). A page without one clips nothing: a mask-clipped layer shows unclipped
    /// there (a cleared mask is no mask).
    #[must_use]
    pub fn page_mask_active(&self, page_idx: usize) -> bool {
        self.masks.get(&page_idx).is_some_and(|mask| mask.width > 0 && mask.height > 0 && mask.has_active_pixels())
    }

    pub fn page_mask_size(&self, page_idx: usize) -> Option<[usize; 2]> {
        self.masks
            .get(&page_idx)
            .map(|mask| [mask.width, mask.height])
    }

    /// True iff the whole-chapter clip-mask eager loader has FINISHED for `project` — every
    /// `mask_page_*.png` under `text_images/` is decoded into `masks`, so `export_masks_snapshot`
    /// is COMPLETE.
    ///
    /// Whole-project export/save must gate on this: the loader (`ensure_loader_started`) reads the
    /// whole chapter in one worker, and until it drains `masks` is empty/partial, so a snapshot taken
    /// early silently drops the clip masks of every not-yet-loaded page (there is no per-page disk
    /// fallback at export time). Returns false before the loader starts and while it runs; becomes true
    /// once `poll_loader` receives the result — even an empty or errored load — so callers never hang.
    /// Cheap field reads, no I/O or locks.
    #[must_use]
    pub fn masks_loaded(&self, project: &ProjectData) -> bool {
        self.masks_loaded_for_dir(&project.project_dir)
    }

    /// Testable core of [`Self::masks_loaded`]: the loader is done for `project_dir` iff no load is in
    /// flight (`loading_rx` cleared) AND the last completed load was for this exact chapter directory.
    #[must_use]
    fn masks_loaded_for_dir(&self, project_dir: &Path) -> bool {
        self.loading_rx.is_none() && self.loaded_project_dir.as_deref() == Some(project_dir)
    }

    pub fn export_masks_snapshot(&self) -> HashMap<usize, TypingMaskExportPage> {
        self.masks
            .iter()
            .map(|(page_idx, mask)| {
                (
                    *page_idx,
                    TypingMaskExportPage {
                        width: mask.width,
                        height: mask.height,
                        data: mask.data.clone(),
                    },
                )
            })
            .collect()
    }

    /// The clip-mask snapshot of ONE page (`None` when the page has no mask): the per-page form of
    /// [`Self::export_masks_snapshot`] for the single-page flatten-to-file, which must not clone every
    /// page's mask. Same completeness contract: meaningful only once [`Self::masks_loaded`] holds.
    #[must_use]
    pub fn export_mask_snapshot_for_page(&self, page_idx: usize) -> Option<TypingMaskExportPage> {
        self.masks.get(&page_idx).map(|mask| TypingMaskExportPage {
            width: mask.width,
            height: mask.height,
            data: mask.data.clone(),
        })
    }

    fn ensure_mask_for_paint(&mut self, view: PageView) -> Option<&mut TypingPageMask> {
        let page_idx = view.page_idx;
        if self.masks.contains_key(&page_idx) {
            return self.masks.get_mut(&page_idx);
        }
        let [source_w, source_h] = view.page_size_px();
        self.masks.insert(
            page_idx,
            TypingPageMask::new(page_idx, source_w, source_h, vec![0u8; source_w * source_h]),
        );
        self.masks.get_mut(&page_idx)
    }

    fn clear_mask_page(&mut self, page_idx: usize) {
        let Some(mask) = self.masks.get_mut(&page_idx) else {
            return;
        };
        if !mask.has_active_pixels() {
            return;
        }
        ms_log::trace_log!(cat::TYPING, "mask_clear_page page={}", page_idx);
        mask.clear_pixels();
        mask.overlay.clear();
        self.changed_pages.insert(page_idx);
        self.note_edit();
    }

    /// Monotonic count of user mask edits (see the `edit_count` field): a caller compares it with a
    /// value it captured earlier to learn whether the mask was edited since.
    #[must_use]
    pub fn edit_count(&self) -> u64 {
        self.edit_count
    }

    /// Counts one user mask edit (one gesture / fill / clear).
    fn note_edit(&mut self) {
        self.edit_count = self.edit_count.wrapping_add(1);
    }

    fn request_save_all(&mut self) {
        if self.save_rx.is_some() {
            self.save_requested_while_busy = true;
            return;
        }
        let Some(text_images_dir) = self.loaded_text_images_dir.clone() else {
            return;
        };
        let pages = self
            .masks
            .iter()
            .map(|(page_idx, mask)| TypingMaskSavePage {
                page_idx: *page_idx,
                width: mask.width,
                height: mask.height,
                data: mask.data.clone(),
            })
            .collect::<Vec<_>>();
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        thread::spawn(move || {
            let result = save_masks_to_text_images_dir(&text_images_dir, &pages);
            // A closed channel means the tab was dropped (tab reset / app closing) while this ran;
            // a failure would then reach nobody, so it is logged here instead of being lost.
            if let Err(std::sync::mpsc::SendError(Err(err))) = tx.send(result) {
                ms_log::runtime_log::log_warn(format!("typing: mask save failed after its tab was dropped: {err}"));
            }
        });
        self.save_rx = Some(rx);
    }

    fn set_error(&mut self, ctx: &egui::Context, message: impl Into<String>) {
        let now_s = ctx.input(|i| i.time);
        self.status_error = Some((message.into(), now_s + MASK_STATUS_ERROR_SECONDS));
    }

    fn effective_mask_size_for_page(&self, view: PageView) -> [usize; 2] {
        if let Some(mask) = self.masks.get(&view.page_idx) {
            return [mask.width.max(1), mask.height.max(1)];
        }
        let [source_w, source_h] = view.page_size_px();
        [source_w.max(1), source_h.max(1)]
    }

    /// Applies this frame's shared brush actions (`brush.size` / `smaller` / `larger`) to the
    /// mask brush. The tab calls it once per frame while the mask panel is open (the router fires
    /// them only while the tab publishes `ms_tools::mask_brush::BRUSH_ACTIVE`). Returns whether
    /// the radius changed.
    pub fn apply_brush_input(&mut self, input: &ms_input::InputFrame) -> bool {
        self.mask_brush.apply_input(input)
    }

    fn start_fill_job(
        &mut self,
        ctx: &egui::Context,
        view: PageView,
        scene_pos: Pos2,
    ) -> Result<(), String> {
        let page_idx = view.page_idx;
        let Some(mask) = self.ensure_mask_for_paint(view) else {
            return Err(t!("typing.mask.prepare_page_error").to_string());
        };
        let Some((seed_xf, seed_yf)) =
            scene_to_mask_px(view.image_rect, mask.width, mask.height, scene_pos)
        else {
            return Err(t!("typing.mask.fill_point_outside_error").to_string());
        };
        let seed_x = seed_xf
            .round()
            .clamp(0.0, (mask.width.saturating_sub(1)) as f32) as usize;
        let seed_y = seed_yf
            .round()
            .clamp(0.0, (mask.height.saturating_sub(1)) as f32) as usize;
        let width = mask.width;
        let height = mask.height;
        let mask_data = mask.data.clone();
        let Some(overlays_model) = self.overlays_model.as_ref().cloned() else {
            return Err(t!("typing.mask.clean_overlay_unavailable_error").to_string());
        };
        let tolerance = self.fill_tolerance;

        ms_log::trace_log!(
            cat::TYPING,
            "mask_fill dispatch page={} seed=({},{}) tolerance={}",
            page_idx,
            seed_x,
            seed_y,
            tolerance
        );
        let job = FloodFillJob {
            page_idx,
            width,
            height,
            seed: [seed_x, seed_y],
            tolerance,
            mask_data,
        };
        let (tx, rx) = mpsc::channel::<Result<TypingMaskFillJobResult, String>>();
        thread::spawn(move || {
            let result =
                build_fill_source_from_cache_model(&overlays_model, page_idx, [width, height])
                    .and_then(|fill_source| flood_fill_mask_from_seed(job, fill_source));
            // A closed channel means the mask layer was dropped while the fill ran; the filled mask
            // only feeds that layer. Nobody is left to report to, so the send result is
            // deliberately ignored.
            let _ = tx.send(result);
        });
        self.fill_job_rx = Some(rx);
        ctx.request_repaint();
        Ok(())
    }
}

/// Marks every overlay tile for re-upload on the next draw.
fn mark_mask_dirty_full(mask: &mut TypingPageMask) {
    mask.overlay.mark_all_dirty();
}

/// Marks the overlay tiles touching the `w` x `h` box at `(x, y)` (mask px, clamped to the mask)
/// for re-upload on the next draw. An empty box marks nothing.
fn mark_mask_dirty_rect(mask: &mut TypingPageMask, x: usize, y: usize, w: usize, h: usize) {
    if mask.width == 0 || mask.height == 0 || w == 0 || h == 0 {
        return;
    }
    mask.overlay.mark_dirty(PxRect::new(x, y, w, h));
}

fn stroke_bounds_mask_rect(
    mask: &TypingPageMask,
    image_rect: Rect,
    scene_p0: Pos2,
    scene_p1: Pos2,
    radius_px: usize,
) -> Option<(usize, usize, usize, usize)> {
    let (x0, y0) = scene_to_mask_px(image_rect, mask.width, mask.height, scene_p0)?;
    let (x1, y1) = scene_to_mask_px(image_rect, mask.width, mask.height, scene_p1)?;
    let r = radius_px.max(1) as f32;
    let min_x = (x0.min(x1) - r).floor().max(0.0) as usize;
    let min_y = (y0.min(y1) - r).floor().max(0.0) as usize;
    let max_x = (x0.max(x1) + r)
        .ceil()
        .min(mask.width.saturating_sub(1) as f32) as usize;
    let max_y = (y0.max(y1) + r)
        .ceil()
        .min(mask.height.saturating_sub(1) as f32) as usize;
    let w = max_x.saturating_sub(min_x).saturating_add(1);
    let h = max_y.saturating_sub(min_y).saturating_add(1);
    Some((min_x, min_y, w, h))
}

/// Uploads the overlay tiles that need it (all of them on the first draw or after `clear`, else
/// the ones marked dirty), unbudgeted: a tile without a painted pixel answers `Empty` and holds
/// no texture. A grid error (an unaddressable mask size) is logged once by the owner
/// (`TiledImage::sync_with_logged`) and the overlay is not drawn until `clear` or a new size.
fn sync_mask_overlay(ctx: &egui::Context, page_idx: usize, mask: &mut TypingPageMask) {
    let color = Color32::from_rgba_unmultiplied(
        MASK_OVERLAY_RGBA[0],
        MASK_OVERLAY_RGBA[1],
        MASK_OVERLAY_RGBA[2],
        MASK_OVERLAY_RGBA[3],
    );
    let TypingPageMask { width, height, data, overlay, .. } = mask;
    let mut source = |_: &TileGrid, _: usize, rect: PxRect| mask_overlay_tile(data, *width, rect, color);
    // `None` (not shown) is the owner's to log and latch; the draw finds no resident tile.
    overlay.sync_with_logged(ctx, [*width, *height], &mut source, &mut UploadBudget::unlimited(), || {
        format!("typing: the mask overlay of page {page_idx}")
    });
}

/// The overlay content of the mask pixels `rect` (`data` row-major, `width` px per row):
/// `Empty` when no pixel is set, else an image with `color`'s channels where the mask is set and
/// transparency elsewhere, `Invalid` when `rect` reaches past `data`.
fn mask_overlay_tile(data: &[u8], width: usize, rect: PxRect, color: Color32) -> TileContent {
    let rows = (rect.y..rect.y + rect.height).map(|y| data.get(y * width + rect.x..y * width + rect.x + rect.width));
    let mut any_set = false;
    for row in rows.clone() {
        let Some(row) = row else {
            return TileContent::Invalid(format!("mask buffer of {} bytes is shorter than tile {rect:?} needs", data.len()));
        };
        any_set |= row.iter().any(|value| *value != 0);
    }
    if !any_set {
        return TileContent::Empty;
    }
    let mut rgba = vec![0u8; rect.width * rect.height * 4];
    // `color` is premultiplied and its channels are written as if straight alpha, then
    // premultiplied again below: the overlay's established look, kept as is.
    let texel = [color.r(), color.g(), color.b(), color.a()];
    for (row, dst_row) in rows.flatten().zip(rgba.chunks_exact_mut(rect.width * 4)) {
        for (value, dst) in row.iter().zip(dst_row.as_chunks_mut::<4>().0) {
            if *value != 0 {
                dst.copy_from_slice(&texel);
            }
        }
    }
    TileContent::Image(Arc::new(egui::ColorImage::from_rgba_unmultiplied([rect.width, rect.height], &rgba)))
}

/// Draws the resident overlay tiles stretched over `image_rect` (tiles outside the painter's clip
/// rect skipped) and records the frame for the eviction LRU.
fn draw_mask_overlay(ui: &mut egui::Ui, image_rect: Rect, mask: &mut TypingPageMask) {
    if mask.overlay.resident_bytes() == 0 {
        return;
    }
    mask.last_texture_used_frame = ui.ctx().cumulative_frame_nr();
    mask.overlay.paint_fitted_clipped(ui.painter(), image_rect, Color32::WHITE);
}

fn paint_mask_segment(
    brush: &MaskBrush,
    mask: &mut TypingPageMask,
    image_rect: Rect,
    scene_p0: Pos2,
    scene_p1: Pos2,
    radius_px: usize,
    erase: bool,
) -> bool {
    let Some((x0, y0)) = scene_to_mask_px(image_rect, mask.width, mask.height, scene_p0) else {
        return false;
    };
    let Some((x1, y1)) = scene_to_mask_px(image_rect, mask.width, mask.height, scene_p1) else {
        return false;
    };
    let Some((rx, ry, rw, rh)) =
        stroke_bounds_mask_rect(mask, image_rect, scene_p0, scene_p1, radius_px)
    else {
        return false;
    };
    let target = if erase { 0u8 } else { 255u8 };
    let mut has_change = false;
    let max_x = rx.saturating_add(rw).min(mask.width);
    let max_y = ry.saturating_add(rh).min(mask.height);
    for y in ry..max_y {
        let row = y * mask.width;
        for x in rx..max_x {
            if mask.data[row + x] != target {
                has_change = true;
                break;
            }
        }
        if has_change {
            break;
        }
    }
    if !has_change {
        return false;
    }
    let segment = LineSegmentPx {
        x0: x0.round() as i32,
        y0: y0.round() as i32,
        x1: x1.round() as i32,
        y1: y1.round() as i32,
    };
    // The brush paints within the stroke box up to the endpoint rounding: recount a box two pixels
    // wider before and after, so the painted count stays exact at the cost of the box, not the page.
    let (cx0, cy0) = (rx.saturating_sub(2), ry.saturating_sub(2));
    let (cx1, cy1) = (max_x.saturating_add(2), max_y.saturating_add(2));
    let before = mask.painted_in(cx0, cy0, cx1, cy1);
    brush.paint_binary_mask_segment(BinaryMaskMut { data: &mut mask.data, width: mask.width, height: mask.height }, segment, erase);
    let after = mask.painted_in(cx0, cy0, cx1, cy1);
    mask.painted = (mask.painted + after).saturating_sub(before);
    true
}

/// One mask flood-fill request, captured on the GUI thread and moved to the fill worker: the page's
/// mask snapshot (`mask_data`, `width` x `height`, one byte per pixel) and the fill seed in mask
/// pixels.
struct FloodFillJob {
    page_idx: usize,
    width: usize,
    height: usize,
    /// Seed pixel `[x, y]` in mask pixels.
    seed: [usize; 2],
    /// Maximum per-channel RGB distance from the seed colour that still joins the fill.
    tolerance: u8,
    mask_data: Vec<u8>,
}

/// Flood-fills `job.mask_data` with 255 from the seed over the 4-connected region of `source_rgba`
/// (straight RGBA, same `width` x `height`) whose RGB stays within `tolerance` of the seed colour.
/// Returns the filled mask with the dirty rect (`None` when nothing changed), or a localized error
/// for a zero-size page, a mask or source buffer of the wrong length, or a seed outside the mask.
fn flood_fill_mask_from_seed(
    job: FloodFillJob,
    source_rgba: Vec<u8>,
) -> Result<TypingMaskFillJobResult, String> {
    let FloodFillJob {
        page_idx,
        width,
        height,
        seed: [seed_x, seed_y],
        tolerance,
        mut mask_data,
    } = job;
    if width == 0 || height == 0 {
        return Err(t!("typing.mask.fill_zero_page_error").to_string());
    }
    let expected_mask = width.saturating_mul(height);
    if mask_data.len() != expected_mask {
        return Err(
            t!("typing.mask.fill_mask_size_mismatch_error").to_string(),
        );
    }
    let expected_rgba = expected_mask.saturating_mul(4);
    if source_rgba.len() != expected_rgba {
        return Err(t!("typing.mask.fill_cache_size_mismatch_error").to_string());
    }
    if seed_x >= width || seed_y >= height {
        return Err(t!("typing.mask.fill_point_out_of_bounds_error").to_string());
    }

    let seed_idx = seed_y.saturating_mul(width).saturating_add(seed_x);
    let target_off = seed_idx.saturating_mul(4);
    let target_rgb = [
        source_rgba[target_off],
        source_rgba[target_off + 1],
        source_rgba[target_off + 2],
    ];
    let tolerance = tolerance as i16;

    let mut visited = vec![0u8; expected_mask];
    let mut queue = std::collections::VecDeque::<usize>::new();
    queue.push_back(seed_idx);

    let mut changed = false;
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0usize;
    let mut max_y = 0usize;

    while let Some(idx) = queue.pop_front() {
        if idx >= expected_mask || visited[idx] != 0 {
            continue;
        }
        visited[idx] = 1;

        let off = idx.saturating_mul(4);
        let px_rgb = [source_rgba[off], source_rgba[off + 1], source_rgba[off + 2]];
        if !is_rgb_within_tolerance(px_rgb, target_rgb, tolerance) {
            continue;
        }

        if mask_data[idx] != 255 {
            mask_data[idx] = 255;
            changed = true;
            let x = idx % width;
            let y = idx / width;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }

        let x = idx % width;
        let y = idx / width;
        if x > 0 {
            queue.push_back(idx - 1);
        }
        if x + 1 < width {
            queue.push_back(idx + 1);
        }
        if y > 0 {
            queue.push_back(idx - width);
        }
        if y + 1 < height {
            queue.push_back(idx + width);
        }
    }

    let dirty_rect = if changed {
        Some((
            min_x,
            min_y,
            max_x.saturating_sub(min_x).saturating_add(1),
            max_y.saturating_sub(min_y).saturating_add(1),
        ))
    } else {
        None
    };

    Ok(TypingMaskFillJobResult {
        page_idx,
        width,
        height,
        data: mask_data,
        dirty_rect,
    })
}

fn build_fill_source_from_cache_model(
    model: &Arc<Mutex<CleanOverlaysModel>>,
    page_idx: usize,
    target_size: [usize; 2],
) -> Result<Vec<u8>, String> {
    let mut locked = model
        .lock()
        .map_err(|_| t!("typing.errors.clean_overlay_cache_unavailable").to_string())?;

    let Some(page_rgba) = locked.cached_page_rgba(page_idx) else {
        return Err(
            t!("typing.mask.page_not_ready_error").to_string(),
        );
    };

    let src_size = [page_rgba.width() as usize, page_rgba.height() as usize];
    let mut out = if src_size == target_size {
        page_rgba.as_raw().clone()
    } else {
        resize_rgba_nearest(page_rgba.as_raw(), src_size, target_size)
    };

    if let Some(overlay) = locked.get(page_idx) {
        let overlay_size = overlay.size;
        let overlay_rgba = color_image_to_rgba_unmultiplied(overlay);
        let overlay_composited = if overlay_size == target_size {
            overlay_rgba
        } else {
            resize_rgba_nearest(overlay_rgba.as_slice(), overlay_size, target_size)
        };
        blend_rgba_source_over(out.as_mut_slice(), overlay_composited.as_slice());
    }

    Ok(out)
}

fn is_rgb_within_tolerance(px: [u8; 3], target: [u8; 3], tolerance: i16) -> bool {
    (px[0] as i16 - target[0] as i16).abs() <= tolerance
        && (px[1] as i16 - target[1] as i16).abs() <= tolerance
        && (px[2] as i16 - target[2] as i16).abs() <= tolerance
}

fn color_image_to_rgba_unmultiplied(image: &egui::ColorImage) -> Vec<u8> {
    let mut raw = Vec::with_capacity(image.pixels.len().saturating_mul(4));
    for px in &image.pixels {
        let [r, g, b, a] = px.to_srgba_unmultiplied();
        raw.extend_from_slice(&[r, g, b, a]);
    }
    raw
}

fn resize_rgba_nearest(src_rgba: &[u8], src_size: [usize; 2], dst_size: [usize; 2]) -> Vec<u8> {
    let [src_w, src_h] = src_size;
    let [dst_w, dst_h] = dst_size;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return vec![0u8; dst_w.saturating_mul(dst_h).saturating_mul(4)];
    }
    if src_rgba.len() != src_w.saturating_mul(src_h).saturating_mul(4) {
        return vec![0u8; dst_w.saturating_mul(dst_h).saturating_mul(4)];
    }
    let mut out = vec![0u8; dst_w.saturating_mul(dst_h).saturating_mul(4)];
    for y in 0..dst_h {
        let sy = y.saturating_mul(src_h) / dst_h;
        for x in 0..dst_w {
            let sx = x.saturating_mul(src_w) / dst_w;
            let src_idx = (sy.saturating_mul(src_w).saturating_add(sx)).saturating_mul(4);
            let dst_idx = (y.saturating_mul(dst_w).saturating_add(x)).saturating_mul(4);
            out[dst_idx..dst_idx + 4].copy_from_slice(&src_rgba[src_idx..src_idx + 4]);
        }
    }
    out
}

fn blend_rgba_source_over(dst_rgba: &mut [u8], src_rgba: &[u8]) {
    if dst_rgba.len() != src_rgba.len() || !dst_rgba.len().is_multiple_of(4) {
        return;
    }
    for i in (0..dst_rgba.len()).step_by(4) {
        let sr = src_rgba[i] as f32 / 255.0;
        let sg = src_rgba[i + 1] as f32 / 255.0;
        let sb = src_rgba[i + 2] as f32 / 255.0;
        let sa = src_rgba[i + 3] as f32 / 255.0;
        if sa <= f32::EPSILON {
            continue;
        }

        let dr = dst_rgba[i] as f32 / 255.0;
        let dg = dst_rgba[i + 1] as f32 / 255.0;
        let db = dst_rgba[i + 2] as f32 / 255.0;
        let da = dst_rgba[i + 3] as f32 / 255.0;

        let out_a = sa + da * (1.0 - sa);
        let (out_r, out_g, out_b) = if out_a <= f32::EPSILON {
            (0.0, 0.0, 0.0)
        } else {
            (
                (sr * sa + dr * da * (1.0 - sa)) / out_a,
                (sg * sa + dg * da * (1.0 - sa)) / out_a,
                (sb * sa + db * da * (1.0 - sa)) / out_a,
            )
        };

        dst_rgba[i] = (out_r * 255.0).round().clamp(0.0, 255.0) as u8;
        dst_rgba[i + 1] = (out_g * 255.0).round().clamp(0.0, 255.0) as u8;
        dst_rgba[i + 2] = (out_b * 255.0).round().clamp(0.0, 255.0) as u8;
        dst_rgba[i + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

fn scene_to_mask_px(
    image_rect: Rect,
    mask_w: usize,
    mask_h: usize,
    scene: Pos2,
) -> Option<(f32, f32)> {
    if !image_rect.contains(scene) || mask_w == 0 || mask_h == 0 {
        return None;
    }
    let u = ((scene.x - image_rect.left()) / image_rect.width().max(f32::EPSILON)).clamp(0.0, 1.0);
    let v = ((scene.y - image_rect.top()) / image_rect.height().max(f32::EPSILON)).clamp(0.0, 1.0);
    Some((
        u * (mask_w.saturating_sub(1)) as f32,
        v * (mask_h.saturating_sub(1)) as f32,
    ))
}

fn sample_mask_active(mask: &TypingPageMask, u: f32, v: f32) -> bool {
    if mask.width == 0 || mask.height == 0 {
        return false;
    }
    let clamped_u = u.clamp(0.0, 1.0);
    let clamped_v = v.clamp(0.0, 1.0);
    let x = (clamped_u * (mask.width.saturating_sub(1)) as f32).round() as usize;
    let y = (clamped_v * (mask.height.saturating_sub(1)) as f32).round() as usize;
    mask.data
        .get(y.saturating_mul(mask.width).saturating_add(x))
        .is_some_and(|v| *v > 0)
}

fn load_masks_from_text_images_dir(
    text_images_dir: &Path,
) -> Result<Vec<TypingMaskLoadedPage>, String> {
    // Route mask enumeration/reads through the storage seam (web build lists its virtual store).
    let store = ms_storage::global::storage();
    let dir_str = text_images_dir.to_string_lossy();
    if !store.is_dir(dir_str.as_ref()) {
        return Ok(Vec::new());
    }
    let mut pages = Vec::<TypingMaskLoadedPage>::new();
    let entries = store
        .read_dir(dir_str.as_ref())
        .map_err(|err| tf!("typing.mask.read_dir_error", text_images_dir = text_images_dir.display(), err = err))?;
    for entry in entries {
        if entry.is_dir {
            continue;
        }
        // `entry.name` is the final path component, matching the old `path.file_name()`.
        let Some(page_idx) = parse_mask_page_idx(&entry.name) else {
            continue;
        };
        let path = text_images_dir.join(&entry.name);
        let path_str = path.to_string_lossy();
        let bytes = match store.read(path_str.as_ref()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        // A page mask is page-sized: decoded under the page limits; one over them is logged and
        // skipped like an undecodable one.
        let image = match ms_page_ops::page_decode::decode_page_image(&bytes) {
            Ok(v) => v.to_luma8(),
            Err(ms_page_ops::page_decode::PageDecodeError::TooLarge(size)) => {
                ms_log::runtime_log::log_warn(format!("[typing::mask] page mask {} refused by the page limits: {size}", path.display()));
                continue;
            }
            Err(ms_page_ops::page_decode::PageDecodeError::Io(_) | ms_page_ops::page_decode::PageDecodeError::Image(_)) => continue,
        };
        let (w, h) = image.dimensions();
        if w == 0 || h == 0 {
            continue;
        }
        let mut data = image.into_raw();
        for px in data.iter_mut() {
            *px = if *px >= 128 { 255 } else { 0 };
        }
        pages.push(TypingMaskLoadedPage {
            page_idx,
            width: w as usize,
            height: h as usize,
            data,
        });
    }
    pages.sort_by_key(|page| page.page_idx);
    Ok(pages)
}

fn save_masks_to_text_images_dir(
    text_images_dir: &Path,
    pages: &[TypingMaskSavePage],
) -> Result<(), String> {
    // Route directory creation and mask PNG writes through the storage seam.
    let store = ms_storage::global::storage();
    let dir_str = text_images_dir.to_string_lossy();
    store.create_dir_all(dir_str.as_ref()).map_err(|err| {
        tf!("typing.mask.create_dir_error", text_images_dir = text_images_dir.display(), err = err)
    })?;
    for page in pages {
        if page.width == 0 || page.height == 0 {
            continue;
        }
        let mut rgba = vec![0u8; page.width * page.height * 4];
        for (idx, &v) in page.data.iter().enumerate() {
            let base = idx * 4;
            rgba[base] = v;
            rgba[base + 1] = v;
            rgba[base + 2] = v;
            rgba[base + 3] = 255;
        }
        let out_path = text_images_dir.join(mask_file_name_for_page(page.page_idx));
        // Encode straight RGBA8 to a PNG buffer in memory (default `PngEncoder` params, identical
        // to `save_buffer` for a `.png` path) then persist through the storage seam.
        let mut buf = Vec::new();
        image::codecs::png::PngEncoder::new(&mut buf)
            .write_image(
                &rgba,
                page.width as u32,
                page.height as u32,
                image::ColorType::Rgba8.into(),
            )
            .map_err(|err| tf!("typing.mask.save_error", out_path = out_path.display(), err = err))?;
        store
            .write(out_path.to_string_lossy().as_ref(), &buf)
            .map_err(|err| tf!("typing.mask.save_error", out_path = out_path.display(), err = err))?;
    }
    Ok(())
}

fn parse_mask_page_idx(file_name: &str) -> Option<usize> {
    let stem = file_name
        .strip_prefix(MASK_FILE_PREFIX)?
        .strip_suffix(MASK_FILE_SUFFIX)?;
    stem.parse::<usize>().ok()
}

fn mask_file_name_for_page(page_idx: usize) -> String {
    format!("{MASK_FILE_PREFIX}{page_idx}{MASK_FILE_SUFFIX}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bits recorded from the mask clip's former private mesh sampler before the clip delegated to the
    /// shared owner (`MeshGrid::sample`); the points stand in the clip's UV space, the inputs are the
    /// owner's 2×2 characterization mesh.
    #[test]
    fn mask_clip_sampler_output_is_unchanged() {
        let points = [[10.5f32, 20.25f32], [300.75, 15.0], [5.0, 400.5], [310.0, 390.0]];
        let cases: [([f32; 2], [u32; 2]); 4] = [
            ([0.0, 0.0], [0x41280000, 0x41a20000]),
            ([0.333, 0.25], [0x42d6032b, 0x42e24120]),
            ([0.618_034, 0.381_966_1], [0x433f43fc, 0x43210233]),
            ([1.3, 0.7], [0x43999ccd, 0x438ac000]),
        ];
        for (tuv, want) in cases {
            let got = MeshGrid::new(2, 2, &points).expect("valid 2x2").sample(tuv[0], tuv[1]);
            assert_eq!([got[0].to_bits(), got[1].to_bits()], want, "{tuv:?}");
        }
    }

    /// The whole-chapter mask loader readiness gate (`masks_loaded_for_dir`) is the deterministic core
    /// used by the whole-project export/save gate. It must report NOT-ready before the loader starts,
    /// while a load is in flight, and for a different chapter, and READY only after the load for the
    /// current chapter has drained.
    #[test]
    fn masks_loaded_is_false_until_loader_finishes_for_the_chapter() {
        let mut layer = TypingMaskLayer::default();
        let dir = PathBuf::from("/chapter/a");

        // Fresh layer: no load attempted yet → not ready.
        assert!(!layer.masks_loaded_for_dir(&dir));

        // Load in flight for this chapter (rx still present) → not ready even if a dir is recorded.
        let (_tx, rx) = mpsc::channel::<TypingMaskLoadResponse>();
        layer.loading_rx = Some(rx);
        layer.loaded_project_dir = Some(dir.clone());
        assert!(!layer.masks_loaded_for_dir(&dir));

        // Load completed for this chapter (rx drained by `poll_loader`) → ready.
        layer.loading_rx = None;
        assert!(layer.masks_loaded_for_dir(&dir));

        // Completed, but the recorded chapter is a DIFFERENT one → not ready for `dir`.
        assert!(!layer.masks_loaded_for_dir(&PathBuf::from("/chapter/b")));
    }

    /// An input router over the studio's view set, the shared brush set and the Typing
    /// declarations — what the mask gestures resolve against in the app.
    fn mask_router() -> ms_input::InputRouter {
        let mut declarations = ms_input::Declarations::default();
        declarations.extend(ms_input::view::declarations());
        declarations.extend(ms_tools::mask_brush::declarations());
        declarations.extend(input::declarations());
        ms_input::InputRouter::new(ms_input::InputRegistry::new(declarations).expect("the typing declarations are valid"))
    }

    /// Runs one headless frame of the mask overlay over a 64x64 page at zoom 1 with `events`, the
    /// Typing tab active with the mask open (its contexts published), through `router`.
    fn mask_frame(ctx: &egui::Context, router: &mut ms_input::InputRouter, layer: &mut TypingMaskLayer, events: Vec<egui::Event>) {
        let view = PageView { page_idx: 0, image_rect: Rect::from_min_size(Pos2::ZERO, egui::vec2(64.0, 64.0)), zoom: 1.0 };
        let raw = egui::RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(200.0, 200.0))), events, ..egui::RawInput::default() };
        let env = ms_input::FrameEnv {
            active_tab: Some(ms_config::app_tab::AppTab::Typing),
            contexts: vec![input::MASK_EDIT, ms_tools::mask_brush::BRUSH_ACTIVE],
            modal_open: false,
        };
        let output = ctx.run_ui(raw, |ui| {
            let frame = router.begin_frame(ui.ctx(), &env);
            layer.draw_page_mask_overlay_and_handle_input(ui, view, frame);
        });
        // The mask tiles queue texture uploads no renderer applies here.
        output.drop_without_applying_deltas();
    }

    fn press(pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }
    }

    /// Review Medium-1: a mask edit counts ONCE per gesture (a multi-frame stroke is one edit, a
    /// second stroke another), and a page clear counts too — the single-image session reads this
    /// counter as unsaved work, since the mask is outside the autosave gate's writers.
    #[test]
    fn mask_edits_are_counted_once_per_gesture() {
        let ctx = egui::Context::default();
        let mut router = mask_router();
        let mut layer = TypingMaskLayer { panel_open: true, ..TypingMaskLayer::default() };
        mask_frame(&ctx, &mut router, &mut layer, vec![egui::Event::PointerMoved(Pos2::new(10.0, 10.0))]);
        assert_eq!(layer.edit_count(), 0, "hovering is not an edit");

        // Stroke 1: press, two drag frames, release.
        mask_frame(&ctx, &mut router, &mut layer, vec![press(Pos2::new(10.0, 10.0), true)]);
        mask_frame(&ctx, &mut router, &mut layer, vec![egui::Event::PointerMoved(Pos2::new(20.0, 10.0))]);
        mask_frame(&ctx, &mut router, &mut layer, vec![egui::Event::PointerMoved(Pos2::new(30.0, 10.0))]);
        mask_frame(&ctx, &mut router, &mut layer, vec![press(Pos2::new(30.0, 10.0), false)]);
        assert!(layer.masks.get(&0).is_some_and(TypingPageMask::has_active_pixels), "the stroke painted");
        assert_eq!(layer.edit_count(), 1, "a multi-frame stroke is one edit");

        // Stroke 2.
        mask_frame(&ctx, &mut router, &mut layer, vec![egui::Event::PointerMoved(Pos2::new(10.0, 40.0)), press(Pos2::new(10.0, 40.0), true)]);
        mask_frame(&ctx, &mut router, &mut layer, vec![egui::Event::PointerMoved(Pos2::new(30.0, 40.0))]);
        mask_frame(&ctx, &mut router, &mut layer, vec![press(Pos2::new(30.0, 40.0), false)]);
        assert_eq!(layer.edit_count(), 2, "a second gesture is a second edit");

        layer.clear_mask_page(0);
        assert_eq!(layer.edit_count(), 3, "clearing a painted page is an edit");
        layer.clear_mask_page(0);
        assert_eq!(layer.edit_count(), 3, "clearing an empty page changes nothing");
    }

    /// A stroke pressed with the erase modifier (default Shift, `typing.mask.erase_mode`) erases
    /// what a plain stroke painted; a right-button stroke erases too. The decision is the press's.
    #[test]
    fn a_stroke_pressed_with_the_erase_modifier_erases() {
        let ctx = egui::Context::default();
        let mut router = mask_router();
        let mut layer = TypingMaskLayer { panel_open: true, ..TypingMaskLayer::default() };
        let shift = |on: bool| egui::Event::ModifiersChanged(if on { egui::Modifiers::SHIFT } else { egui::Modifiers::NONE });
        // A first frame registers the mask widget: egui hit-tests against the previous frame's rects.
        mask_frame(&ctx, &mut router, &mut layer, vec![egui::Event::PointerMoved(Pos2::new(10.0, 10.0))]);
        mask_frame(&ctx, &mut router, &mut layer, vec![press(Pos2::new(10.0, 10.0), true)]);
        mask_frame(&ctx, &mut router, &mut layer, vec![egui::Event::PointerMoved(Pos2::new(30.0, 10.0))]);
        mask_frame(&ctx, &mut router, &mut layer, vec![press(Pos2::new(30.0, 10.0), false)]);
        assert!(layer.masks.get(&0).is_some_and(TypingPageMask::has_active_pixels), "the plain stroke painted");

        // The pointer events carry the held modifiers, as egui-winit sends them.
        let shift_press = |pos: Pos2, pressed: bool| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::SHIFT };
        mask_frame(&ctx, &mut router, &mut layer, vec![shift(true), egui::Event::PointerMoved(Pos2::new(10.0, 10.0))]);
        mask_frame(&ctx, &mut router, &mut layer, vec![shift_press(Pos2::new(10.0, 10.0), true)]);
        mask_frame(&ctx, &mut router, &mut layer, vec![egui::Event::PointerMoved(Pos2::new(30.0, 10.0))]);
        mask_frame(&ctx, &mut router, &mut layer, vec![shift_press(Pos2::new(30.0, 10.0), false), shift(false)]);
        assert!(!layer.masks.get(&0).is_some_and(TypingPageMask::has_active_pixels), "the Shift stroke erased it");

        mask_frame(&ctx, &mut router, &mut layer, vec![egui::Event::PointerMoved(Pos2::new(10.0, 40.0)), press(Pos2::new(10.0, 40.0), true)]);
        mask_frame(&ctx, &mut router, &mut layer, vec![press(Pos2::new(10.0, 40.0), false)]);
        assert!(layer.masks.get(&0).is_some_and(TypingPageMask::has_active_pixels), "a plain press paints a dot");
        let right = |pressed: bool| egui::Event::PointerButton { pos: Pos2::new(10.0, 40.0), button: egui::PointerButton::Secondary, pressed, modifiers: egui::Modifiers::NONE };
        mask_frame(&ctx, &mut router, &mut layer, vec![right(true)]);
        mask_frame(&ctx, &mut router, &mut layer, vec![right(false)]);
        assert!(!layer.masks.get(&0).is_some_and(TypingPageMask::has_active_pixels), "a right-button press erases the dot");
    }

    /// The O(1) painted count stays exactly the number of painted bytes through paint, a partial and a
    /// full erase, a clear, a load and a fill result.
    #[test]
    fn the_painted_count_tracks_paint_erase_clear_load_and_fill() {
        let exact = |mask: &TypingPageMask| assert_eq!(mask.painted, count_painted(&mask.data), "the count matches the bytes");
        let ctx = egui::Context::default();
        let mut router = mask_router();
        let mut layer = TypingMaskLayer { panel_open: true, ..TypingMaskLayer::default() };
        mask_frame(&ctx, &mut router, &mut layer, vec![egui::Event::PointerMoved(Pos2::new(10.0, 10.0))]);
        mask_frame(&ctx, &mut router, &mut layer, vec![press(Pos2::new(10.0, 10.0), true)]);
        mask_frame(&ctx, &mut router, &mut layer, vec![egui::Event::PointerMoved(Pos2::new(40.0, 20.0))]);
        mask_frame(&ctx, &mut router, &mut layer, vec![press(Pos2::new(40.0, 20.0), false)]);
        let mask = layer.masks.get(&0).expect("painted page");
        assert!(mask.painted > 0);
        exact(mask);
        // A partial erase (right button on one end of the stroke).
        let right = |pressed: bool| egui::Event::PointerButton { pos: Pos2::new(10.0, 10.0), button: egui::PointerButton::Secondary, pressed, modifiers: egui::Modifiers::NONE };
        mask_frame(&ctx, &mut router, &mut layer, vec![right(true)]);
        mask_frame(&ctx, &mut router, &mut layer, vec![right(false)]);
        let mask = layer.masks.get(&0).expect("painted page");
        exact(mask);
        assert!(mask.has_active_pixels(), "the rest of the stroke is still painted");
        layer.clear_mask_page(0);
        let mask = layer.masks.get_mut(&0).expect("page");
        assert!(!mask.has_active_pixels());
        exact(mask);
        mask.replace_data(vec![255; mask.data.len()]);
        exact(mask);
        let loaded = TypingPageMask::new(0, 4, 2, vec![0, 255, 0, 0, 7, 0, 0, 0]);
        assert_eq!(loaded.painted, 2, "a load counts once");
        assert!(TypingPageMask::new(0, 2, 2, vec![0; 4]).painted == 0);
    }

    /// A flood fill joins the 4-connected pixels within tolerance of the seed colour, stops at a
    /// pixel outside it, and reports the filled mask with its dirty rect.
    #[test]
    fn flood_fill_fills_the_tolerance_region_and_reports_the_dirty_rect() {
        // 4 x 1 page: two near-black pixels, a white wall, then near-black again (unreachable).
        let source_rgba = [[0, 0, 0, 255], [5, 5, 5, 255], [255, 255, 255, 255], [0, 0, 0, 255]].concat();
        let job = FloodFillJob { page_idx: 3, width: 4, height: 1, seed: [0, 0], tolerance: 10, mask_data: vec![0; 4] };
        let result = flood_fill_mask_from_seed(job, source_rgba).expect("a valid fill succeeds");
        assert_eq!(result.page_idx, 3);
        assert_eq!([result.width, result.height], [4, 1]);
        assert_eq!(result.data, vec![255, 255, 0, 0]);
        assert_eq!(result.dirty_rect, Some((0, 0, 2, 1)));
    }

    /// A seed outside the mask and a source buffer of the wrong length are rejected, not filled.
    #[test]
    fn flood_fill_rejects_an_out_of_bounds_seed_and_a_short_source() {
        let job = |seed| FloodFillJob { page_idx: 0, width: 2, height: 2, seed, tolerance: 0, mask_data: vec![0; 4] };
        assert!(flood_fill_mask_from_seed(job([2, 0]), vec![0; 16]).is_err(), "seed x == width is outside");
        assert!(flood_fill_mask_from_seed(job([0, 0]), vec![0; 12]).is_err(), "a short source buffer is rejected");
    }

    // ---- Overlay tiles: the GPU tiling contract (1024 px tiles, empty tiles without a texture,
    // dirty-rect re-upload in place, fitted draw culled by the clip rect, byte estimate and
    // eviction), observed through texture deltas and drawn shapes.

    /// 1500 x 1300 px: a 2 x 2 grid of 1024 px tiles (1024 / 476 wide, 1024 / 276 tall).
    const GRID_MASK_SIZE: [usize; 2] = [1500, 1300];

    /// A frame's output whose texture deltas are discarded on drop (no renderer applies them).
    struct OverlayFrame(egui::FullOutput);

    impl Drop for OverlayFrame {
        fn drop(&mut self) {
            self.0.textures_delta.clear();
        }
    }

    impl OverlayFrame {
        /// `(texture, delta size, whole-texture delta)` of every upload, font atlas excluded,
        /// sorted by texture id.
        fn uploads(&self) -> Vec<(egui::TextureId, [usize; 2], bool)> {
            let mut out: Vec<_> = self
                .0
                .textures_delta
                .set
                .iter()
                .filter(|(id, _)| **id != egui::TextureId::default())
                .flat_map(|(id, deltas)| deltas.iter().map(move |delta| (*id, delta.image.size(), delta.pos.is_none())))
                .collect();
            out.sort_by_key(|(id, _, _)| *id);
            out
        }

        /// The pixel at `[x, y]` of the single upload of `id`.
        fn uploaded_pixel(&self, id: egui::TextureId, [x, y]: [usize; 2]) -> Option<Color32> {
            let delta = self.0.textures_delta.set.get(&id)?.first()?;
            match &delta.image {
                egui::ImageData::Color(image) => image.pixels.get(y * image.size[0] + x).copied(),
            }
        }

        /// `(texture, screen rect)` of every textured shape drawn, sorted by texture id.
        fn drawn(&self) -> Vec<(egui::TextureId, Rect)> {
            let mut out: Vec<_> = self
                .0
                .shapes
                .iter()
                .map(|clipped| (clipped.shape.texture_id(), clipped.shape.visual_bounding_rect()))
                .filter(|(id, _)| *id != egui::TextureId::default())
                .collect();
            out.sort_by_key(|(id, _)| *id);
            out
        }
    }

    /// One headless frame drawing page 0's mask overlay into `image_rect` on a 4000 px screen (the
    /// mask panel open, no input events).
    fn overlay_frame(ctx: &egui::Context, layer: &mut TypingMaskLayer, image_rect: Rect) -> OverlayFrame {
        let mut router = mask_router();
        let view = PageView { page_idx: 0, image_rect, zoom: 1.0 };
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(4000.0, 4000.0))),
            ..egui::RawInput::default()
        };
        let env = ms_input::FrameEnv {
            active_tab: Some(ms_config::app_tab::AppTab::Typing),
            contexts: vec![input::MASK_EDIT, ms_tools::mask_brush::BRUSH_ACTIVE],
            modal_open: false,
        };
        OverlayFrame(ctx.run_ui(raw, |ui| {
            let frame = router.begin_frame(ui.ctx(), &env);
            layer.draw_page_mask_overlay_and_handle_input(ui, view, frame);
        }))
    }

    /// Sets `[x0, x1) x [y0, y1)` of `mask` to 255 (or 0) and marks it dirty, as a stroke does.
    fn set_mask_box(mask: &mut TypingPageMask, [x0, y0, x1, y1]: [usize; 4], on: bool) {
        for y in y0..y1 {
            mask.data[y * mask.width + x0..y * mask.width + x1].fill(if on { 255 } else { 0 });
        }
        mask.painted = count_painted(&mask.data);
        mark_mask_dirty_rect(mask, x0, y0, x1 - x0, y1 - y0);
    }

    /// A loaded `GRID_MASK_SIZE` mask with pixels in tile 0 and tile 3 only, on page 0 of an open
    /// mask layer.
    fn layer_with_grid_mask() -> TypingMaskLayer {
        let [width, height] = GRID_MASK_SIZE;
        let mut data = vec![0u8; width * height];
        for y in 10..20 {
            data[y * width + 10..y * width + 20].fill(255);
        }
        for y in 1100..1110 {
            data[y * width + 1100..y * width + 1110].fill(255);
        }
        let mut layer = TypingMaskLayer { panel_open: true, ..TypingMaskLayer::default() };
        layer.masks.insert(0, loaded_mask(width, height, data));
        layer
    }

    /// A tile index -> texture id table of page 0's resident overlay tiles, ascending by tile.
    fn resident_tiles(layer: &TypingMaskLayer) -> Vec<(usize, egui::TextureId)> {
        let Some(mask) = layer.masks.get(&0) else { return Vec::new() };
        let Some(texture) = mask.overlay.texture() else { return Vec::new() };
        texture.grid().tiles().filter_map(|(index, _)| texture.texture(index).map(|handle| (index, handle.id()))).collect()
    }

    /// A mask as the chapter loader builds it (every tile still to upload).
    fn loaded_mask(width: usize, height: usize, data: Vec<u8>) -> TypingPageMask {
        TypingPageMask::new(0, width, height, data)
    }

    /// A loaded mask uploads only its non-empty tiles, each as one whole texture of the tile's
    /// size holding the overlay colour where the mask is set and transparency elsewhere.
    #[test]
    fn overlay_uploads_only_non_empty_tiles_with_the_overlay_colour() {
        let ctx = egui::Context::default();
        let mut layer = layer_with_grid_mask();
        let output = overlay_frame(&ctx, &mut layer, Rect::from_min_size(Pos2::ZERO, egui::vec2(1500.0, 1300.0)));
        let tiles = resident_tiles(&layer);
        assert_eq!(tiles.iter().map(|(index, _)| *index).collect::<Vec<_>>(), vec![0, 3], "empty tiles 1 and 2 get no texture");
        let uploads = output.uploads();
        let mut expected = vec![(tiles[0].1, [1024, 1024], true), (tiles[1].1, [476, 276], true)];
        expected.sort_by_key(|(id, _, _)| *id);
        assert_eq!(uploads, expected);
        // The tile builder writes the PREMULTIPLIED overlay colour's channels into an rgba buffer
        // that `from_rgba_unmultiplied` premultiplies again; pinned as observed.
        let premultiplied = Color32::from_rgba_unmultiplied(245, 210, 60, 120);
        let overlay = Color32::from_rgba_unmultiplied(premultiplied.r(), premultiplied.g(), premultiplied.b(), premultiplied.a());
        assert_eq!(output.uploaded_pixel(tiles[0].1, [15, 15]), Some(overlay));
        assert_eq!(output.uploaded_pixel(tiles[0].1, [25, 15]), Some(Color32::TRANSPARENT));
        assert_eq!(output.uploaded_pixel(tiles[1].1, [1105 - 1024, 1105 - 1024]), Some(overlay));
        // Nothing changed: the next frame uploads nothing.
        let output = overlay_frame(&ctx, &mut layer, Rect::from_min_size(Pos2::ZERO, egui::vec2(1500.0, 1300.0)));
        assert!(output.uploads().is_empty(), "a clean mask re-uploads nothing");
    }

    /// A blank mask (created by the first stroke frame) uploads nothing.
    #[test]
    fn overlay_of_a_blank_mask_has_no_texture() {
        let ctx = egui::Context::default();
        let mut layer = TypingMaskLayer { panel_open: true, ..TypingMaskLayer::default() };
        layer.masks.insert(0, TypingPageMask::new(0, 1500, 1300, vec![0; 1500 * 1300]));
        let output = overlay_frame(&ctx, &mut layer, Rect::from_min_size(Pos2::ZERO, egui::vec2(1500.0, 1300.0)));
        assert!(output.uploads().is_empty());
        assert!(resident_tiles(&layer).is_empty());
        assert!(output.drawn().is_empty());
    }

    /// A dirty rect re-uploads only the tiles it touches, in place (same texture id, whole tile);
    /// a tile that became empty loses its texture; a newly painted tile gets one.
    #[test]
    fn overlay_dirty_rect_reuploads_touched_tiles_in_place() {
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(1500.0, 1300.0));
        let mut layer = layer_with_grid_mask();
        drop(overlay_frame(&ctx, &mut layer, rect));
        let before = resident_tiles(&layer);

        let mask = layer.masks.get_mut(&0).expect("page 0");
        set_mask_box(mask, [30, 30, 40, 40], true);
        let output = overlay_frame(&ctx, &mut layer, rect);
        assert_eq!(resident_tiles(&layer), before, "same textures");
        assert_eq!(output.uploads(), vec![(before[0].1, [1024, 1024], true)], "only tile 0, whole, in place");

        // Erase tile 3's pixels and paint tile 1 (x 1024.., y ..1024) in one dirty span.
        let mask = layer.masks.get_mut(&0).expect("page 0");
        set_mask_box(mask, [1100, 1100, 1110, 1110], false);
        set_mask_box(mask, [1200, 500, 1210, 510], true);
        let output = overlay_frame(&ctx, &mut layer, rect);
        let after = resident_tiles(&layer);
        assert_eq!(after.iter().map(|(index, _)| *index).collect::<Vec<_>>(), vec![0, 1]);
        assert_eq!(after[0], before[0], "tile 0 untouched");
        assert_eq!(output.uploads(), vec![(after[1].1, [476, 1024], true)], "only the new tile 1 uploads");
        assert!(output.0.textures_delta.free.contains(&before[1].1), "tile 3's texture is freed");
    }

    /// Every resident tile is drawn stretched over its share of the page rect (`x / width` of the
    /// rect), with no tint; empty tiles draw nothing.
    #[test]
    fn overlay_tiles_are_drawn_fitted_over_the_page_rect() {
        let ctx = egui::Context::default();
        let mut layer = layer_with_grid_mask();
        let image_rect = Rect::from_min_size(Pos2::new(13.5, 7.25), egui::vec2(750.0, 975.0));
        drop(overlay_frame(&ctx, &mut layer, image_rect));
        let output = overlay_frame(&ctx, &mut layer, image_rect);
        let tiles = resident_tiles(&layer);
        let screen = |x0: f32, y0: f32, x1: f32, y1: f32| {
            Rect::from_min_max(
                Pos2::new(13.5 + x0 / 1500.0 * 750.0, 7.25 + y0 / 1300.0 * 975.0),
                Pos2::new(13.5 + x1 / 1500.0 * 750.0, 7.25 + y1 / 1300.0 * 975.0),
            )
        };
        let mut expected = vec![(tiles[0].1, screen(0.0, 0.0, 1024.0, 1024.0)), (tiles[1].1, screen(1024.0, 1024.0, 1500.0, 1300.0))];
        // Texture ids follow upload order, which the draw order need not match.
        expected.sort_by_key(|(id, _)| *id);
        let drawn = output.drawn();
        assert_eq!(drawn.len(), expected.len(), "one shape per resident tile: {drawn:?}");
        for ((id, rect), (want_id, want)) in drawn.iter().zip(expected) {
            assert_eq!(*id, want_id);
            // ULP-level tolerance: the corner arithmetic may associate differently.
            assert!((rect.min - want.min).length() < 1e-3 && (rect.max - want.max).length() < 1e-3, "{rect:?} vs {want:?}");
        }
    }

    /// A mask taller than any GPU texture (the 760 x 18561 page of the crash) is uploaded as
    /// tiles no larger than the tile side.
    #[test]
    fn overlay_of_a_very_tall_mask_uploads_bounded_tiles() {
        let ctx = egui::Context::default();
        let (width, height) = (760, 18561);
        let mut data = vec![0u8; width * height];
        data[(height - 1) * width..].fill(255);
        let mut layer = TypingMaskLayer { panel_open: true, ..TypingMaskLayer::default() };
        layer.masks.insert(0, loaded_mask(width, height, data));
        let output = overlay_frame(&ctx, &mut layer, Rect::from_min_size(Pos2::ZERO, egui::vec2(76.0, 1856.1)));
        let tiles = resident_tiles(&layer);
        assert_eq!(tiles.iter().map(|(index, _)| *index).collect::<Vec<_>>(), vec![18], "19 rows of 1024 px: only the last is painted");
        assert_eq!(output.uploads(), vec![(tiles[0].1, [760, 129], true)]);
    }

    /// Tiles whose screen rect lies outside the painter's clip rect are not drawn (they stay
    /// resident).
    #[test]
    fn overlay_tiles_outside_the_clip_rect_are_not_drawn() {
        let ctx = egui::Context::default();
        let mut layer = layer_with_grid_mask();
        // Tile 0 covers 3500..4524 on a 4000 px screen; tile 3 starts at 4524, off screen.
        let image_rect = Rect::from_min_size(Pos2::new(3500.0, 3500.0), egui::vec2(1500.0, 1300.0));
        drop(overlay_frame(&ctx, &mut layer, image_rect));
        let output = overlay_frame(&ctx, &mut layer, image_rect);
        let tiles = resident_tiles(&layer);
        assert_eq!(tiles.len(), 2, "both non-empty tiles are resident");
        assert_eq!(output.drawn().iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![tiles[0].1], "only the on-screen tile is drawn");
    }

    /// The GPU snapshot estimates the resident tiles' RGBA bytes; eviction frees them, and the next
    /// draw rebuilds the same tiles.
    #[test]
    fn overlay_byte_estimate_and_eviction_cover_resident_tiles() {
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, egui::vec2(1500.0, 1300.0));
        let mut layer = layer_with_grid_mask();
        assert!(layer.gpu_memory_snapshot(&BTreeSet::new()).is_empty(), "nothing resident before the first draw");
        drop(overlay_frame(&ctx, &mut layer, rect));
        drop(overlay_frame(&ctx, &mut layer, rect));
        let snapshot = layer.gpu_memory_snapshot(&BTreeSet::new());
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].estimated_bytes, 1024 * 1024 * 4 + 476 * 276 * 4);
        assert_eq!(snapshot[0].last_used_frame, 1, "the second draw (frame 1) is the last use");

        let request = CacheEvictionRequest {
            profile: ms_memory::MemoryProfile::Medium,
            pressure: ms_memory::MemoryPressure::Critical,
            target_free_bytes: u64::MAX,
            pinned_pages: BTreeSet::new(),
        };
        let report = layer.evict_gpu_cache(&request);
        assert_eq!(report.estimated_freed_bytes, 1024 * 1024 * 4 + 476 * 276 * 4);
        assert!(resident_tiles(&layer).is_empty());
        assert!(layer.gpu_memory_snapshot(&BTreeSet::new()).is_empty());
        let output = overlay_frame(&ctx, &mut layer, rect);
        assert_eq!(resident_tiles(&layer).iter().map(|(index, _)| *index).collect::<Vec<_>>(), vec![0, 3], "rebuilt after eviction");
        assert_eq!(output.uploads().len(), 2);
    }
}
