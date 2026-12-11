/*
FILE HEADER (cleaning/tools/base.rs)
- Назначение: базовые кирпичики инструментов клининга (общий трейt инструмента, база кисти и база region-edit).
- Ключевые типы:
  - `CleaningTool`: контракт инструмента (UI, stroke-события, overlay-окна, курсор). Input
    contract (English): contexts (`input_contexts`), this frame's commands / axes / brush actions
    (`apply_input`), gestures from the tab's stroke driver (`stroke_*`, `on_page_press`), the
    tool's own surfaces' gestures from the `InputFrame` of `draw_overlay_ui`, hint texts
    (`set_input_labels`). No raw key / modifier / wheel read anywhere in this subtree.
    Per-page canvas marks of the active tool: `draw_page_marks` (paint only, inside the canvas draw);
    its scrollbar marks: `scrollbar_marks` (data only, `ToolScrollMark`; the tab maps them).
  - `StrokePoint`: page, screen position and the sampled `StrokeModes` of one stroke point.
  - `BrushToolBase`: переиспользуемая логика кисти (радиус через единственного владельца
    `ms_tools::MaskBrush` и общие `brush.*`, hardness, subpixel coverage/strict pixel режим —
    the stroke mask is painted by the shared `ms_tools::paint_soft_line_mask`,
    scratch-штрих, tiled preview с обновлением только dirty-тайлов, без full-size scratch texture;
    the preview is a `ms_widgets::tiled_image::TiledImage`, tile side capped at the backend's
    `max_texture_side`).
  - `RetiringPreview` / `release_retiring_preview` / `drop_retiring_preview_of_page` (English):
    a committed stroke's preview keeps standing in for its render-suppressed page until the canvas
    shows the committed pixels (`CanvasView::overlay_page_settled`) or the page changed
    (`overlay_page_generation`); shared by `BrushToolBase` and the stamp. The trait side is
    `overlay_suppressed_pages` / `release_settled_preview` (top of frame) / `draw_stroke_preview`.
  - `RegionEditToolBase`: каркас выделения региона, фоновой загрузки композита `base+overlay`,
    показа отдельного окна редактора (its own `ms_input` view: the shared `view.*` zoom aims at it,
    `apply_editor_window_zoom`) и вставки результата обратно в overlay.
  - `RegionMaskInpaintToolBase`: база для mask-inpaint инструментов поверх region-edit:
    маска удаления (жёлтый полупрозрачный overlay), кисть `ms_tools::MaskBrush`,
    кнопки `Сгенерировать маску/Обработать/Переделать/Вернуть/Отмена/Применить`, run-пайплайн для наследника и optional
    custom-UI callback внутри окна редактора (для инструмент-специфичных параметров). Для отдельных
    инструментов есть расширенный режим второй маски (например, маска области примера).
    Вызов `run(image, mask[, sample_mask])` выполняется в фоне (worker-thread), результат поллится в UI.
    Cancel (English): a run is a `RegionInpaintJob` (the worker's answer channel); «Отменить
    обработку» and closing the editor drop it, which detaches the worker: its answer is discarded
    on arrival (the run itself is not interruptible). No run on this base downloads a model; an
    AI tool that needs one is an `ai_editor` engine (`engines/run_job.rs` owns that cancel).
    The «Сгенерировать маску» button, its source catalog and its worker live in the shared
    `mask_generation` module, NOT here: this base owns only the
    `MaskGenerationState` it hands that module and the mask layer the answer is written into.
    The region-editing host (`region_edit_v2/host.rs`) drives the same module, so a change to a source, to a
    requirement rule or to the detection call belongs there and reaches both hosts at once.
  - `RegionEditorSession`: состояние открытого окна region editor (target rect в overlay px,
    изображение, его тайлы (`tiled_layer::TiledLayer`: выделение бывает высотой в страницу),
    статус, zoom-drag). Маски редактора — `TintedMaskLayer`; мазок помечает dirty только свои тайлы.
- Потоки:
  - Отдельный loader-thread (`spawn_region_loader_thread`) декодирует region image, чтобы не блокировать GUI;
    поток сначала проверяет общий page-кеш в `CleanOverlaysModel`, затем (при miss) декодирует страницу
    и сохраняет её в модель; дополнительно держит локальный кеш последней декодированной страницы.
- Ключевые функции:
  - `draw_overlay_ui_custom` у `RegionEditToolBase` рендерит окно редактора, показывает промежуточное
    окно загрузки сразу после выделения и применяет патч; после перехода `loading -> editor` окно
    один раз доцентрируется под новый размер (без повторного центрирования на zoom). Содержимое окна
    (включая собственный footer-контроллер кнопок) целиком рисует инструмент.
  - `RegionOverlayFrame` (English): the one per-frame bundle (ctx, canvas, project, input, window
    title) every `draw_overlay_ui*` entry point of both bases takes; a window body returns a
    `RegionEditorWindowOutcome` (close / apply). The mask editor body gets its split-off fields
    as one `MaskEditorWindowCx` (with `MaskEditorCaps`).
  - `draw_region_editor_zoom_controls` и `draw_region_editor_scroll_area` дают общий zoom/scroll UI
    для изображения в окне region editor.
  - `draw_region_editor_collapsible_section` даёт единый helper для инструмент-специфичных
    сворачиваемых секций интерфейса внутри окна region editor.
  - `draw_overlay_ui_custom_with_sample_mask` у `RegionMaskInpaintToolBase` включает второй слой маски
    и передаёт его в run-closure (для инструментов, которым нужна отдельная область примера).
  - `apply_editor_window_zoom`: the shared `view.*` zoom commands / axis / drag claim aimed at an
    open editor window (published as a view surface by `draw_overlay_ui_custom`).
  - `input_contexts` у `RegionEditToolBase`: `EDITOR_WINDOW` while the window is open, otherwise
    `REGION_SELECT` (+ `REGION_ARMED` while a diversion is armed); the mask base adds
    `BRUSH_ACTIVE` for the window's brush.
  - `set_selection_diverted` / `take_diverted_selection` у `RegionEditToolBase` — SELECTION
    DIVERSION. While a tool has diversion armed, a finished drag is parked for that tool
    (`route_finished_selection`) instead of becoming a pending load: no loader job, no loading
    window, no editor, no `load_error`. The size limits and the rubber band are untouched and the
    parked `DivertedSelection` carries the loader's own `source_rect` (LAYOUT px) together with
    the layout `source_size` it is expressed against, so nothing is lost (a decoded page of
    another size is reached through `layout_rect_to_decoded_rect`); the one thing diversion DOES
    change about the drag is that a plain drag starts it too, not only the selection-mode drag
    (`REGION_ARMED` in `input_contexts`, `draw_ui_hint`). Turning
    diversion off — and `cancel_selection` — DROP an unclaimed rect, so a tool must keep the flag
    in step with the reason it armed it on every frame. Default is off: a tool that never diverts
    is unaffected.
  - `take_selection_refusal` у `RegionEditToolBase` — one-shot drain of the reason a finished drag
    produced NO selection (empty rect, page without a laid-out rect, a violated size limit). The
    same reason stays in `load_error` for `draw_ui_hint`; this copy exists so a tool that draws the
    user's attention onto another surface can repeat it there instead of refusing in silence.
  - `abort_selection_drag` у `RegionEditToolBase` — drops ONLY the drag in flight (the finger
    long-press selection was cancelled: a second finger, a mouse press, focus loss); unlike
    `cancel_selection` (Esc) it leaves a pending load, an open editor and a parked diverted rect
    alone. `CleaningTool::stroke_cancel` is the trait side: a finger selection is the touch
    alternative of `cleaning.region.select_rect`, driven through the ordinary `stroke_begin` /
    `stroke_update` / `stroke_end`, and a cancelled claim calls `stroke_cancel`.
  - `draw_cursor_tinted` у `RegionEditToolBase` paints the crosshair and the rubber band with a
    caller-chosen INNER stroke colour (the black outer stroke is kept for legibility);
    `draw_cursor` is that with white. A tool tints the cursor when a drag is about to do
    something other than open the region editor.
  - `build_composited_region_image` режет базовую страницу и композитит overlay.
- Shared `pub(super)` free functions (English, per CLAUDE.md §3). The whole `tools` subtree reuses
  them and a copy of any of them in a tool is a defect:
  - coordinates: `capture_overlay_chunk`, `extract_overlay_chunk`, `overlay_rect_to_scene_rect`,
    `layout_rect_to_decoded_rect` (the one layout -> decoded-page rect ratio),
    `scene_pointer_to_image_px`, `scene_pos_to_source_xy`, and the fractional point pair
    `scene_pos_to_overlay_pos` / `overlay_pos_to_scene_pos`, which are exact inverses of each other;
  - colour: `overlay_pixel_for_final_color`, which solves the DENSE clean-overlay pixel reproducing
    a desired final colour over the original page at an alpha of at least the dab coverage. It is
    re-exported here from `ms_tools::overlay_pixel`, which is where the maths itself lives so
    that the host-neutral patch core's store step can reach it too.
  `scene_pos_to_source_xy` is the rounding, non-`Option` variant that takes an explicit page rect
  and source size instead of resolving them from the canvas.
- Contracts (English):
  - `CleaningTool` extension hooks, all additive and defaulted: `set_session_capabilities`
    (pushed every frame BEFORE `canvas.draw`, because the dock bodies that hide a feature run
    inside it), `set_panel_rects` (pushed after `canvas.draw`, before `draw_overlay_ui`, so a tool
    can cut the dock panels out of its viewport), and two visibility/body PAIRS —
    `wants_main_panel` / `draw_main_panel` («Редактор области») and `wants_library_panel` /
    `draw_library_panel` («Библиотека знаков»). They are separate pairs because the tabs carry
    different captions and a tool may want either, both or neither; a second tab is never squeezed
    into the first pair. Both bodies run inside `CanvasView::draw` and may mutate only the tool (a
    button raises a flag consumed by the next `draw_overlay_ui`, the `CleaningDockOut` rule at tool
    scope). Each `wants_*` answer is the tool's OWN single source of truth, re-asked every frame;
    the tab never caches it.
  - Selection gesture: `cleaning.region.select_rect`, with ONE exception — while a tool has armed a
    diversion the base publishes `cleaning.region.armed` and a plain drag
    (`cleaning.region.select_rect_armed`) selects too (arming is the explicit intent the selection
    mode otherwise stands for, and a plain drag is inert on a region tool, so nothing is taken from
    another gesture). `input_contexts` and `selection_hint` must move together: the hint names the
    gesture accepted IN THAT STATE, from the current bindings. While a window is open the base
    publishes `cleaning.editor_window`: no canvas selection, no Esc cancel (Esc never wipes a
    painted mask), the clean-overlay undo off — which is why an on-canvas tool must never publish
    it. A finger selects without the selection mode (user decision); painting tools have no touch
    alternative, so a long-press drag pans and never paints.
  - A finished drag that produces NO rectangle is REFUSED WITH A REASON, never dropped (`load_error`
    for `draw_ui_hint`, `take_selection_refusal` for a diverting tool); so is a selection the size
    limits refuse. Those limits (`min_selection_px`, `max_selection_area_px2`,
    `max_selection_aspect`, enforced by `check_selection_limits`) have NO setter: `new` leaves them
    unset and only the in-module tests assign them; a tool that needs one must add a setter.
  - No size contract is guaranteed by this base: `snap_selection_end` clamps to the page edge AFTER
    snapping to the multiple, and `build_composited_region_image` re-derives the crop by ratio from
    the DECODED page, whose size may differ from the overlay's. A consumer with a hard size contract
    re-validates the loaded region on its run path (`region_edit_v2::host::hand_region_to_engine`
    and every engine's `start`).
  - The region LOADER is shared, never copied: `spawn_region_loader_thread` + `RegionLoadRequest` /
    `RegionLoadResult` are `pub(super)`; an owner MUST send `None` and join the handle on drop, or
    the thread and its decoded page outlive the tool.
  - An open editor window is a VIEW of its own: it publishes a `ViewSurface` (its window layer as
    capture layer), so the shared `view.*` zoom keys, Ctrl+wheel and the zoom drag aim at it while
    the pointer is over it (`apply_editor_window_zoom`: the canvas' laws per axis sample source,
    `ms_canvas::input::zoom_axis_factor`, the shared `ZoomDrag`); the canvas keeps its zoom
    elsewhere. The window's brush takes the shared `brush.*` actions once per frame
    (`RegionMaskInpaintToolBase::apply_input`).
  - Stroke-preview retirement (`STATE.md` S-096): a preview replacing a page's overlay is released
    only at the TOP of a frame, before the tab takes the suppression set, never at the commit
    (otherwise one frame paints neither the overlay nor the preview, then stale tiles). A new stroke
    on the same page replaces it (`drop_retiring_preview_of_page`: two previews would composite the
    stroke twice); `deactivate` drops it. Committed overlay bytes never depend on it. Known limit:
    when a Zamazka segment leaves its scratch rect the stroke paints straight into the overlay,
    which releases the preview over tiles not uploaded yet, so the blink can remain on that path.
*/
use ms_canvas::{CanvasView, OverlayRectPx};
use ms_models::SessionCapabilities;
use ms_models::clean_overlays_model::CleanOverlaysModel;
use ms_project::ProjectData;
use super::mask_generation::{
    self, MaskGenerationJob, MaskGenerationParams, MaskGenerationPoll, MaskGenerationState,
};
use crate::input::{self, CleaningLabels, StrokeModes};
use ms_input::{ActionId, ContextId, HitPhase, InputFrame, ViewId, ViewSurface, view};
use ms_tools::{BrushPainter, MaskBrush, SoftDabSampling, SoftDabTip, brush_segment_footprint, paint_soft_line_mask};
use ms_widgets::tiled_image::{EDIT_TILE_SIDE, PxRect, TiledImage, UploadBudget};
use super::tiled_layer::{TiledLayer, TintedMaskLayer};
use ms_widgets::{AiRequirement, WheelSlider};
use eframe::egui;
use egui::{Color32, Pos2, Rect, TextureOptions};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use ms_thread::{self as thread, JoinHandle};

const CLEANING_PREVIEW_TEXTURE_OPTIONS: TextureOptions = TextureOptions::LINEAR;
const REGION_EDITOR_TEXTURE_OPTIONS: TextureOptions = TextureOptions::LINEAR;
const REGION_EDITOR_MIN_ZOOM: f32 = 0.1;
const REGION_EDITOR_MAX_ZOOM: f32 = 8.0;
const REGION_EDITOR_ZOOM_STEP: f32 = 1.1;
const REGION_EDITOR_WINDOW_UI_PAD_X: f32 = 24.0;
const REGION_EDITOR_WINDOW_UI_PAD_Y: f32 = 84.0;
const REGION_EDITOR_WINDOW_MIN_W: f32 = 180.0;
const REGION_EDITOR_WINDOW_MIN_H: f32 = 120.0;
const REGION_EDITOR_WINDOW_MAX_W: f32 = 1800.0;
const REGION_EDITOR_WINDOW_MAX_H: f32 = 1400.0;
const REGION_EDITOR_WINDOW_VIEWPORT_CAP_FRAC: f32 = 0.90;
const REGION_EDITOR_LOADING_WINDOW_W: f32 = 340.0;
const REGION_EDITOR_LOADING_WINDOW_H: f32 = 120.0;

/// One point of a canvas stroke: the page under it, its screen position and the stroke modes the
/// claimed gesture sampled (`crate::input::StrokeModes`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StrokePoint {
    pub page_idx: usize,
    pub scene_pos: egui::Pos2,
    pub modes: StrokeModes,
}

/// One mark a cleaning tool asks for on the canvas's vertical scrollbar: a point inside a page.
/// The tool owns the content, the canvas the geometry: the tab maps `(page_idx, v)` to content
/// space through `CanvasScrollbarContext::content_y` and paints a thin stripe.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToolScrollMark {
    /// Canvas page index (`Page::idx`).
    pub page_idx: usize,
    /// Vertical position inside the page as a fraction of its height, `0.0..=1.0`.
    pub v: f32,
    /// Stripe colour (a `ms_theme::canvas` token).
    pub colour: egui::Color32,
}

#[derive(Debug, Clone, Copy)]
pub struct CleaningCursorOccluder {
    pub page_idx: usize,
    pub center_scene_pos: Pos2,
    pub radius_scene: f32,
}

/// One cleaning-tab tool, held as `Box<dyn CleaningTool>` by `CleaningTabState`.
///
/// `Send` is a supertrait because the whole studio root (`StudioApp`, which owns the cleaning tab)
/// is moved to a worker thread for its blocking teardown (`src/studio/shutdown.rs` asserts it); a tool
/// must therefore keep only `Send` state (channels, `Arc<Mutex<_>>`, join handles), never `Rc`.
///
/// Input (`crate::input`): a tool never reads a key, a modifier or the wheel. It publishes its
/// contexts ([`CleaningTool::input_contexts`], read before the router's frame), takes this frame's
/// commands, axes and brush actions in [`CleaningTool::apply_input`], receives its canvas gestures
/// from the tab's stroke driver (`crate::canvas_input`: `stroke_begin` / `stroke_update` /
/// `stroke_end` / `stroke_cancel`, `on_page_press`), and reads its own surfaces' targeted gestures
/// (the region frame, the legacy editor window) from the `InputFrame` handed to
/// [`CleaningTool::draw_overlay_ui`].
pub trait CleaningTool: Send {
    fn title(&self) -> &'static str;

    /// The local AI runtime the tool needs to be usable, or `None` when it needs none (the
    /// default). The ONE answer the tab gates on: the tool button is an `AiButton` with this
    /// requirement (badge per requirement), and `ensure_active_tool_available` leaves a tool
    /// whose requirement is unmet (strict `AiCaps`), so the two cannot disagree. Must stay
    /// cheap: read every frame.
    fn ai_requirement(&self) -> Option<AiRequirement> {
        None
    }

    fn activate(&mut self, _canvas: &mut CanvasView) {}

    fn deactivate(&mut self, _canvas: &mut CanvasView) {}

    fn draw_ui(&mut self, _ui: &mut egui::Ui) {}

    /// The input contexts this tool publishes in its current state (`crate::input`: its tool
    /// context, the region / frame / editor-window states, `ms_tools::mask_brush::BRUSH_ACTIVE`
    /// while a brush of it takes the shared size actions). Read every frame BEFORE the router's
    /// `begin_frame`, so a state change applies from the next frame. Default: none.
    fn input_contexts(&self) -> Vec<ContextId> {
        Vec::new()
    }

    /// Applies this frame's commands, axes and brush actions (`InputFrame::fired` / `axis` /
    /// `MaskBrush::apply_input`). Called once per frame by the tab BEFORE `canvas.draw`; returns
    /// whether something visible changed (the tab repaints). Gestures do not arrive here.
    fn apply_input(&mut self, _input: &InputFrame) -> bool {
        false
    }

    /// The binding texts this tool's hints are built from. Pushed by the tab to the active tool
    /// every frame before `canvas.draw` (the dock bodies run inside it); a cheap `Arc` clone that
    /// changes only when the registry or the UI language does. Default: ignored.
    fn set_input_labels(&mut self, _labels: &Arc<CleaningLabels>) {}

    /// A press action (`crate::input::PRESS_ACTIONS`: pick colour, set the stamp point) at
    /// `point`. Returns whether the tool used it (the tab repaints).
    fn on_page_press(&mut self, _canvas: &mut CanvasView, _project: &ProjectData, _action: ActionId, _point: StrokePoint) -> bool {
        false
    }

    fn stroke_begin(&mut self, _canvas: &mut CanvasView, _point: StrokePoint) {}

    fn stroke_update(&mut self, _canvas: &mut CanvasView, _from: StrokePoint, _to: StrokePoint) {}

    fn stroke_end(&mut self, _canvas: &mut CanvasView) {}

    /// Ends the running stroke WITHOUT its normal completion (the claim was cancelled: a focus
    /// loss, a second finger). Default: the normal end, which commits what was drawn; a selection
    /// tool drops only the drag in flight instead.
    fn stroke_cancel(&mut self, canvas: &mut CanvasView) {
        self.stroke_end(canvas);
    }

    /// The pages whose clean overlay this tool's stroke preview fully replaces this frame (the
    /// preview holds base pixels + stroke, `draw_stroke_preview` paints it): the canvas uploads
    /// them but does not paint them (`CanvasView::set_overlay_render_suppressed_pages`). Asked by
    /// the tab at the top of every frame, after `release_settled_preview`. Default: none.
    fn overlay_suppressed_pages(&self) -> Vec<usize> {
        Vec::new()
    }

    /// Top of every frame, before `overlay_suppressed_pages`: releases the preview of a committed
    /// stroke that is still standing in for its page's overlay once the canvas shows the
    /// committed pixels (see [`RetiringPreview`]). Returns whether a preview is still retiring;
    /// the tab then keeps repainting, so the release is never stuck waiting for an input event.
    /// Default: no previews, `false`.
    fn release_settled_preview(&mut self, _canvas: &CanvasView) -> bool {
        false
    }

    /// Paints the stroke previews (the live scratch and a retiring one) for every page they
    /// belong to. Called every frame after `draw_overlay_ui` and before the cursor, wherever the
    /// pointer is: a suppressed page shows nothing but this preview. Default: nothing.
    fn draw_stroke_preview(&mut self, _ui: &mut egui::Ui, _canvas: &CanvasView) {}

    /// Paints the tool's own marks (boxes, outlines) on one drawn page. Runs inside
    /// `CanvasView::draw`, once per drawn page, after the page's mask pass
    /// (`CanvasHooks::draw_canvas_overlay_on_page`); `image_rect` is the page's on-screen rect.
    /// Reached only for the ACTIVE tool. It may only paint and mutate the tool's own paint
    /// caches: the canvas is mid-draw, so it must not touch the canvas or any shared model.
    /// Default: nothing.
    fn draw_page_marks(&mut self, _ui: &mut egui::Ui, _page_idx: usize, _image_rect: egui::Rect) {}

    /// The marks the tool wants on the canvas's vertical scrollbar this frame. Asked every frame
    /// the bar exists (inside `CanvasView::draw`, `CanvasHooks::canvas_scrollbar_marks`), and only
    /// of the ACTIVE tool: keep it cheap and side-effect free. Default: none.
    fn scrollbar_marks(&self) -> Vec<ToolScrollMark> {
        Vec::new()
    }

    /// Whether the tool owns a canvas gesture in its IDLE state, i.e. publishes exactly one
    /// canvas-owner context (`crate::input` exclusive group) from `input_contexts`. `false`
    /// only for a tool that takes no canvas gesture until the user starts something in its
    /// panel (the «Водяные знаки» library: it selects only during a pick session). Static per
    /// tool; read only by the registration test that guards the owner group, hence test-only.
    /// Default `true`.
    #[cfg(test)]
    fn takes_canvas_gesture_when_idle(&self) -> bool {
        true
    }

    /// The tool's veto on a stroke whose gesture already matched (a state the binding cannot
    /// express: no stamp source yet, an eyedropper owning the click). Asked once, at the stroke's
    /// first point on a page.
    fn wants_primary_stroke(&self, _point: StrokePoint) -> bool {
        true
    }

    fn set_ai_backend_available(&mut self, _available: bool) {}

    fn set_ai_backend_torch_available(&mut self, _available: bool) {}

    /// What the open session offers (`SessionCapabilities`; a single-image session offers no
    /// chapter- or title-level feature, whose data would live in the throwaway scratch chapter).
    ///
    /// Pushed by the tab to the active tool every frame BEFORE `canvas.draw`, because `draw_ui`
    /// and the other dock bodies run inside that call and must already hide what the session does
    /// not offer. A tool with no such feature ignores it.
    fn set_session_capabilities(&mut self, _caps: SessionCapabilities) {}

    /// Rects of the dock panels drawn over the canvas THIS frame, in screen points.
    ///
    /// Pushed by the tab after `canvas.draw` returns and before `draw_overlay_ui`, so a tool
    /// that places something on the canvas can cut the panels out of the viewport and never
    /// hide behind one. Tools that place nothing ignore it.
    fn set_panel_rects(&mut self, _rects: &[egui::Rect]) {}

    /// Whether this tool wants the main «Редактор области» dock panel shown.
    ///
    /// The tab declares that tab every frame and drives its visibility from this answer, so a
    /// tool that returns `false` costs nothing but the declaration.
    fn wants_main_panel(&self) -> bool {
        false
    }

    /// Body of the main «Редактор области» dock panel.
    ///
    /// Same rules as `draw_ui`: it runs inside `CanvasView::draw` and may mutate only the
    /// tool itself. It must NOT touch the canvas — a button here raises a flag that the tool
    /// consumes at the top of its next `draw_overlay_ui`.
    fn draw_main_panel(&mut self, _ui: &mut egui::Ui) {}

    /// Section pinned at the TOP of the «Редактор области» dock panel, above the scrolled
    /// `draw_main_panel` body (a progress bar). Default: nothing, which takes no height —
    /// the dock allocates nothing, not even an item spacing, for an empty pinned section.
    ///
    /// Same rules as `draw_main_panel`.
    fn draw_main_panel_top(&mut self, _ui: &mut egui::Ui) {}

    /// Section pinned at the BOTTOM of the «Редактор области» dock panel, under the scrolled
    /// `draw_main_panel` body (the run actions). Default: nothing, which takes no height
    /// (the same rule as `draw_main_panel_top`).
    ///
    /// Same rules as `draw_main_panel`.
    fn draw_main_panel_bottom(&mut self, _ui: &mut egui::Ui) {}

    /// Whether this tool wants the «Библиотека знаков» dock panel shown.
    ///
    /// A SECOND tool-owned dock tab, independent of `wants_main_panel`: the tab declares it
    /// every frame and drives its visibility from this answer, re-asked every frame and never
    /// cached. The answer is the tool's own single source of truth for "the panel is open" —
    /// it must not be forked into a flag the tab keeps, or the two would drift apart.
    fn wants_library_panel(&self) -> bool {
        false
    }

    /// Body of the «Библиотека знаков» dock panel.
    ///
    /// Same rules as `draw_ui` and `draw_main_panel`: it runs inside `CanvasView::draw` and may
    /// mutate ONLY the tool itself. It must not touch the canvas, start a tab-level job or
    /// switch tools — a button here raises a flag the tool consumes in its next
    /// `draw_overlay_ui`. Reached only while `wants_library_panel` answered `true`.
    fn draw_library_panel(&mut self, _ui: &mut egui::Ui) {}

    /// The tool's per-frame pass after the canvas draw: its floating surfaces (the region frame,
    /// the legacy editor window), their targeted gestures and zoom (from `input`), job polling.
    fn draw_overlay_ui(
        &mut self,
        _ctx: &egui::Context,
        _canvas: &mut CanvasView,
        _project: &ProjectData,
        _input: &InputFrame,
    ) {
    }

    fn ensure_hover_overlay(&mut self, _canvas: &mut CanvasView, _point: StrokePoint) {}

    fn draw_cursor(
        &mut self,
        ui: &mut egui::Ui,
        canvas: &CanvasView,
        pointer_scene_pos: Option<Pos2>,
    ) {
        let _ = (ui, canvas, pointer_scene_pos);
    }

    fn bubble_occluder(
        &self,
        _canvas: &CanvasView,
        _pointer_scene_pos: Option<Pos2>,
    ) -> Option<CleaningCursorOccluder> {
        None
    }

    /// Teardown only: synchronously writes every settings value the tool still owes to its
    /// own settings files, so a process exit right after cannot lose it. The one method here
    /// allowed to block; called from the studio's teardown worker
    /// (`StudioTab::flush_debounced_stores_blocking`), never from the GUI thread. A tool with
    /// no debounced settings writer keeps the no-op default.
    fn flush_settings_blocking(&mut self) {}
}

/// What the canvas reports, at the top of a frame, about the page of a [`RetiringPreview`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RetiringPageFacts {
    /// `CanvasView::overlay_page_generation` now.
    pub(super) overlay_generation: u64,
    /// `CanvasView::overlay_page_settled` now.
    pub(super) settled: bool,
}

impl RetiringPageFacts {
    /// Reads the facts of `page_idx` from `canvas`.
    pub(super) fn of(canvas: &CanvasView, page_idx: usize) -> Self {
        Self { overlay_generation: canvas.overlay_page_generation(page_idx), settled: canvas.overlay_page_settled(page_idx) }
    }
}

/// The preview of a COMMITTED stroke, still standing in for its page's clean overlay.
///
/// A brush stroke commits after `CanvasView::draw` of its last frame, and the canvas then needs
/// more frames to get the committed pixels onto the GPU (a per-frame tile budget, or a background
/// re-prepare). Dropping the preview at the commit showed a frame with no clean at all and then
/// stale tiles (S-096). So the commit keeps the preview, the page stays render-suppressed, and the
/// preview is released at the top of a later frame once the page is settled. It is also released
/// at once when the page's overlay changed after the commit (an undo / redo, another writer): the
/// preview would then show pixels that are no longer the overlay. A new stroke on the same page
/// replaces it (the new scratch already holds the committed pixels); a tool switch drops it.
pub(super) struct RetiringPreview<T> {
    preview: T,
    page_idx: usize,
    /// The page's overlay generation right after the commit wrote it.
    overlay_generation: u64,
}

impl<T> RetiringPreview<T> {
    /// Retires `preview` of `page_idx`; call right after the commit's canvas write.
    pub(super) fn after_commit(canvas: &CanvasView, page_idx: usize, preview: T) -> Self {
        Self { preview, page_idx, overlay_generation: canvas.overlay_page_generation(page_idx) }
    }

    /// The page whose overlay this preview stands in for.
    pub(super) fn page_idx(&self) -> usize {
        self.page_idx
    }

    /// The retired preview itself, for drawing.
    pub(super) fn preview_mut(&mut self) -> &mut T {
        &mut self.preview
    }

    /// Whether `facts` about this preview's page end the retirement: the page settled, or its
    /// overlay changed since the commit.
    fn released_by(&self, facts: RetiringPageFacts) -> bool {
        facts.settled || facts.overlay_generation != self.overlay_generation
    }
}

/// Releases `slot`'s retiring preview when the facts `facts_of` reports for its page end the
/// retirement ([`RetiringPreview`]). Returns whether a preview is still retiring.
pub(super) fn release_retiring_preview<T>(slot: &mut Option<RetiringPreview<T>>, facts_of: impl FnOnce(usize) -> RetiringPageFacts) -> bool {
    let Some(retiring) = slot.as_ref() else {
        return false;
    };
    if retiring.released_by(facts_of(retiring.page_idx)) {
        *slot = None;
        return false;
    }
    true
}

/// Drops `slot`'s retiring preview when it belongs to `page_idx`, where a new stroke starts: the
/// new stroke's base was cut from the overlay that already holds the retired stroke's pixels, and
/// both previews drawn would composite that stroke twice. A preview of another page keeps
/// retiring.
pub(super) fn drop_retiring_preview_of_page<T>(slot: &mut Option<RetiringPreview<T>>, page_idx: usize) {
    if slot.as_ref().is_some_and(|retiring| retiring.page_idx == page_idx) {
        *slot = None;
    }
}

/// The pages a live preview (`live`) and a retiring one (`retiring`) stand in for, without
/// duplicates: the `overlay_suppressed_pages` answer of a brush tool.
pub(super) fn preview_pages(live: Option<usize>, retiring: Option<usize>) -> Vec<usize> {
    let mut pages: Vec<usize> = live.into_iter().collect();
    if let Some(page_idx) = retiring.filter(|page_idx| !pages.contains(page_idx)) {
        pages.push(page_idx);
    }
    pages
}

/// Where `overlay_rect` (overlay pixels of `page_idx`) is on screen NOW, from the canvas's current
/// page geometry: a preview may outlive the frame it was started in (a retiring preview, a scroll
/// mid-stroke). `None` while the page has no laid-out rect or no overlay.
pub(super) fn preview_scene_rect(canvas: &CanvasView, page_idx: usize, overlay_rect: OverlayRectPx) -> Option<Rect> {
    let page_scene_rect = canvas.page_scene_rect(page_idx)?;
    let [overlay_w, overlay_h] = canvas.overlay_size(page_idx)?;
    overlay_rect_to_scene_rect(page_scene_rect, overlay_w, overlay_h, overlay_rect)
}

struct ScratchStroke {
    page_idx: usize,
    overlay_rect: OverlayRectPx,
    base_image: egui::ColorImage,
    image: egui::ColorImage,
    mask: Vec<f32>,
    /// The live preview of `image` on the GPU, tiled by the one owner of images larger than a
    /// texture; painted rects mark their tiles dirty, the next draw re-uploads them whole. A grid
    /// error is the owner's logged latch (`TiledImage::sync_logged`): the stroke draws no preview.
    preview: TiledImage,
    dirty_rect: Option<OverlayRectPx>,
}

impl ScratchStroke {
    /// A fresh stroke of `page_idx` over `overlay_rect`, starting from `base_image` (the overlay
    /// cut under that rect): nothing painted, nothing dirty, no preview texture yet.
    fn new(page_idx: usize, overlay_rect: OverlayRectPx, base_image: egui::ColorImage) -> Self {
        let pixel_count = base_image.pixels.len();
        Self {
            page_idx,
            overlay_rect,
            image: base_image.clone(),
            base_image,
            mask: vec![0.0; pixel_count],
            preview: TiledImage::new(format!("cleaning-scratch-preview-{page_idx}"), CLEANING_PREVIEW_TEXTURE_OPTIONS, EDIT_TILE_SIDE),
            dirty_rect: None,
        }
    }
}

/// The shared base of the canvas brush tools (Замазка, Штамп): radius (through the one brush-size
/// owner, `ms_tools::MaskBrush`), hardness, colour blending, the strict-pixel mode, the scratch
/// stroke and its tiled preview, and the retiring preview of the last committed scratch stroke
/// ([`RetiringPreview`]).
pub struct BrushToolBase {
    /// The radius and its laws (`-` / `=` steps, wheel notches, bounds): the shared brush owner,
    /// so the Cleaning brushes resize exactly like every other brush of the studio.
    brush: MaskBrush,
    hardness: f32,
    blend_colors: bool,
    strict_pixel_painting: bool,
    /// `view.pan` is held this frame (`apply_input`): the brush hides its cursor and paints
    /// nothing, the drag pans the canvas.
    pan_active: bool,
    scratch: Option<ScratchStroke>,
    /// The last committed scratch stroke, still standing in for its page's overlay.
    retiring: Option<RetiringPreview<ScratchStroke>>,
}

impl Default for BrushToolBase {
    fn default() -> Self {
        Self {
            brush: MaskBrush::default(),
            hardness: 0.99,
            blend_colors: true,
            strict_pixel_painting: false,
            pan_active: false,
            scratch: None,
            retiring: None,
        }
    }
}

impl BrushToolBase {
    pub fn radius_px(&self) -> usize {
        self.brush.radius_px()
    }

    pub fn set_radius_px(&mut self, radius_px: usize) -> bool {
        self.brush.set_radius_px(radius_px)
    }

    pub fn hardness(&self) -> f32 {
        self.hardness
    }

    pub fn set_hardness(&mut self, hardness: f32) -> bool {
        let next = hardness.clamp(0.0, 1.0);
        if (next - self.hardness).abs() <= f32::EPSILON {
            return false;
        }
        self.hardness = next;
        true
    }

    pub fn blend_colors(&self) -> bool {
        self.blend_colors
    }

    pub fn set_blend_colors(&mut self, blend_colors: bool) -> bool {
        if self.blend_colors == blend_colors {
            return false;
        }
        self.blend_colors = blend_colors;
        true
    }

    pub fn strict_pixel_painting(&self) -> bool {
        self.strict_pixel_painting
    }

    pub fn set_strict_pixel_painting(&mut self, strict_pixel_painting: bool) -> bool {
        if self.strict_pixel_painting == strict_pixel_painting {
            return false;
        }
        self.strict_pixel_painting = strict_pixel_painting;
        true
    }

    /// Applies this frame's shared brush actions (`brush.size` / `brush.smaller` /
    /// `brush.larger`, active while the tool publishes `BRUSH_ACTIVE`) and notes whether
    /// `view.pan` is held. Returns whether the radius changed.
    pub fn apply_input(&mut self, input: &InputFrame) -> bool {
        self.pan_active = input.mode_active(view::PAN);
        self.brush.apply_input(input)
    }

    /// Whether the brush stays idle this frame: `view.pan` is held, so a drag pans the canvas and
    /// no cursor or hover overlay is drawn.
    pub fn should_ignore_drawing(&self) -> bool {
        self.pan_active
    }

    pub fn draw_circle_cursor(
        &self,
        ui: &mut egui::Ui,
        canvas: &CanvasView,
        pointer_scene_pos: Option<Pos2>,
    ) {
        let Some(pointer_scene_pos) = pointer_scene_pos else {
            return;
        };
        let Some(page_idx) = canvas.page_index_at_scene_pos(pointer_scene_pos) else {
            return;
        };
        let Some(radius_scene) = self.scene_radius_for_page(canvas, page_idx) else {
            return;
        };

        ui.ctx()
            .output_mut(|out| out.cursor_icon = egui::CursorIcon::None);
        ui.painter().circle_stroke(
            pointer_scene_pos,
            radius_scene,
            egui::Stroke::new(2.0, Color32::WHITE),
        );
        ui.painter().circle_stroke(
            pointer_scene_pos,
            (radius_scene - 1.0).max(0.5),
            egui::Stroke::new(1.0, Color32::BLACK),
        );
    }

    pub fn scene_radius_for_page(&self, canvas: &CanvasView, page_idx: usize) -> Option<f32> {
        let page_rect = canvas.page_scene_rect(page_idx)?;
        let [overlay_w, overlay_h] = canvas.overlay_size(page_idx)?;
        if overlay_w == 0 || overlay_h == 0 {
            return None;
        }
        let radius_x_scene = self.brush.radius_px() as f32 * (page_rect.width() / overlay_w as f32);
        let radius_y_scene = self.brush.radius_px() as f32 * (page_rect.height() / overlay_h as f32);
        Some(((radius_x_scene + radius_y_scene) * 0.5).max(0.5))
    }

    pub fn bubble_occluder(
        &self,
        canvas: &CanvasView,
        pointer_scene_pos: Option<Pos2>,
    ) -> Option<CleaningCursorOccluder> {
        let center_scene_pos = pointer_scene_pos?;
        let page_idx = canvas.page_index_at_scene_pos(center_scene_pos)?;
        let radius_scene = self.scene_radius_for_page(canvas, page_idx)?;
        Some(CleaningCursorOccluder {
            page_idx,
            center_scene_pos,
            radius_scene,
        })
    }

    pub fn scratch_active(&self) -> bool {
        self.scratch.is_some()
    }

    /// The pages whose overlay the live scratch and the retiring preview replace (see
    /// `CleaningTool::overlay_suppressed_pages`).
    pub fn preview_pages(&self) -> Vec<usize> {
        preview_pages(self.scratch.as_ref().map(|stroke| stroke.page_idx), self.retiring.as_ref().map(RetiringPreview::page_idx))
    }

    /// Releases the retiring preview once its page settled or changed
    /// (`CleaningTool::release_settled_preview`). Returns whether one is still retiring.
    pub fn release_settled_preview(&mut self, canvas: &CanvasView) -> bool {
        release_retiring_preview(&mut self.retiring, |page_idx| RetiringPageFacts::of(canvas, page_idx))
    }

    /// Drops the retiring preview at once (the tool is being deactivated: an inactive tool is
    /// never asked again, so its preview must not outlive it).
    pub fn drop_retiring_preview(&mut self) {
        self.retiring = None;
    }

    /// Makes `stroke` the live scratch, replacing a retiring preview of the same page
    /// ([`drop_retiring_preview_of_page`]).
    fn install_scratch(&mut self, stroke: ScratchStroke) {
        drop_retiring_preview_of_page(&mut self.retiring, stroke.page_idx);
        self.scratch = Some(stroke);
    }

    pub fn ensure_overlay_under_point(canvas: &mut CanvasView, point: StrokePoint) -> bool {
        if canvas.overlay_image(point.page_idx).is_some() {
            return true;
        }
        let tiny = egui::ColorImage::filled([1, 1], Color32::TRANSPARENT);
        let tiny_scene_rect = Rect::from_center_size(point.scene_pos, egui::vec2(1.0, 1.0));
        canvas.replace_overlay_region_local(point.page_idx, tiny_scene_rect, &tiny)
    }

    pub fn begin_scratch_stroke(&mut self, canvas: &mut CanvasView, point: StrokePoint) -> bool {
        if self.scratch_active() {
            return true;
        }
        let _ = Self::ensure_overlay_under_point(canvas, point);
        let Some(overlay) = canvas.overlay_image(point.page_idx) else {
            return false;
        };
        let Some(page_scene_rect) = canvas.page_scene_rect(point.page_idx) else {
            return false;
        };
        let visible_scene_rect = canvas
            .visible_scene_rect()
            .unwrap_or(page_scene_rect)
            .intersect(page_scene_rect);
        if !visible_scene_rect.is_positive() {
            return false;
        }
        let Some(base_rect) = canvas.scene_rect_to_overlay_rect(point.page_idx, visible_scene_rect)
        else {
            return false;
        };
        let Some([overlay_w, overlay_h]) = canvas.overlay_size(point.page_idx) else {
            return false;
        };
        let expanded_rect =
            expand_overlay_rect(base_rect, overlay_w, overlay_h, self.brush.radius_px().max(1) + 2);
        if overlay_rect_to_scene_rect(page_scene_rect, overlay_w, overlay_h, expanded_rect).is_none() {
            return false;
        }
        let base_image = extract_overlay_chunk(overlay, expanded_rect);
        self.install_scratch(ScratchStroke::new(point.page_idx, expanded_rect, base_image));
        true
    }

    pub fn paint_scratch_segment(
        &mut self,
        canvas: &mut CanvasView,
        from: StrokePoint,
        to: StrokePoint,
        color: Color32,
        erase: bool,
    ) -> bool {
        let strict_pixel_painting = self.strict_pixel_painting;
        let radius_px = self.brush.radius_px().max(1);
        let hardness = self.hardness;
        let blend_colors = self.blend_colors;
        let Some(stroke) = self.scratch.as_mut() else {
            return false;
        };
        if from.page_idx != to.page_idx || stroke.page_idx != to.page_idx {
            return false;
        }
        let Some(from_px) = Self::stroke_point_to_scratch(canvas, stroke, from, strict_pixel_painting) else {
            return false;
        };
        let Some(to_px) = Self::stroke_point_to_scratch(canvas, stroke, to, strict_pixel_painting) else {
            return false;
        };
        let sampling = soft_dab_sampling(strict_pixel_painting);
        paint_soft_line_mask(
            &mut stroke.mask,
            stroke.image.size,
            from_px,
            to_px,
            SoftDabTip { radius: radius_px as i32, hardness, sampling },
        );
        // The pixel box the dabs can touch (the brush-footprint owner, `ms_tools`), in scratch
        // px clamped to the scratch, then moved into overlay px.
        let scratch_bounds = PxRect::new(0, 0, stroke.image.size[0], stroke.image.size[1]);
        let dirty_overlay = brush_segment_footprint(from_px, to_px, radius_px, BrushPainter::Soft(sampling), scratch_bounds).map(|local| OverlayRectPx {
            x: stroke.overlay_rect.x.saturating_add(local.x),
            y: stroke.overlay_rect.y.saturating_add(local.y),
            w: local.width,
            h: local.height,
        });
        if let Some(dirty_overlay) = dirty_overlay {
            apply_cleaning_brush_stroke(
                &mut stroke.image,
                &stroke.base_image,
                &stroke.mask,
                color,
                erase,
                blend_colors,
                overlay_rect_to_local_rect(stroke.overlay_rect, dirty_overlay),
            );
            mark_scratch_dirty_rect(stroke, dirty_overlay);
        }
        true
    }

    pub fn paint_overlay_segment(
        &self,
        canvas: &mut CanvasView,
        from: StrokePoint,
        to: StrokePoint,
        color: Color32,
        erase: bool,
    ) -> bool {
        if from.page_idx != to.page_idx {
            return false;
        }
        let page_idx = from.page_idx;
        if !Self::ensure_overlay_under_point(canvas, from) {
            return false;
        }
        let Some(from_px) = Self::stroke_point_to_overlay(canvas, from, self.strict_pixel_painting) else {
            return false;
        };
        let Some(to_px) = Self::stroke_point_to_overlay(canvas, to, self.strict_pixel_painting) else {
            return false;
        };
        let Some([overlay_w, overlay_h]) = canvas.overlay_size(page_idx) else {
            return false;
        };
        let radius_px = self.brush.radius_px().max(1);
        let sampling = soft_dab_sampling(self.strict_pixel_painting);
        // The pixel box the dabs can touch (the brush-footprint owner, `ms_tools`), clamped to
        // the overlay: the patch below covers exactly it.
        let Some(dirty) = brush_segment_footprint(from_px, to_px, radius_px, BrushPainter::Soft(sampling), PxRect::new(0, 0, overlay_w, overlay_h)) else {
            return false;
        };
        let dirty_overlay = OverlayRectPx { x: dirty.x, y: dirty.y, w: dirty.width, h: dirty.height };
        let Some(page_scene_rect) = canvas.page_scene_rect(page_idx) else {
            return false;
        };
        let Some(scene_rect) =
            overlay_rect_to_scene_rect(page_scene_rect, overlay_w, overlay_h, dirty_overlay)
        else {
            return false;
        };
        let overlay = canvas.overlay_image(page_idx);
        let base_patch = overlay
            .map(|image| extract_overlay_chunk(image, dirty_overlay))
            .unwrap_or_else(|| {
                egui::ColorImage::filled([dirty_overlay.w, dirty_overlay.h], Color32::TRANSPARENT)
            });
        let mut patch = base_patch.clone();
        let mut mask = vec![0.0; patch.pixels.len()];
        paint_soft_line_mask(
            &mut mask,
            patch.size,
            egui::pos2(from_px.x - dirty_overlay.x as f32, from_px.y - dirty_overlay.y as f32),
            egui::pos2(to_px.x - dirty_overlay.x as f32, to_px.y - dirty_overlay.y as f32),
            SoftDabTip { radius: radius_px as i32, hardness: self.hardness, sampling },
        );
        apply_cleaning_brush_stroke(
            &mut patch,
            &base_patch,
            &mask,
            color,
            erase,
            self.blend_colors,
            None,
        );
        canvas.replace_overlay_region(page_idx, scene_rect, &patch)
    }

    /// Writes the live scratch's painted rect into the canvas overlay (and the shared model) and
    /// returns its page. On success the stroke becomes the retiring preview, which keeps standing
    /// in for the page until the canvas shows the committed pixels (`release_settled_preview`).
    /// `None` when there was no scratch, nothing was painted or the write failed (no preview
    /// retires then: the overlay did not change).
    pub fn commit_scratch_stroke(&mut self, canvas: &mut CanvasView) -> Option<usize> {
        let stroke = self.scratch.take()?;
        let dirty_rect = stroke.dirty_rect?;
        let page_scene_rect = canvas.page_scene_rect(stroke.page_idx)?;
        let [overlay_w, overlay_h] = canvas.overlay_size(stroke.page_idx)?;
        let scene_rect =
            overlay_rect_to_scene_rect(page_scene_rect, overlay_w, overlay_h, dirty_rect)?;
        let patch = extract_local_chunk(&stroke.image, stroke.overlay_rect, dirty_rect);
        if canvas.replace_overlay_region(stroke.page_idx, scene_rect, &patch) {
            let page_idx = stroke.page_idx;
            self.retiring = Some(RetiringPreview::after_commit(canvas, page_idx, stroke));
            return Some(page_idx);
        }
        None
    }

    pub fn cancel_scratch_stroke(&mut self) {
        self.scratch = None;
    }

    /// Paints the retiring preview and the live scratch, each over its page's current rect.
    /// They never share a page (`install_scratch`), so nothing is composited twice.
    pub fn draw_scratch_preview(&mut self, ui: &mut egui::Ui, canvas: &CanvasView) {
        let texture_options = scratch_preview_texture_options(canvas);
        let retiring = self.retiring.as_mut().map(RetiringPreview::preview_mut);
        for stroke in retiring.into_iter().chain(self.scratch.as_mut()) {
            let Some(scene_rect) = preview_scene_rect(canvas, stroke.page_idx, stroke.overlay_rect) else {
                continue;
            };
            sync_and_paint_scratch_preview(stroke, ui, scene_rect, texture_options);
        }
    }

    fn stroke_point_to_overlay(
        canvas: &CanvasView,
        point: StrokePoint,
        strict_pixel_painting: bool,
    ) -> Option<Pos2> {
        if strict_pixel_painting {
            let (x, y) = canvas.scene_point_to_overlay_xy(point.page_idx, point.scene_pos)?;
            return Some(egui::pos2(x as f32, y as f32));
        }
        let page_rect = canvas.page_scene_rect(point.page_idx)?;
        let [overlay_w, overlay_h] = canvas.overlay_size(point.page_idx)?;
        if overlay_w == 0 || overlay_h == 0 {
            return None;
        }
        let u = ((point.scene_pos.x - page_rect.left()) / page_rect.width()).clamp(0.0, 1.0);
        let v = ((point.scene_pos.y - page_rect.top()) / page_rect.height()).clamp(0.0, 1.0);
        let x = (u * overlay_w as f32 - 0.5).clamp(0.0, overlay_w.saturating_sub(1) as f32);
        let y = (v * overlay_h as f32 - 0.5).clamp(0.0, overlay_h.saturating_sub(1) as f32);
        Some(egui::pos2(x, y))
    }

    /// `point` in `stroke`'s scratch px (fractional, as the brush paints it); `None` outside the
    /// scratch rect.
    fn stroke_point_to_scratch(
        canvas: &CanvasView,
        stroke: &ScratchStroke,
        point: StrokePoint,
        strict_pixel_painting: bool,
    ) -> Option<Pos2> {
        let overlay_px = Self::stroke_point_to_overlay(canvas, point, strict_pixel_painting)?;
        let sx = overlay_px.x - stroke.overlay_rect.x as f32;
        let sy = overlay_px.y - stroke.overlay_rect.y as f32;
        if sx < 0.0
            || sy < 0.0
            || sx > stroke.overlay_rect.w.saturating_sub(1) as f32
            || sy > stroke.overlay_rect.h.saturating_sub(1) as f32
        {
            return None;
        }
        Some(egui::pos2(sx, sy))
    }
}

#[derive(Clone)]
struct PendingRegionSelection {
    page_idx: usize,
    scene_rect: Rect,
    source_rect: OverlayRectPx,
    source_size: [usize; 2],
    overlay_chunk: Option<egui::ColorImage>,
}

/// A finished selection parked for the owning tool by an armed diversion
/// ([`RegionEditToolBase::set_selection_diverted`]).
///
/// `source_rect` is in LAYOUT page pixels of a `source_size` page (the canvas layout size of
/// that page at the time of the drag), the same space `RegionLoadRequest::source_rect` uses. A
/// decoded page may have a different size: map the rect with `layout_rect_to_decoded_rect`,
/// never by re-deriving the layout size.
// No `PartialEq`: `OverlayRectPx` (ms-canvas) does not implement it.
#[derive(Debug, Clone, Copy)]
pub struct DivertedSelection {
    /// Index of the page the drag was made on.
    pub page_idx: usize,
    /// The selected rect, in layout page pixels.
    pub source_rect: OverlayRectPx,
    /// `[width, height]` of the page in layout pixels the rect is expressed against.
    pub source_size: [usize; 2],
}

/// One "decode the page and cut this region out of it" job for the region loader thread.
///
/// `pub(super)` so the whole `tools` subtree can drive the SAME loader instead of copying the
/// decode/composite path (D10 / D14 of `dev-docs/region_edit_v2_plan.md`).
pub(super) struct RegionLoadRequest {
    /// Identifies the answer. A result whose id is not the one still awaited is dropped, which
    /// is what makes an abandoned job harmless.
    pub(super) job_id: u64,
    pub(super) page_idx: usize,
    /// The region to cut, in SOURCE page pixels.
    pub(super) source_rect: OverlayRectPx,
    /// Size of the page in source pixels, i.e. the space `source_rect` lives in. The crop is
    /// mapped onto the decoded file proportionally, so this may not be guessed.
    pub(super) source_size: [usize; 2],
    pub(super) page_path: PathBuf,
    /// The clean overlay under `source_rect`, composited over the page crop. `None` for a page
    /// with no clean overlay allocated, which is that page's true clean state.
    pub(super) overlay_chunk: Option<egui::ColorImage>,
    /// The shared decoded-page cache, so a page decoded for one tool is not decoded again.
    pub(super) shared_overlays_model: Option<Arc<Mutex<CleanOverlaysModel>>>,
}

/// One finished region load. `image` carries an already-localized message on failure.
pub(super) struct RegionLoadResult {
    pub(super) job_id: u64,
    pub(super) page_idx: usize,
    pub(super) target_rect_px: OverlayRectPx,
    pub(super) image: Result<egui::ColorImage, String>,
}

pub struct RegionEditorSession {
    pub page_idx: usize,
    pub target_rect_px: OverlayRectPx,
    pub image: egui::ColorImage,
    /// `image` on the GPU, tiled (a selection may be page-tall): see `tools/tiled_layer.rs`.
    pub texture: TiledLayer,
    /// Set by every writer of `image`: the next `ensure_region_editor_texture` re-uploads it.
    pub texture_dirty: bool,
    pub status: Option<String>,
    pub zoom: f32,
    pub scroll_id: u64,
    /// The window view's `view.zoom_drag` (`apply_editor_window_zoom`); the preview paints
    /// nothing while it runs.
    pub zoom_drag: ms_canvas::input::ZoomDrag,
}

impl RegionEditorSession {
    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    pub fn set_zoom(&mut self, value: f32) -> bool {
        let clamped = value.clamp(REGION_EDITOR_MIN_ZOOM, REGION_EDITOR_MAX_ZOOM);
        if (clamped - self.zoom).abs() <= f32::EPSILON {
            return false;
        }
        self.zoom = clamped;
        true
    }

    pub fn scale_zoom(&mut self, factor: f32) -> bool {
        if factor <= 0.0 {
            return false;
        }
        self.set_zoom(self.zoom * factor)
    }

    pub fn zoomed_image_size(&self) -> egui::Vec2 {
        let w = self.image.size[0].max(1) as f32;
        let h = self.image.size[1].max(1) as f32;
        egui::vec2((w * self.zoom).max(1.0), (h * self.zoom).max(1.0))
    }
}

/// One frame's inputs of a region editor's window pass: the egui context, the canvas the region
/// is cut from and applied back into, the project the region loader reads, this frame's input
/// (the editor window's zoom and the mask brush gestures) and the window's localized title.
/// Built by the tool's `CleaningTool::draw_overlay_ui` and moved into one `draw_overlay_ui*` call.
pub struct RegionOverlayFrame<'a> {
    pub ctx: &'a egui::Context,
    pub canvas: &'a mut CanvasView,
    pub project: &'a ProjectData,
    pub input: &'a InputFrame,
    pub window_title: &'a str,
}

/// What the region editor window's body asked for this frame: close the window without applying
/// (`request_close`) and/or insert the edited region back into the overlay (`apply_clicked`).
#[derive(Debug, Clone, Copy, Default)]
pub struct RegionEditorWindowOutcome {
    pub request_close: bool,
    pub apply_clicked: bool,
}

pub struct RegionEditToolBase {
    window_id: String,
    selection_multiple: Option<usize>,
    /// Smallest accepted side of a selection, in source pixels. `0` = no floor.
    min_selection_px: usize,
    /// Largest accepted selection AREA, in source pixels squared. `0` = uncapped.
    max_selection_area_px2: usize,
    /// Largest accepted ratio between the long and the short side. `0.0` = uncapped.
    max_selection_aspect: f32,
    selecting_page_idx: Option<usize>,
    selection_start_scene: Option<Pos2>,
    selection_current_scene: Option<Pos2>,
    selection_rect_scene: Option<Rect>,
    pending_selection: Option<PendingRegionSelection>,
    /// While `true`, a finished selection is handed to the OWNING TOOL instead of to the region
    /// editor. See [`RegionEditToolBase::set_selection_diverted`]. Default `false`, so a tool
    /// that never diverts behaves exactly as it did before this existed.
    selection_diverted: bool,
    /// The selection a diversion produced, waiting to be taken by the tool. Only ever `Some`
    /// while `selection_diverted` is set.
    diverted_selection: Option<DivertedSelection>,
    /// One-shot, already-localized reason the LAST finished drag produced no selection.
    ///
    /// `load_error` already shows such a reason in the tool's own dock body, but a tool that
    /// diverts selections draws the user's attention somewhere else entirely (e.g. a second
    /// dock panel), and a refusal the user cannot see is a refusal that never happened.
    /// [`RegionEditToolBase::take_selection_refusal`] drains it so the owning tool can repeat
    /// it where the user is actually looking.
    selection_refusal: Option<String>,
    pending_job_id: Option<u64>,
    next_job_id: u64,
    load_error: Option<String>,
    load_tx: Sender<Option<RegionLoadRequest>>,
    load_rx: Receiver<RegionLoadResult>,
    load_thread: Option<JoinHandle<()>>,
    editor_session_id: u64,
    editor_window_rect: Option<Rect>,
    editor: Option<RegionEditorSession>,
    force_center_after_load: bool,
    /// The binding texts of the selection hints (`set_input_labels`).
    labels: Arc<CleaningLabels>,
}

impl RegionEditToolBase {
    pub fn new(window_id: impl Into<String>, selection_multiple: Option<usize>) -> Self {
        let (load_tx, load_rx, load_thread) = spawn_region_loader_thread();
        Self {
            window_id: window_id.into(),
            selection_multiple,
            min_selection_px: 0,
            max_selection_area_px2: 0,
            max_selection_aspect: 0.0,
            selecting_page_idx: None,
            selection_start_scene: None,
            selection_current_scene: None,
            selection_rect_scene: None,
            pending_selection: None,
            selection_diverted: false,
            diverted_selection: None,
            selection_refusal: None,
            pending_job_id: None,
            next_job_id: 1,
            load_error: None,
            load_tx,
            load_rx,
            load_thread: Some(load_thread),
            editor_session_id: 0,
            editor_window_rect: None,
            editor: None,
            force_center_after_load: false,
            labels: Arc::default(),
        }
    }

    /// Checks a finished selection against the optional min-side / max-area /
    /// max-aspect limits. Returns the user-facing reason for the first violated one.
    fn check_selection_limits(&self, source_rect: OverlayRectPx) -> Result<(), String> {
        let (w, h) = (source_rect.w, source_rect.h);
        if self.min_selection_px > 0 && w.min(h) < self.min_selection_px {
            return Err(tf!(
                "cleaning.region.min_selection_error",
                min = self.min_selection_px,
                w = w,
                h = h
            ));
        }
        // Saturating: a pathological rect cannot be turned into an overflow panic here.
        if self.max_selection_area_px2 > 0 && w.saturating_mul(h) > self.max_selection_area_px2 {
            return Err(tf!(
                "cleaning.region.max_selection_area_error",
                max = self.max_selection_area_px2,
                w = w,
                h = h
            ));
        }
        if self.max_selection_aspect.is_finite() && self.max_selection_aspect > 0.0 {
            let long = w.max(h);
            let short = w.min(h).max(1);
            // Integer comparison instead of a float division: `long/short > ratio`
            // rearranged, so the check cannot drift with rounding.
            let limit = (self.max_selection_aspect * short as f32).floor();
            if (long as f32) > limit {
                return Err(tf!(
                    "cleaning.region.max_aspect_error",
                    ratio = format!("{:.0}", self.max_selection_aspect),
                    w = w,
                    h = h
                ));
            }
        }
        Ok(())
    }

    /// The contexts this base publishes: [`input::EDITOR_WINDOW`] while its editor window is open
    /// (the window's own gestures, no canvas selection, no Esc cancel); otherwise
    /// [`input::REGION_SELECT`] (`select_mode` + drag selects, Esc cancels), plus
    /// [`input::REGION_ARMED`] while a diversion is armed (a plain drag selects too: arming is
    /// already the statement of intent the selection mode stands for elsewhere).
    #[must_use]
    pub fn input_contexts(&self) -> Vec<ContextId> {
        if self.has_open_editor() {
            return vec![input::EDITOR_WINDOW];
        }
        let mut contexts = vec![input::REGION_SELECT];
        if self.selection_diverted {
            contexts.push(input::REGION_ARMED);
        }
        contexts
    }

    /// Whether this frame's `cleaning.region.cancel` fired (the command is active only while the
    /// base publishes `REGION_SELECT`). The owning tool decides what a cancel drops besides the
    /// selection.
    #[must_use]
    pub fn cancel_fired(input: &InputFrame) -> bool {
        input.fired(input::REGION_CANCEL).is_some()
    }

    /// Stores the binding texts the selection hints name.
    pub fn set_input_labels(&mut self, labels: &Arc<CleaningLabels>) {
        self.labels = Arc::clone(labels);
    }

    /// The binding texts last stored by [`Self::set_input_labels`].
    #[must_use]
    pub fn labels(&self) -> &CleaningLabels {
        &self.labels
    }

    /// Routes the NEXT finished selection to the owning tool instead of to the region editor.
    ///
    /// The drag itself keeps its rubber band, its clamping and its multiple-snapping, and on
    /// release the rect is parked in [`take_diverted_selection`] instead of becoming a pending
    /// load. It also becomes EASIER TO START: while a diversion is armed the base publishes
    /// `REGION_ARMED`, under which a plain drag selects as well as the selection-mode drag does
    /// (`cleaning.region.select_rect_armed`, see [`RegionEditToolBase::input_contexts`]).
    /// Nothing downstream then fires: no loader job, no
    /// modal «Подготовка выделения» window, no editor, no `load_error`, no cursor change. That
    /// is the whole point: a tool that wants the RECTANGLE and not the editor would otherwise
    /// have to let the editor open and close it again.
    ///
    /// It is lossless for such a tool: `RegionLoadResult::target_rect_px` is the request's own
    /// `source_rect` verbatim, so the loader hands back no geometry the diverted rect lacks.
    ///
    /// Turning diversion OFF also DROPS an unclaimed diverted rect: the rect belongs to the
    /// reason the tool armed the diversion, and a rect that outlived it would be consumed by
    /// whatever armed the diversion next. A tool must therefore keep this flag in step with
    /// that reason on every frame.
    ///
    /// An editor already open, and a load already in flight, are deliberately NOT affected:
    /// this only decides where the next COMPLETED selection goes.
    pub fn set_selection_diverted(&mut self, diverted: bool) {
        self.selection_diverted = diverted;
        if !diverted {
            self.diverted_selection = None;
        }
    }

    /// Test seam: parks a rect exactly as a finished diverted drag does.
    ///
    /// `route_finished_selection` is reached only from `end_selection`, which needs a canvas
    /// with a laid-out page rect — something a unit test of a TOOL cannot build, because the
    /// scene layout is private to `ms-canvas`. A tool's own diversion contract (an armed drag
    /// completing one statement before `deactivate` drops the reservation) is therefore driven
    /// through here. Compiled out of the product build.
    #[cfg(test)]
    pub(super) fn park_diverted_selection(&mut self, page_idx: usize, source_rect: OverlayRectPx, source_size: [usize; 2]) {
        assert!(
            self.selection_diverted,
            "parking a rect models a DIVERTED drag; arm the diversion first"
        );
        self.route_finished_selection(page_idx, source_rect, source_size);
    }

    /// Takes the selection a diversion produced, if there is one.
    ///
    /// Its rect is in LAYOUT page pixels of its `source_size` (see [`DivertedSelection`]).
    /// Answering once is the contract: the caller owns the selection afterwards.
    #[must_use]
    pub fn take_diverted_selection(&mut self) -> Option<DivertedSelection> {
        self.diverted_selection.take()
    }

    /// Records one already-localized reason a finished drag produced no selection.
    ///
    /// Writes BOTH channels on purpose: `load_error` keeps showing it in the tool's own dock
    /// body for as long as the reason stands, and `selection_refusal` is the one-shot copy a
    /// diverting tool drains to repeat it on the surface the user is actually reading.
    fn refuse_selection(&mut self, reason: String) {
        self.selection_refusal = Some(reason.clone());
        self.load_error = Some(reason);
    }

    /// Takes the reason the last finished drag produced no selection, if there is one.
    ///
    /// Answering once is the contract: the caller owns the message and is responsible for
    /// showing it. A tool that never diverts selections need not call this — `draw_ui_hint`
    /// already renders the same reason from `load_error`.
    #[must_use]
    pub fn take_selection_refusal(&mut self) -> Option<String> {
        self.selection_refusal.take()
    }

    /// The localized hint naming the gesture that starts a selection IN THE CURRENT STATE, from
    /// the current bindings.
    ///
    /// Must track [`RegionEditToolBase::input_contexts`] exactly: a hint that names a gesture the
    /// tool refuses sends the user to do something that does nothing, which is the defect this
    /// pair exists to close.
    #[must_use]
    pub fn selection_hint(&self) -> String {
        if self.selection_diverted {
            tf!("cleaning.region.select_armed_gesture_hint", armed = self.labels.select_rect_armed, gesture = self.labels.select_rect)
        } else {
            tf!("cleaning.region.select_gesture_hint", gesture = self.labels.select_rect)
        }
    }

    /// The gesture text a refusal names: the selection gesture accepted in the current state.
    fn selection_gesture_label(&self) -> &str {
        if self.selection_diverted { &self.labels.select_rect_armed } else { &self.labels.select_rect }
    }

    pub fn begin_selection(&mut self, canvas: &CanvasView, point: StrokePoint) {
        self.selecting_page_idx = Some(point.page_idx);
        self.selection_start_scene = Some(point.scene_pos);
        self.selection_current_scene = Some(point.scene_pos);
        self.selection_rect_scene = self
            .build_selection(canvas, point.page_idx, point.scene_pos, point.scene_pos)
            .map(|sel| sel.scene_rect);
    }

    pub fn update_selection(&mut self, canvas: &CanvasView, point: StrokePoint) {
        if self.selecting_page_idx != Some(point.page_idx) {
            return;
        }
        let Some(start) = self.selection_start_scene else {
            return;
        };
        self.selection_current_scene = Some(point.scene_pos);
        self.selection_rect_scene = self
            .build_selection(canvas, point.page_idx, start, point.scene_pos)
            .map(|sel| sel.scene_rect);
    }

    /// Ends the drag in flight and routes whatever it produced.
    ///
    /// A drag that produced NO rectangle is refused with a user-facing reason rather than
    /// dropped: an empty rect is the single most common way a selection ends up doing nothing,
    /// and until this existed it left no trace anywhere — no band, no message, no log.
    pub fn end_selection(&mut self, canvas: &CanvasView) {
        let page_idx = self.selecting_page_idx.take();
        let start = self.selection_start_scene.take();
        let current = self.selection_current_scene.take();
        self.selection_rect_scene = None;
        let (Some(page_idx), Some(start), Some(current)) = (page_idx, start, current) else {
            return;
        };
        let Some(mut selection) = self.build_selection(canvas, page_idx, start, current) else {
            // `build_selection` answers `None` for exactly two reasons, and they are two
            // different user-facing stories. Re-asking the canvas is cheap and is the only way
            // to tell them apart without threading an error type through the two callers that
            // legitimately ignore it (`begin_selection`, `update_selection`).
            let reason = no_selection_reason(canvas.page_scene_rect(page_idx).is_some(), page_idx, self.selection_gesture_label());
            ms_log::runtime_log::log_warn(format!(
                "[cleaning] region selection on page {page_idx} produced no rectangle: {reason}"
            ));
            self.refuse_selection(reason);
            return;
        };
        if self.route_finished_selection(page_idx, selection.source_rect, selection.source_size) {
            return;
        }
        selection.overlay_chunk = capture_overlay_chunk(canvas, page_idx, selection.scene_rect);
        self.pending_selection = Some(selection);
        self.load_error = None;
    }

    /// Decides what a finished selection becomes, and returns `true` once it is fully handled.
    ///
    /// Two outcomes end the selection here: REFUSED by the size limits (with a user-facing
    /// reason in `load_error`), or DIVERTED to the owning tool. `false` means the ordinary
    /// path — hand it to the region editor's loader.
    ///
    /// Split out of `end_selection` because this is the whole routing decision and it needs no
    /// canvas: the overlay chunk it lets the caller skip is copied for the LOADER alone, and
    /// neither outcome here ever reaches the loader.
    ///
    /// Size limits come first, so a diverted selection obeys exactly the same size contract as
    /// one destined for the editor. `source_size` is the layout page size `source_rect` is
    /// expressed against; only a diverted selection keeps it.
    fn route_finished_selection(&mut self, page_idx: usize, source_rect: OverlayRectPx, source_size: [usize; 2]) -> bool {
        // Size limits are checked here, on release, so the drag itself stays visible
        // and an over- or undersized selection is REFUSED WITH A REASON instead of
        // silently producing no rectangle.
        if let Err(err) = self.check_selection_limits(source_rect) {
            self.pending_selection = None;
            self.refuse_selection(err);
            return true;
        }
        if self.selection_diverted {
            self.diverted_selection = Some(DivertedSelection { page_idx, source_rect, source_size });
            self.pending_selection = None;
            self.load_error = None;
            return true;
        }
        false
    }

    /// Drops the selection drag in flight (rubber band included) without routing it anywhere.
    ///
    /// The finger counterpart of releasing nothing: a cancelled touch selection must leave no
    /// band and no refusal, but — unlike [`RegionEditToolBase::cancel_selection`] (Esc) — it
    /// must not discard what an EARLIER selection produced (a load in flight, an open editor,
    /// a parked diverted rect), because the user did not ask to abandon that.
    pub fn abort_selection_drag(&mut self) {
        self.selecting_page_idx = None;
        self.selection_start_scene = None;
        self.selection_current_scene = None;
        self.selection_rect_scene = None;
    }

    pub fn cancel_selection(&mut self) {
        self.abort_selection_drag();
        self.pending_selection = None;
        // A cancelled selection is cancelled whoever it was going to: an unclaimed diverted
        // rect must not survive Escape and be consumed by the next diversion.
        self.diverted_selection = None;
        // Same for an undrained refusal: it describes a drag the user has just abandoned.
        self.selection_refusal = None;
        self.pending_job_id = None;
        self.editor_window_rect = None;
        self.force_center_after_load = false;
    }

    pub fn has_open_editor(&self) -> bool {
        self.editor.is_some()
    }

    /// Draws the selection hints of the region base, naming the gesture that is actually
    /// accepted IN THE CURRENT STATE.
    ///
    /// While a diversion is armed a plain drag selects as well
    /// ([`RegionEditToolBase::input_contexts`]), so the hint must say so then and must NOT say
    /// so otherwise — a hint that names a gesture the tool refuses is worse than none. Every
    /// binding text comes from the current bindings (`set_input_labels`).
    pub fn draw_ui_hint(&self, ui: &mut egui::Ui) {
        ui.label(self.selection_hint());
        ui.small(tf!("cleaning.region.cancel_key_hint", key = self.labels.region_cancel));
        if let Some(mult) = self.selection_multiple
            && mult > 1
        {
            ui.small(tf!("cleaning.region.selection_multiple_hint", mult = mult));
        }
        if self.min_selection_px > 0 {
            ui.small(tf!(
                "cleaning.region.min_selection_hint",
                min = self.min_selection_px
            ));
        }
        if self.max_selection_area_px2 > 0 {
            ui.small(tf!(
                "cleaning.region.max_selection_area_hint",
                max = self.max_selection_area_px2
            ));
        }
        if self.max_selection_aspect.is_finite() && self.max_selection_aspect > 0.0 {
            ui.small(tf!(
                "cleaning.region.max_aspect_hint",
                ratio = format!("{:.0}", self.max_selection_aspect)
            ));
        }
        if self.pending_job_id.is_some() {
            ui.small(t!("cleaning.region.loading_selection_status"));
        }
        if let Some(err) = self.load_error.as_ref() {
            ui.colored_label(ms_theme::status::ERROR, err);
        }
    }

    pub fn draw_region_editor_zoom_controls(
        ui: &mut egui::Ui,
        editor: &mut RegionEditorSession,
    ) -> bool {
        let mut changed = false;
        if ui.small_button("-").clicked() {
            changed |= editor.scale_zoom(1.0 / REGION_EDITOR_ZOOM_STEP);
        }
        let mut zoom = editor.zoom();
        if ui
            .add(
                WheelSlider::new(&mut zoom, REGION_EDITOR_MIN_ZOOM..=REGION_EDITOR_MAX_ZOOM)
                    .logarithmic(true)
                    .text(t!("cleaning.common.zoom_label")),
            )
            .changed()
        {
            changed |= editor.set_zoom(zoom);
        }
        if ui.small_button("+").clicked() {
            changed |= editor.scale_zoom(REGION_EDITOR_ZOOM_STEP);
        }
        if ui.small_button("1:1").clicked() {
            changed |= editor.set_zoom(1.0);
        }
        ui.label(format!("{:.0}%", editor.zoom() * 100.0));
        changed
    }

    pub fn draw_region_editor_scroll_area<R, AddContents>(
        ui: &mut egui::Ui,
        scroll_id: u64,
        content_size: egui::Vec2,
        add_contents: AddContents,
    ) -> R
    where
        AddContents: FnOnce(&mut egui::Ui) -> R,
    {
        let max_width = content_size.x.max(1.0).min(ui.available_width().max(1.0));
        let max_height = content_size.y.max(1.0).min(ui.available_height().max(1.0));
        egui::ScrollArea::both()
            .id_salt(("cleaning_region_editor_scroll", scroll_id))
            .auto_shrink([false, false])
            .max_width(max_width)
            .max_height(max_height)
            .show(ui, add_contents)
            .inner
    }

    /// The region-editor section chrome: a separator, then a collapsing header titled `title`
    /// whose stored fold state is keyed by `("cleaning_region_editor_section", id_source)`, never
    /// by the (localized) title. See [`Self::draw_region_editor_collapsible_section_with`].
    pub fn draw_region_editor_collapsible_section<AddContents>(
        ui: &mut egui::Ui,
        id_source: impl std::hash::Hash + std::fmt::Debug,
        title: &str,
        default_open: bool,
        add_contents: AddContents,
    ) where
        AddContents: FnOnce(&mut egui::Ui),
    {
        Self::draw_region_editor_collapsible_section_with(ui, id_source, title, default_open, None, add_contents);
    }

    /// [`Self::draw_region_editor_collapsible_section`] (same separator, same id salt, so a
    /// section keeps its stored fold state whichever of the two draws it) with the egui answer
    /// returned: the header and body responses and the open animation's `openness`. `open`
    /// is `CollapsingHeader::open`: `Some(state)` sets the fold and egui keeps it as the stored
    /// state; `None` leaves the user's fold alone.
    pub fn draw_region_editor_collapsible_section_with<R>(
        ui: &mut egui::Ui,
        id_source: impl std::hash::Hash + std::fmt::Debug,
        title: &str,
        default_open: bool,
        open: Option<bool>,
        add_contents: impl FnOnce(&mut egui::Ui) -> R,
    ) -> egui::CollapsingResponse<R> {
        ui.separator();
        egui::CollapsingHeader::new(title)
            .id_salt(("cleaning_region_editor_section", id_source))
            .default_open(default_open)
            .open(open)
            .show(ui, add_contents)
    }

    /// The window pass: starts / polls the region load, shows the loading window or the editor
    /// window (`draw_window` fills its body and returns what the user asked for), publishes the
    /// editor window's view surface and applies the shared `view.*` zoom aimed at it
    /// (`frame.input`), then applies or closes.
    pub fn draw_overlay_ui_custom<OnOpen, DrawWindow>(
        &mut self,
        frame: RegionOverlayFrame<'_>,
        mut on_open: OnOpen,
        mut draw_window: DrawWindow,
    ) where
        OnOpen: FnMut(&mut RegionEditorSession),
        DrawWindow: FnMut(&mut egui::Ui, &mut RegionEditorSession) -> RegionEditorWindowOutcome,
    {
        let RegionOverlayFrame { ctx, canvas, project, input, window_title } = frame;
        self.start_pending_job(canvas, project);
        self.poll_loaded_regions(&mut on_open);

        if self.pending_job_id.is_some() {
            ctx.request_repaint();
        }

        let mut keep_open = true;
        let mut apply_clicked = false;
        let mut request_close = false;
        let mut cancel_pending = false;
        let prev_window_rect = self.editor_window_rect;
        self.editor_window_rect = None;
        if let Some(editor) = self.editor.as_mut() {
            let viewport = ctx.content_rect();
            let viewport_cap = viewport.size() * REGION_EDITOR_WINDOW_VIEWPORT_CAP_FRAC;
            let window_size =
                region_editor_target_window_size(editor.zoomed_image_size(), viewport_cap);
            let mut window = egui::Window::new(window_title)
                .id(egui::Id::new((
                    "cleaning_region_editor",
                    &self.window_id,
                    self.editor_session_id,
                )))
                .fixed_size(window_size)
                .resizable(false)
                .collapsible(false)
                .open(&mut keep_open);
            let window_pos = region_editor_window_pos(
                prev_window_rect,
                window_size,
                viewport,
                self.force_center_after_load,
            );
            window = window.current_pos(window_pos);
            let shown = window.show(ctx, |ui| {
                let outcome = draw_window(ui, editor);
                request_close = outcome.request_close;
                apply_clicked = outcome.apply_clicked;
            });
            self.force_center_after_load = false;
            if let Some(resp) = shown {
                let window_rect = resp.response.rect;
                self.editor_window_rect = Some(window_rect);
                let view = input::editor_window_view_id(&self.window_id);
                // The window is a view of its own: the router aims the shared zoom keys, Ctrl+wheel
                // and the zoom drag at it while the pointer is over it. Its own layer is the
                // capture layer, so the window does not occlude itself; published after the
                // canvas, so it wins where both contain the pointer.
                ms_input::publish_view_surface(
                    ctx,
                    ViewSurface { id: view, rect: window_rect, holes: Vec::new(), capture_layer: Some(resp.response.layer_id), primary: false, touch_owner: None },
                );
                if apply_editor_window_zoom(input, editor, view) {
                    ctx.request_repaint();
                }
            }
        } else if let Some(pending_job_id) = self.pending_job_id {
            let viewport = ctx.content_rect();
            let mut keep_loading_window = true;
            let mut window = egui::Window::new(window_title)
                .id(egui::Id::new((
                    "cleaning_region_editor_loading",
                    &self.window_id,
                    pending_job_id,
                )))
                .fixed_size(egui::vec2(
                    REGION_EDITOR_LOADING_WINDOW_W,
                    REGION_EDITOR_LOADING_WINDOW_H,
                ))
                .resizable(false)
                .collapsible(false)
                .open(&mut keep_loading_window);
            let loading_size = egui::vec2(
                REGION_EDITOR_LOADING_WINDOW_W,
                REGION_EDITOR_LOADING_WINDOW_H,
            );
            let window_pos =
                region_editor_window_pos(prev_window_rect, loading_size, viewport, false);
            window = window.current_pos(window_pos);
            let shown = window.show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(4.0);
                    ui.spinner();
                    ui.add_space(6.0);
                    ui.label(t!("cleaning.region.preparing_selection_status"));
                    ui.add_space(6.0);
                    if ui.button(t!("cleaning.common.cancel_button")).clicked() {
                        cancel_pending = true;
                    }
                });
            });
            if let Some(resp) = shown {
                self.editor_window_rect = Some(resp.response.rect);
            }
            if !keep_loading_window {
                cancel_pending = true;
            }
        }
        if request_close {
            keep_open = false;
        }

        if apply_clicked && let Some(editor) = self.editor.as_mut() {
            if canvas.replace_overlay_region_px(
                editor.page_idx,
                editor.target_rect_px,
                &editor.image,
            ) {
                keep_open = false;
            } else {
                editor.status =
                    Some(t!("cleaning.region.insert_result_error").to_string());
            }
        }
        if cancel_pending {
            self.pending_job_id = None;
            self.pending_selection = None;
            self.editor = None;
            self.editor_window_rect = None;
            self.force_center_after_load = false;
        }
        if !keep_open {
            self.editor = None;
            self.editor_window_rect = None;
            self.force_center_after_load = false;
        }
    }

    /// Uploads the region image's tiles: every tile on the first call or after a size change,
    /// every tile again when `texture_dirty` (the image was replaced), nothing otherwise. Shared
    /// with tools that draw the region viewport themselves instead of going through the mask
    /// editor. A tiling error is logged once and the image is not shown.
    pub(super) fn ensure_region_editor_texture(
        editor: &mut RegionEditorSession,
        ctx: &egui::Context,
    ) {
        if std::mem::take(&mut editor.texture_dirty) {
            editor.texture.image.mark_all_dirty();
        }
        editor.texture.sync_image(ctx, &editor.image, || "region editor image".to_owned());
    }

    pub fn draw_cursor(
        &self,
        ui: &mut egui::Ui,
        canvas: &CanvasView,
        pointer_scene_pos: Option<Pos2>,
    ) {
        self.draw_cursor_tinted(ui, canvas, pointer_scene_pos, Color32::WHITE);
    }

    /// [`RegionEditToolBase::draw_cursor`] with the crosshair's and the rubber band's INNER
    /// stroke painted in `accent` instead of white.
    ///
    /// The black outer stroke is kept whatever the accent, because it is what makes the cursor
    /// legible over both a white page and a dark one. A tool uses this when a selection is
    /// about to do something other than open the region editor and the canvas would otherwise
    /// look identical either way.
    pub fn draw_cursor_tinted(
        &self,
        ui: &mut egui::Ui,
        canvas: &CanvasView,
        pointer_scene_pos: Option<Pos2>,
        accent: Color32,
    ) {
        let Some(pointer_scene_pos) = pointer_scene_pos else {
            return;
        };
        if canvas.page_index_at_scene_pos(pointer_scene_pos).is_some() {
            ui.ctx()
                .output_mut(|out| out.cursor_icon = egui::CursorIcon::None);
            let cross = 15.0;
            ui.painter().line_segment(
                [
                    egui::pos2(pointer_scene_pos.x - cross, pointer_scene_pos.y),
                    egui::pos2(pointer_scene_pos.x + cross, pointer_scene_pos.y),
                ],
                egui::Stroke::new(3.0, Color32::BLACK),
            );
            ui.painter().line_segment(
                [
                    egui::pos2(pointer_scene_pos.x - cross, pointer_scene_pos.y),
                    egui::pos2(pointer_scene_pos.x + cross, pointer_scene_pos.y),
                ],
                egui::Stroke::new(1.0, accent),
            );
            ui.painter().line_segment(
                [
                    egui::pos2(pointer_scene_pos.x, pointer_scene_pos.y - cross),
                    egui::pos2(pointer_scene_pos.x, pointer_scene_pos.y + cross),
                ],
                egui::Stroke::new(3.0, Color32::BLACK),
            );
            ui.painter().line_segment(
                [
                    egui::pos2(pointer_scene_pos.x, pointer_scene_pos.y - cross),
                    egui::pos2(pointer_scene_pos.x, pointer_scene_pos.y + cross),
                ],
                egui::Stroke::new(1.0, accent),
            );
        }
        if let Some(rect) = self.selection_rect_scene {
            ui.painter().rect_stroke(
                rect,
                0.0,
                egui::Stroke::new(3.0, Color32::BLACK),
                egui::StrokeKind::Outside,
            );
            ui.painter().rect_stroke(
                rect,
                0.0,
                egui::Stroke::new(1.0, accent),
                egui::StrokeKind::Outside,
            );
        }
    }

    fn start_pending_job(&mut self, canvas: &CanvasView, project: &ProjectData) {
        if self.pending_job_id.is_some() {
            return;
        }
        let Some(selection) = self.pending_selection.take() else {
            return;
        };
        let Some(page) = project
            .pages
            .iter()
            .find(|page| page.idx == selection.page_idx)
        else {
            self.load_error = Some(tf!("cleaning.region.page_not_found_error", page_idx = selection.page_idx));
            return;
        };

        let job_id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        let req = RegionLoadRequest {
            job_id,
            page_idx: selection.page_idx,
            source_rect: selection.source_rect,
            source_size: selection.source_size,
            page_path: page.path.clone(),
            overlay_chunk: selection.overlay_chunk,
            shared_overlays_model: canvas.clean_overlays_model_handle(),
        };
        if self.load_tx.send(Some(req)).is_ok() {
            self.pending_job_id = Some(job_id);
            self.load_error = None;
            self.force_center_after_load = true;
        } else {
            self.load_error = Some(t!("cleaning.region.load_dispatch_error").to_string());
            self.force_center_after_load = false;
        }
    }

    fn poll_loaded_regions<OnOpen>(&mut self, on_open: &mut OnOpen)
    where
        OnOpen: FnMut(&mut RegionEditorSession),
    {
        loop {
            match self.load_rx.try_recv() {
                Ok(result) => {
                    if self.pending_job_id != Some(result.job_id) {
                        continue;
                    }
                    self.pending_job_id = None;
                    match result.image {
                        Ok(image) => {
                            let mut editor = RegionEditorSession {
                                page_idx: result.page_idx,
                                target_rect_px: result.target_rect_px,
                                image,
                                texture: TiledLayer::new(format!("cleaning-region-editor-{}", self.editor_session_id), REGION_EDITOR_TEXTURE_OPTIONS),
                                texture_dirty: true,
                                status: None,
                                zoom: 1.0,
                                scroll_id: self.editor_session_id,
                                zoom_drag: ms_canvas::input::ZoomDrag::default(),
                            };
                            on_open(&mut editor);
                            self.editor_session_id = self.editor_session_id.saturating_add(1);
                            self.editor = Some(editor);
                            self.load_error = None;
                        }
                        Err(err) => {
                            self.load_error = Some(err);
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.pending_job_id = None;
                    self.load_error =
                        Some(t!("cleaning.region.loader_thread_crashed_error").to_string());
                    break;
                }
            }
        }
    }

    fn build_selection(
        &self,
        canvas: &CanvasView,
        page_idx: usize,
        start_scene: Pos2,
        current_scene: Pos2,
    ) -> Option<PendingRegionSelection> {
        let page_rect = canvas.page_scene_rect(page_idx)?;
        if !page_rect.is_positive() {
            return None;
        }

        let source_w = ((page_rect.width() / canvas.state.zoom.max(f32::EPSILON))
            .round()
            .max(1.0)) as usize;
        let source_h = ((page_rect.height() / canvas.state.zoom.max(f32::EPSILON))
            .round()
            .max(1.0)) as usize;
        if source_w == 0 || source_h == 0 {
            return None;
        }

        let start_clamped = clamp_scene_pos_to_rect(start_scene, page_rect);
        let current_clamped = clamp_scene_pos_to_rect(current_scene, page_rect);
        let (sx0, sy0) = scene_pos_to_source_xy(start_clamped, page_rect, source_w, source_h);
        let (mut sx1, mut sy1) =
            scene_pos_to_source_xy(current_clamped, page_rect, source_w, source_h);

        if let Some(mult) = self.selection_multiple.filter(|mult| *mult > 1) {
            sx1 = snap_selection_end(sx0, sx1, source_w as i32, mult);
            sy1 = snap_selection_end(sy0, sy1, source_h as i32, mult);
        }

        let x0 = sx0.min(sx1).clamp(0, source_w as i32);
        let x1 = sx0.max(sx1).clamp(0, source_w as i32);
        let y0 = sy0.min(sy1).clamp(0, source_h as i32);
        let y1 = sy0.max(sy1).clamp(0, source_h as i32);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }

        let source_rect = OverlayRectPx {
            x: x0 as usize,
            y: y0 as usize,
            w: (x1 - x0) as usize,
            h: (y1 - y0) as usize,
        };
        let scene_rect = source_rect_to_scene_rect(page_rect, source_rect, [source_w, source_h])?;
        Some(PendingRegionSelection {
            page_idx,
            scene_rect,
            source_rect,
            source_size: [source_w, source_h],
            overlay_chunk: None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegionInpaintMaskTarget {
    Inpaint,
    Sample,
}

#[derive(Clone)]
struct RegionInpaintRunSource {
    image: egui::ColorImage,
    mask: egui::ColorImage,
    sample_mask: Option<egui::ColorImage>,
}

/// The worker body of one run: region image, removal mask and optional sample mask.
type RegionInpaintRunFn = dyn Fn(
        &egui::ColorImage,
        &egui::ColorImage,
        Option<&egui::ColorImage>,
    ) -> Result<egui::ColorImage, String>
    + Send
    + Sync
    + 'static;

/// The one message of a run's worker.
enum RegionInpaintJobResult {
    /// The run's answer for `source`.
    Finished {
        source: RegionInpaintRunSource,
        result: Result<egui::ColorImage, String>,
    },
}

/// A running region-inpaint job. Dropping it («Отменить обработку», closing the editor) only
/// detaches the worker: no run on this base downloads a model, so there is no cancel flag to
/// set, the run itself is not interruptible and its answer is discarded on arrival.
struct RegionInpaintJob {
    rx: Receiver<RegionInpaintJobResult>,
}

struct RegionInpaintEditorState {
    session_scroll_id: u64,
    sample_mask_enabled: bool,
    active_mask_target: RegionInpaintMaskTarget,
    mask: egui::ColorImage,
    /// `mask` on the GPU as tinted tiles; a stroke marks only the tiles it touches.
    mask_texture: TintedMaskLayer,
    sample_mask: Option<egui::ColorImage>,
    /// `sample_mask` on the GPU as tinted tiles; empty while there is no sample mask.
    sample_mask_texture: TintedMaskLayer,
    last_drag_px: Option<(i32, i32)>,
    undo_stack: Vec<RegionInpaintRunSource>,
    rerun_source: Option<RegionInpaintRunSource>,
    processing_rx: Option<RegionInpaintJob>,
    mask_generation_rx: Option<MaskGenerationJob>,
}

impl RegionInpaintEditorState {
    fn new(session_scroll_id: u64, size: [usize; 2], sample_mask_enabled: bool) -> Self {
        Self {
            session_scroll_id,
            sample_mask_enabled,
            active_mask_target: RegionInpaintMaskTarget::Inpaint,
            mask: egui::ColorImage::filled(size, Color32::TRANSPARENT),
            mask_texture: TintedMaskLayer::new(format!("cleaning-region-mask-{session_scroll_id}"), REMOVAL_MASK_PREVIEW_RGB, REGION_EDITOR_TEXTURE_OPTIONS),
            sample_mask: sample_mask_enabled
                .then(|| egui::ColorImage::filled(size, Color32::TRANSPARENT)),
            sample_mask_texture: TintedMaskLayer::new(format!("cleaning-region-sample-mask-{session_scroll_id}"), SAMPLE_MASK_PREVIEW_RGB, REGION_EDITOR_TEXTURE_OPTIONS),
            last_drag_px: None,
            undo_stack: Vec::new(),
            rerun_source: None,
            processing_rx: None,
            mask_generation_rx: None,
        }
    }

    fn reset_masks(&mut self, size: [usize; 2]) {
        self.mask = egui::ColorImage::filled(size, Color32::TRANSPARENT);
        self.mask_texture.reset();
        self.sample_mask = self.sample_mask_enabled.then(|| egui::ColorImage::filled(size, Color32::TRANSPARENT));
        self.sample_mask_texture.reset();
        self.last_drag_px = None;
    }
}

/// What the mask editor window may offer this frame: the second («область примера») mask layer
/// (`sample_mask_enabled`, fixed by the tool's entry point) and the AI mask sources
/// (`ai_backend_available` / `ai_backend_torch_available`, the pushed backend state).
#[derive(Debug, Clone, Copy)]
struct MaskEditorCaps {
    sample_mask_enabled: bool,
    ai_backend_available: bool,
    ai_backend_torch_available: bool,
}

/// What the mask editor window body works on during one window pass: the fields of
/// [`RegionMaskInpaintToolBase`] split off while its `region_base` runs the pass, this frame's
/// input and labels, the tool's run and custom-UI callback, and the window's capabilities.
struct MaskEditorWindowCx<'a, DrawCustomUi> {
    input: &'a InputFrame,
    labels: &'a CleaningLabels,
    brush_base: &'a mut MaskBrush,
    editor_state_slot: &'a mut Option<RegionInpaintEditorState>,
    mask_generation: &'a mut MaskGenerationState,
    run: Arc<RegionInpaintRunFn>,
    caps: MaskEditorCaps,
    draw_custom_ui: DrawCustomUi,
}

pub struct RegionMaskInpaintToolBase {
    region_base: RegionEditToolBase,
    brush_base: MaskBrush,
    editor_state: Option<RegionInpaintEditorState>,
    ai_backend_available: bool,
    ai_backend_torch_available: bool,
    mask_generation: MaskGenerationState,
}

impl RegionMaskInpaintToolBase {
    pub fn new(window_id: impl Into<String>, selection_multiple: Option<usize>) -> Self {
        Self {
            region_base: RegionEditToolBase::new(window_id, selection_multiple),
            brush_base: MaskBrush::default(),
            editor_state: None,
            ai_backend_available: false,
            ai_backend_torch_available: false,
            mask_generation: MaskGenerationState::default(),
        }
    }

    /// The region base's contexts, plus `BRUSH_ACTIVE` while the mask editor window is open (its
    /// brush takes the shared size actions).
    #[must_use]
    pub fn input_contexts(&self) -> Vec<ContextId> {
        let mut contexts = self.region_base.input_contexts();
        if self.has_open_editor() {
            contexts.push(ms_tools::mask_brush::BRUSH_ACTIVE);
        }
        contexts
    }

    /// This frame's commands: the selection cancel (only while no editor window is open, so Esc
    /// never wipes a painted mask) and the shared brush-size actions of the mask editor. Returns
    /// whether anything changed.
    pub fn apply_input(&mut self, input: &InputFrame) -> bool {
        let mut changed = false;
        if RegionEditToolBase::cancel_fired(input) {
            self.cancel_selection();
            changed = true;
        }
        if self.has_open_editor() {
            changed |= self.brush_base.apply_input(input);
        }
        changed
    }

    /// Stores the binding texts the hints name.
    pub fn set_input_labels(&mut self, labels: &Arc<CleaningLabels>) {
        self.region_base.set_input_labels(labels);
    }

    /// The binding texts last stored by [`Self::set_input_labels`].
    #[must_use]
    pub fn labels(&self) -> &CleaningLabels {
        self.region_base.labels()
    }

    pub fn begin_selection(&mut self, canvas: &CanvasView, point: StrokePoint) {
        self.region_base.begin_selection(canvas, point);
    }

    pub fn update_selection(&mut self, canvas: &CanvasView, point: StrokePoint) {
        self.region_base.update_selection(canvas, point);
    }

    pub fn end_selection(&mut self, canvas: &CanvasView) {
        self.region_base.end_selection(canvas);
    }

    pub fn cancel_selection(&mut self) {
        self.region_base.cancel_selection();
        self.editor_state = None;
    }

    /// Drops only the selection drag in flight; see [`RegionEditToolBase::abort_selection_drag`].
    pub fn abort_selection_drag(&mut self) {
        self.region_base.abort_selection_drag();
    }

    pub fn draw_ui_hint(&self, ui: &mut egui::Ui) {
        self.region_base.draw_ui_hint(ui);
        let labels = &self.region_base.labels;
        ui.small(tf!(
            "cleaning.mask_editor.window_controls_hint",
            paint = labels.editor_paint,
            erase = labels.editor_erase,
            size = labels.brush_size,
            smaller = labels.brush_smaller,
            larger = labels.brush_larger
        ));
        ui.small(t!("cleaning.mask_editor.buttons_hint"));
    }

    pub fn set_ai_backend_available(&mut self, available: bool) {
        self.ai_backend_available = available;
    }

    pub fn set_ai_backend_torch_available(&mut self, available: bool) {
        self.ai_backend_torch_available = available;
    }

    /// The mask editor window pass for a tool without its own parameters: `run(image, mask)`
    /// processes the region on a worker.
    pub fn draw_overlay_ui<Run>(&mut self, frame: RegionOverlayFrame<'_>, run: Run)
    where
        Run: Fn(&egui::ColorImage, &egui::ColorImage) -> Result<egui::ColorImage, String>
            + Send
            + Sync
            + 'static,
    {
        self.draw_overlay_ui_custom(frame, run, |_ui| {});
    }

    /// [`Self::draw_overlay_ui`] with `draw_custom_ui` drawing the tool's own parameters inside
    /// the editor window body, above the preview.
    pub fn draw_overlay_ui_custom<Run, DrawCustomUi>(
        &mut self,
        frame: RegionOverlayFrame<'_>,
        run: Run,
        draw_custom_ui: DrawCustomUi,
    ) where
        Run: Fn(&egui::ColorImage, &egui::ColorImage) -> Result<egui::ColorImage, String>
            + Send
            + Sync
            + 'static,
        DrawCustomUi: FnMut(&mut egui::Ui),
    {
        let run = Arc::new(
            move |image: &egui::ColorImage,
                  mask: &egui::ColorImage,
                  _sample_mask: Option<&egui::ColorImage>| { run(image, mask) },
        ) as Arc<RegionInpaintRunFn>;
        self.draw_overlay_ui_custom_impl(frame, run, false, draw_custom_ui);
    }

    /// [`Self::draw_overlay_ui_custom`] with the second, «область примера» mask layer: `run` also
    /// gets that mask (`None` when nothing was painted on it).
    pub fn draw_overlay_ui_custom_with_sample_mask<Run, DrawCustomUi>(
        &mut self,
        frame: RegionOverlayFrame<'_>,
        run: Run,
        draw_custom_ui: DrawCustomUi,
    ) where
        Run: Fn(
                &egui::ColorImage,
                &egui::ColorImage,
                Option<&egui::ColorImage>,
            ) -> Result<egui::ColorImage, String>
            + Send
            + Sync
            + 'static,
        DrawCustomUi: FnMut(&mut egui::Ui),
    {
        let run = Arc::new(
            move |image: &egui::ColorImage,
                  mask: &egui::ColorImage,
                  sample_mask: Option<&egui::ColorImage>| { run(image, mask, sample_mask) },
        ) as Arc<RegionInpaintRunFn>;
        self.draw_overlay_ui_custom_impl(frame, run, true, draw_custom_ui);
    }

    /// The shared body of every entry point: the region window pass of `region_base` whose
    /// window is the mask editor (`draw_mask_editor_window`); `sample_mask_enabled` turns on the
    /// second mask layer.
    fn draw_overlay_ui_custom_impl<DrawCustomUi>(
        &mut self,
        frame: RegionOverlayFrame<'_>,
        run: Arc<RegionInpaintRunFn>,
        sample_mask_enabled: bool,
        draw_custom_ui: DrawCustomUi,
    ) where
        DrawCustomUi: FnMut(&mut egui::Ui),
    {
        let labels = Arc::clone(&self.region_base.labels);
        let mut window_cx = MaskEditorWindowCx {
            input: frame.input,
            labels: &labels,
            brush_base: &mut self.brush_base,
            editor_state_slot: &mut self.editor_state,
            mask_generation: &mut self.mask_generation,
            run,
            caps: MaskEditorCaps {
                sample_mask_enabled,
                ai_backend_available: self.ai_backend_available,
                ai_backend_torch_available: self.ai_backend_torch_available,
            },
            draw_custom_ui,
        };
        self.region_base.draw_overlay_ui_custom(
            frame,
            |editor| {
                if editor.status.is_none() {
                    editor.status = Some(t!("cleaning.mask_editor.draw_mask_hint").to_string());
                }
            },
            |ui, editor| Self::draw_mask_editor_window(ui, editor, &mut window_cx),
        );
    }

    pub fn draw_cursor(
        &self,
        ui: &mut egui::Ui,
        canvas: &CanvasView,
        pointer_scene_pos: Option<Pos2>,
    ) {
        self.region_base.draw_cursor(ui, canvas, pointer_scene_pos);
    }

    pub fn has_open_editor(&self) -> bool {
        self.region_base.has_open_editor()
    }

    /// The mask editor window body: brush and zoom controls, the mask-generation section, the
    /// tool's custom UI, the preview with its paint / erase gestures, and the action row
    /// (Сгенерировать маску / Обработать / Переделать / Вернуть / Отмена / Применить). Returns
    /// what the Отмена / Применить buttons asked for.
    fn draw_mask_editor_window<DrawCustomUi>(
        ui: &mut egui::Ui,
        editor: &mut RegionEditorSession,
        cx: &mut MaskEditorWindowCx<'_, DrawCustomUi>,
    ) -> RegionEditorWindowOutcome
    where
        DrawCustomUi: FnMut(&mut egui::Ui),
    {
        let input = cx.input;
        let labels = cx.labels;
        let brush_base = &mut *cx.brush_base;
        let editor_state_slot = &mut *cx.editor_state_slot;
        let mask_generation = &mut *cx.mask_generation;
        let run = &cx.run;
        let draw_custom_ui = &mut cx.draw_custom_ui;
        let MaskEditorCaps { sample_mask_enabled, ai_backend_available, ai_backend_torch_available } = cx.caps;
        let mut outcome = RegionEditorWindowOutcome::default();
        let editor_state =
            Self::ensure_editor_state(editor, editor_state_slot, sample_mask_enabled);
        let mut processing = Self::poll_processing_result(editor, editor_state);
        let mut generating_mask = Self::poll_mask_generation_result(editor, editor_state);

        // Scroll the editor body (brush controls, params, preview, status) so a
        // long parameter list never pushes the action buttons off-screen. The
        // buttons below stay fixed. Mouse-drag scrolling is disabled so dragging
        // on the preview only paints the mask.
        let scroll_id = editor.scroll_id;
        let scroll_max_h = (ui.ctx().content_rect().height() - 200.0).max(240.0);
        egui::ScrollArea::vertical()
            .id_salt(("cleaning_region_editor_body_scroll", scroll_id))
            .max_height(scroll_max_h)
            .auto_shrink([false, true])
            // Keep scrollbar + wheel, but not mouse-drag, so dragging on the
            // preview only paints the mask instead of scrolling the panel.
            .scroll_source(
                egui::scroll_area::ScrollSource::SCROLL_BAR
                    | egui::scroll_area::ScrollSource::MOUSE_WHEEL,
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(tf!("cleaning.mask_editor.paint_erase_controls_hint", paint = labels.editor_paint, erase = labels.editor_erase));
                    let mut radius = brush_base.radius_px();
                    if ui
                        .add(WheelSlider::new(&mut radius, 1..=200).text(t!("cleaning.common.brush_label")))
                        .changed()
                    {
                        brush_base.set_radius_px(radius);
                    }
                    ui.separator();
                    if RegionEditToolBase::draw_region_editor_zoom_controls(ui, editor) {
                        ui.ctx().request_repaint();
                    }
                });
                if sample_mask_enabled {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(t!("cleaning.mask_editor.mode_label"));
                        ui.selectable_value(
                            &mut editor_state.active_mask_target,
                            RegionInpaintMaskTarget::Inpaint,
                            t!("cleaning.mask_editor.mask_mode_removal"),
                        );
                        ui.selectable_value(
                            &mut editor_state.active_mask_target,
                            RegionInpaintMaskTarget::Sample,
                            t!("cleaning.mask_editor.mask_mode_sample"),
                        );
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(ms_theme::canvas::MASK_TINT, t!("cleaning.mask_editor.legend_removal"));
                        ui.colored_label(ms_theme::canvas::OCCUPIED, t!("cleaning.mask_editor.legend_sample"));
                    });
                }

                ui.separator();
                let mask_section_id = ui.make_persistent_id((
                    "cleaning_region_mask_generation_section",
                    editor.scroll_id,
                ));
                egui::collapsing_header::CollapsingState::load_with_default_open(
                    ui.ctx(),
                    mask_section_id,
                    false,
                )
                .show_header(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(t!("cleaning.mask_editor.mask_gen_params_heading"));
                        ui.add_space(8.0);
                        mask_generation.draw_source_picker(
                            ui,
                            ("mask_generation_method", editor.scroll_id),
                            ai_backend_torch_available,
                        );
                    });
                })
                .body(|ui| mask_generation.draw_source_params(ui));
                // Drawn outside the collapsible so a running detection stays visible
                // while the parameter section is folded.
                mask_generation.draw_progress(ui, editor_state.mask_generation_rx.as_ref());
                draw_custom_ui(ui);
                Self::draw_mask_editor_image(ui, input, editor, brush_base, editor_state);

                if let Some(status) = editor.status.as_ref() {
                    ui.separator();
                    ui.small(status);
                }
            });

        ui.separator();
        let background_busy =
            editor_state.processing_rx.is_some() || editor_state.mask_generation_rx.is_some();
        let can_generate_mask = !background_busy
            && mask_generation
                .params
                .source
                .is_available(ai_backend_available, ai_backend_torch_available);
        let can_run = !background_busy;
        let can_rerun = can_run && editor_state.rerun_source.is_some();
        let can_undo = can_run && !editor_state.undo_stack.is_empty();
        if !can_run {
            processing = true;
        }
        if editor_state.mask_generation_rx.is_some() {
            generating_mask = true;
        }
        ui.horizontal(|ui| {
            let generate_hint = mask_generation::generate_button_hover_text(
                mask_generation.params.source,
                ai_backend_available,
                ai_backend_torch_available,
            );
            if ui
                .add_enabled(can_generate_mask, egui::Button::new(t!("cleaning.mask_editor.generate_mask_button")))
                .on_hover_text(generate_hint.clone())
                // `on_hover_text` is enabled-only (`Tooltip::for_enabled`), so the
                // reason the button is greyed out needs the disabled variant too.
                .on_disabled_hover_text(generate_hint)
                .clicked()
            {
                Self::run_mask_generation(editor, editor_state, mask_generation.params);
            }
            if ui
                .add_enabled(can_run, egui::Button::new(t!("cleaning.mask_editor.process_button")))
                .clicked()
            {
                Self::run_processing(editor, editor_state, Arc::clone(run), false);
            }
            if ui
                .add_enabled(can_rerun, egui::Button::new(t!("cleaning.mask_editor.redo_button")))
                .clicked()
            {
                Self::run_processing(editor, editor_state, Arc::clone(run), true);
            }
            if ui
                .add_enabled(can_undo, egui::Button::new(t!("cleaning.mask_editor.revert_button")))
                .clicked()
            {
                Self::undo_processing(editor, editor_state);
            }
            if processing || generating_mask {
                ui.spinner();
                if processing {
                    if ui
                        .button(t!("cleaning.mask_editor.cancel_processing_button"))
                        .on_hover_text(t!("cleaning.mask_editor.cancel_processing_tooltip"))
                        .clicked()
                    {
                        // Dropping the job detaches the worker; its answer is discarded.
                        editor_state.processing_rx = None;
                        editor.status = Some(t!("cleaning.mask_editor.processing_cancelled_status").to_string());
                    }
                } else if ui
                    .button(t!("cleaning.mask_editor.cancel_generation_button"))
                    .on_hover_text(t!("cleaning.mask_editor.cancel_generation_tooltip"))
                    .clicked()
                {
                    editor_state.mask_generation_rx = None;
                    editor.status = Some(t!("cleaning.mask_editor.generation_cancelled_status").to_string());
                }
                ui.separator();
            } else {
                ui.separator();
            }
            if ui.button(t!("cleaning.common.cancel_button")).clicked() {
                outcome.request_close = true;
            }
            if ui
                .add_enabled(can_run, egui::Button::new(t!("cleaning.common.apply_button")))
                .clicked()
            {
                outcome.apply_clicked = true;
            }
        });

        if processing || generating_mask {
            ui.ctx().request_repaint();
        }
        outcome
    }

    /// The preview of the mask editor window: the region image, the mask layers over it, the
    /// brush ring, and the `cleaning.editor.paint` / `cleaning.editor.erase` gestures on it
    /// (resolved from the image's drag `Response` with the chord held at the press; a running
    /// `view.zoom_drag` of the window paints nothing).
    fn draw_mask_editor_image(
        ui: &mut egui::Ui,
        input: &InputFrame,
        editor: &mut RegionEditorSession,
        brush_base: &mut MaskBrush,
        editor_state: &mut RegionInpaintEditorState,
    ) {
        RegionEditToolBase::ensure_region_editor_texture(editor, ui.ctx());
        Self::ensure_mask_textures(editor_state, ui.ctx());
        let preview_size = editor.zoomed_image_size();
        let scroll_id = editor.scroll_id;
        RegionEditToolBase::draw_region_editor_scroll_area(ui, scroll_id, preview_size, |ui| {
            // Drag-only: a drag-only widget is dragged from the press on (egui
            // `interaction.rs`), so a click without movement paints a dot, as it always did.
            let response = editor.texture.show(ui, preview_size, egui::Sense::drag());
            if editor_state.sample_mask.is_some() {
                editor_state.sample_mask_texture.paint(ui.painter(), response.rect);
            }
            editor_state.mask_texture.paint(ui.painter(), response.rect);

            let hit = input.gesture_for(&response, &[(input::TARGET_EDITOR_IMAGE, true)]);
            let stroke = hit.filter(|hit| !editor.zoom_drag.active() && matches!(hit.phase, HitPhase::DragStarted | HitPhase::Dragging));
            let mut painted = false;
            if let Some(hit) = stroke.as_ref()
                && let Some(pointer_pos) = response.interact_pointer_pos()
                && response.rect.contains(pointer_pos)
            {
                let (to_x, to_y) = scene_pointer_to_image_px(pointer_pos, response.rect, editor.image.size);
                let (from_x, from_y) = editor_state.last_drag_px.unwrap_or((to_x, to_y));
                let erase = hit.action == input::EDITOR_ERASE;
                let paint_into_sample = editor_state.sample_mask_enabled && editor_state.active_mask_target == RegionInpaintMaskTarget::Sample;
                // Only the tiles under the stroke are rebuilt and re-uploaded on the next sync.
                let segment = ms_tools::LineSegmentPx { x0: from_x, y0: from_y, x1: to_x, y1: to_y };
                let dirty = segment.footprint(brush_base.radius_px(), BrushPainter::Disc, PxRect::new(0, 0, editor.image.size[0], editor.image.size[1]));
                if paint_into_sample {
                    if let Some(sample_mask) = editor_state.sample_mask.as_mut() {
                        brush_base.paint_mask_segment(sample_mask, from_x, from_y, to_x, to_y, erase);
                        if let Some(dirty) = dirty {
                            editor_state.sample_mask_texture.mark_dirty(dirty);
                        }
                    }
                } else {
                    brush_base.paint_mask_segment(&mut editor_state.mask, from_x, from_y, to_x, to_y, erase);
                    if let Some(dirty) = dirty {
                        editor_state.mask_texture.mark_dirty(dirty);
                    }
                }
                editor_state.last_drag_px = Some((to_x, to_y));
                painted = true;
            }
            if painted {
                ui.ctx().request_repaint();
            }
            if stroke.is_none() {
                editor_state.last_drag_px = None;
            }

            if let Some(pointer_pos) = response.hover_pos().filter(|p| response.rect.contains(*p)) {
                brush_base.draw_circle_cursor_on_image(
                    ui,
                    response.rect,
                    editor.image.size,
                    pointer_pos,
                );
            }
        });
    }

    fn ensure_editor_state<'a>(
        editor: &RegionEditorSession,
        slot: &'a mut Option<RegionInpaintEditorState>,
        sample_mask_enabled: bool,
    ) -> &'a mut RegionInpaintEditorState {
        let reset_session = slot.as_ref().is_none_or(|state| {
            state.session_scroll_id != editor.scroll_id
                || state.sample_mask_enabled != sample_mask_enabled
        });
        if reset_session {
            *slot = Some(RegionInpaintEditorState::new(
                editor.scroll_id,
                editor.image.size,
                sample_mask_enabled,
            ));
        }
        let state = slot
            .as_mut()
            .expect(t!("cleaning.region.editor_state_missing_error"));
        if state.mask.size != editor.image.size {
            state.reset_masks(editor.image.size);
        }
        state
    }

    /// Uploads the pending tiles of the removal mask and, while the tool has one, of the sample
    /// mask (tinted per tile straight from the masks; a tiling error is logged once per layer).
    fn ensure_mask_textures(editor_state: &mut RegionInpaintEditorState, ctx: &egui::Context) {
        editor_state.mask_texture.sync(ctx, &editor_state.mask, || "region editor mask".to_owned());
        if !editor_state.sample_mask_enabled {
            editor_state.sample_mask = None;
        }
        match editor_state.sample_mask.as_ref() {
            Some(sample_mask) => editor_state.sample_mask_texture.sync(ctx, sample_mask, || "region editor sample mask".to_owned()),
            None => editor_state.sample_mask_texture.reset(),
        }
    }

    fn run_processing<Run>(
        editor: &mut RegionEditorSession,
        editor_state: &mut RegionInpaintEditorState,
        run: Arc<Run>,
        use_rerun_source: bool,
    ) where
        Run: Fn(
                &egui::ColorImage,
                &egui::ColorImage,
                Option<&egui::ColorImage>,
            ) -> Result<egui::ColorImage, String>
            + Send
            + Sync
            + 'static
            + ?Sized,
    {
        if editor_state.processing_rx.is_some() {
            editor.status = Some(t!("cleaning.mask_editor.processing_already_running_status").to_string());
            return;
        }
        let source = if use_rerun_source {
            editor_state.rerun_source.clone()
        } else {
            Some(RegionInpaintRunSource {
                image: editor.image.clone(),
                mask: editor_state.mask.clone(),
                sample_mask: editor_state.sample_mask.clone(),
            })
        };
        let Some(source) = source else {
            editor.status = Some(t!("cleaning.mask_editor.no_state_for_redo_status").to_string());
            return;
        };

        let (tx, rx) = mpsc::channel::<RegionInpaintJobResult>();
        let source_for_worker = source.clone();
        thread::spawn(move || {
            let result = run(
                &source_for_worker.image,
                &source_for_worker.mask,
                source_for_worker.sample_mask.as_ref(),
            );
            // A gone receiver means the job was dropped (cancel, editor closed): the answer is
            // discarded by design, so a failed send is not an error.
            let _ = tx.send(RegionInpaintJobResult::Finished {
                source: source_for_worker,
                result,
            });
        });
        editor_state.processing_rx = Some(RegionInpaintJob { rx });
        editor.status = Some(t!("cleaning.mask_editor.processing_background_status").to_string());
    }

    /// Starts mask generation for the selected source on a worker thread. The GUI
    /// only polls `mask_generation_rx`.
    fn run_mask_generation(
        editor: &mut RegionEditorSession,
        editor_state: &mut RegionInpaintEditorState,
        params: MaskGenerationParams,
    ) {
        if editor_state.processing_rx.is_some() || editor_state.mask_generation_rx.is_some() {
            editor.status = Some(t!("cleaning.mask_editor.background_op_running_status").to_string());
            return;
        }

        editor_state.mask_generation_rx = Some(mask_generation::spawn_mask_generation(
            editor.image.clone(),
            params,
        ));
        editor.status = Some(t!("cleaning.mask_editor.generating_mask_status").to_string());
    }

    /// Takes the run's answer when it has arrived and applies it to the editor (or reports the
    /// error / a dead worker). Returns whether the run is still in progress.
    fn poll_processing_result(
        editor: &mut RegionEditorSession,
        editor_state: &mut RegionInpaintEditorState,
    ) -> bool {
        let Some(job) = editor_state.processing_rx.as_ref() else {
            return false;
        };
        match job.rx.try_recv() {
            Ok(RegionInpaintJobResult::Finished { source, result }) => {
                editor_state.processing_rx = None;
                match result {
                    Ok(out) => {
                        let prev_size = source.image.size;
                        let out_size = out.size;
                        editor_state.undo_stack.push(source.clone());
                        editor.image = out;
                        editor.texture_dirty = true;
                        editor_state.rerun_source = Some(source);
                        editor_state.reset_masks(editor.image.size);
                        if prev_size != out_size {
                            editor.status = Some(tf!("cleaning.mask_editor.size_changed_warning", prev_w = prev_size[0], prev_h = prev_size[1], out_w = out_size[0], out_h = out_size[1]));
                        } else {
                            editor.status = Some(t!("cleaning.mask_editor.processing_done_status").to_string());
                        }
                    }
                    Err(err) => {
                        editor.status = Some(tf!("cleaning.mask_editor.processing_error", err = err));
                    }
                }
                false
            }
            Err(TryRecvError::Empty) => true,
            Err(TryRecvError::Disconnected) => {
                editor_state.processing_rx = None;
                editor.status =
                    Some(t!("cleaning.mask_editor.processing_thread_crashed_error").to_string());
                false
            }
        }
    }

    /// Drains the mask-generation worker and replaces the removal mask with its answer.
    /// Returns whether a job is still running.
    ///
    /// A mask of the wrong size is REFUSED rather than rescaled: the editor's brush, its
    /// preview and the run pipeline all index the mask with the region image's stride.
    fn poll_mask_generation_result(
        editor: &mut RegionEditorSession,
        editor_state: &mut RegionInpaintEditorState,
    ) -> bool {
        match mask_generation::poll_mask_generation(&mut editor_state.mask_generation_rx) {
            MaskGenerationPoll::Idle => false,
            MaskGenerationPoll::Running => true,
            MaskGenerationPoll::Done(mask) => {
                let size = mask.size();
                if size != editor.image.size {
                    editor.status = Some(tf!("cleaning.mask_editor.mask_gen_size_error", mask_w = size[0], mask_h = size[1], expected_w = editor.image.size[0], expected_h = editor.image.size[1]));
                    return false;
                }
                editor_state.mask = mask.to_color_image();
                editor_state.mask_texture.mark_all_dirty();
                editor_state.last_drag_px = None;
                editor.status = Some(t!("cleaning.mask_editor.mask_generated_status").to_string());
                false
            }
            MaskGenerationPoll::Failed(text) => {
                editor.status = Some(text);
                false
            }
        }
    }

    fn undo_processing(
        editor: &mut RegionEditorSession,
        editor_state: &mut RegionInpaintEditorState,
    ) {
        let Some(source) = editor_state.undo_stack.pop() else {
            editor.status = Some(t!("cleaning.mask_editor.no_state_for_undo_status").to_string());
            return;
        };
        editor.image = source.image.clone();
        editor.texture_dirty = true;
        editor_state.mask = source.mask.clone();
        editor_state.mask_texture.reset();
        if editor_state.sample_mask_enabled {
            editor_state.sample_mask = Some(source.sample_mask.clone().unwrap_or_else(|| {
                egui::ColorImage::filled(editor.image.size, Color32::TRANSPARENT)
            }));
        } else {
            editor_state.sample_mask = None;
        }
        editor_state.sample_mask_texture.reset();
        editor_state.last_drag_px = None;
        editor_state.rerun_source = Some(source);
        editor.status = Some(t!("cleaning.mask_editor.reverted_status").to_string());
    }

}

/// Raster tint of the removal (inpaint) mask preview: `ms_theme::canvas::MASK_TINT` as RGB bytes,
/// so the preview and its legend swatch can never disagree.
const REMOVAL_MASK_PREVIEW_RGB: [u8; 3] = [ms_theme::canvas::MASK_TINT.r(), ms_theme::canvas::MASK_TINT.g(), ms_theme::canvas::MASK_TINT.b()];
/// Raster tint of the sample-area mask preview: `ms_theme::canvas::OCCUPIED` as RGB bytes, the
/// same colour its legend swatch is drawn in.
const SAMPLE_MASK_PREVIEW_RGB: [u8; 3] = [ms_theme::canvas::OCCUPIED.r(), ms_theme::canvas::OCCUPIED.g(), ms_theme::canvas::OCCUPIED.b()];

/// Applies the shared `view.*` zoom aimed at the legacy editor window `view` this frame: the zoom
/// commands whose focus is the window, the `view.zoom` axis over it (per sample source, the
/// canvas' laws: `ms_canvas::input::zoom_axis_factor` — wheel notches, trackpad pinch) and its
/// `view.zoom_drag` claim (`ms_canvas::input::ZoomDrag` + `zoom_drag_factor`). The window zooms its
/// preview about the scroll origin, as it always did. Returns whether the zoom changed or a zoom
/// drag runs (the caller repaints).
fn apply_editor_window_zoom(input: &InputFrame, editor: &mut RegionEditorSession, view_id: ViewId) -> bool {
    let mut changed = false;
    for id in [view::ZOOM_IN, view::ZOOM_OUT, view::ZOOM_RESET] {
        if !input.fired(id).and_then(|fired| fired.focus).is_some_and(|focus| focus.view == view_id) {
            continue;
        }
        changed |= if id == view::ZOOM_RESET {
            editor.set_zoom(1.0)
        } else if id == view::ZOOM_IN {
            editor.scale_zoom(REGION_EDITOR_ZOOM_STEP)
        } else {
            editor.scale_zoom(1.0 / REGION_EDITOR_ZOOM_STEP)
        };
    }
    for sample in input.axis_samples_for_view(view::ZOOM, view_id) {
        let factor = ms_canvas::input::zoom_axis_factor(sample);
        if (factor - 1.0).abs() > f32::EPSILON {
            changed |= editor.scale_zoom(factor);
        }
    }
    let dx = editor.zoom_drag.step(input.claimed(view_id));
    if dx.abs() > f32::EPSILON {
        changed |= editor.scale_zoom(ms_canvas::input::zoom_drag_factor(dx));
    }
    changed || editor.zoom_drag.active()
}

fn region_editor_target_window_size(content_size: egui::Vec2, max_size: egui::Vec2) -> egui::Vec2 {
    let content_w = content_size.x.max(1.0);
    let content_h = content_size.y.max(1.0);
    // Content size plus fixed UI/chrome budget (toolbar + footer + frame paddings).
    let mut out = egui::vec2(
        content_w + REGION_EDITOR_WINDOW_UI_PAD_X,
        content_h + REGION_EDITOR_WINDOW_UI_PAD_Y,
    );

    let hard_max_x = max_size.x.clamp(1.0, REGION_EDITOR_WINDOW_MAX_W);
    let hard_max_y = max_size.y.clamp(1.0, REGION_EDITOR_WINDOW_MAX_H);
    let hard_min_x = REGION_EDITOR_WINDOW_MIN_W.min(hard_max_x);
    let hard_min_y = REGION_EDITOR_WINDOW_MIN_H.min(hard_max_y);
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

fn region_editor_window_pos(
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

impl Drop for RegionEditToolBase {
    fn drop(&mut self) {
        let _ = self.load_tx.send(None);
        if let Some(thread) = self.load_thread.take() {
            let _ = thread.join();
        }
    }
}

struct DecodedPageCache {
    path: PathBuf,
    image: image::RgbaImage,
}

/// Starts the region loader worker: it decodes a page, crops `source_rect` out of it and
/// composites the clean-overlay chunk on top, one job at a time.
///
/// Returns the request sender, the result receiver and the join handle. The owner MUST send
/// `None` and join the handle on drop, or the thread outlives the tool. `pub(super)` so the
/// v2 framework's host reuses this loader rather than duplicating the decode (D14); the decode
/// is deliberately NOT on the GUI thread, and the last decoded page is cached per worker and
/// shared through `CleanOverlaysModel`.
#[must_use]
pub(super) fn spawn_region_loader_thread() -> (
    Sender<Option<RegionLoadRequest>>,
    Receiver<RegionLoadResult>,
    JoinHandle<()>,
) {
    let (request_tx, request_rx) = mpsc::channel::<Option<RegionLoadRequest>>();
    let (result_tx, result_rx) = mpsc::channel::<RegionLoadResult>();
    let handle = thread::spawn(move || {
        let mut cached_page: Option<DecodedPageCache> = None;
        while let Ok(message) = request_rx.recv() {
            let Some(request) = message else {
                break;
            };
            let model_cached_page = request
                .shared_overlays_model
                .as_ref()
                .and_then(|model| model.lock().ok())
                .and_then(|mut model| model.cached_page_rgba(request.page_idx));
            if let Some(model_cached) = model_cached_page {
                cached_page = Some(DecodedPageCache {
                    path: request.page_path.clone(),
                    image: (*model_cached).clone(),
                });
            }

            let image = if cached_page
                .as_ref()
                .is_some_and(|cached| cached.path == request.page_path)
            {
                if let Some(cached) = cached_page.as_ref() {
                    build_composited_region_image(
                        &cached.image,
                        &request.page_path,
                        request.source_rect,
                        request.source_size,
                        request.overlay_chunk,
                    )
                } else {
                    Err(t!("cleaning.region.cache_internal_error").to_string())
                }
            } else {
                match decode_page_rgba(&request.page_path) {
                    Ok(decoded) => {
                        if let Some(model) = request.shared_overlays_model.as_ref()
                            && let Ok(mut locked) = model.lock()
                        {
                            let _ =
                                locked.store_cached_page_rgba(request.page_idx, decoded.clone());
                        }
                        cached_page = Some(DecodedPageCache {
                            path: request.page_path.clone(),
                            image: decoded,
                        });
                        if let Some(cached) = cached_page.as_ref() {
                            build_composited_region_image(
                                &cached.image,
                                &request.page_path,
                                request.source_rect,
                                request.source_size,
                                request.overlay_chunk,
                            )
                        } else {
                            Err(t!("cleaning.region.cache_save_error").to_string())
                        }
                    }
                    Err(err) => Err(err),
                }
            };
            let _ = result_tx.send(RegionLoadResult {
                job_id: request.job_id,
                page_idx: request.page_idx,
                target_rect_px: request.source_rect,
                image,
            });
        }
    });
    (request_tx, result_rx, handle)
}

fn decode_page_rgba(page_path: &PathBuf) -> Result<image::RgbaImage, String> {
    image::open(page_path)
        .map_err(|err| tf!("cleaning.region.open_page_error", page_path = page_path.display(), err = err))
        .map(|img| img.to_rgba8())
}

fn build_composited_region_image(
    base: &image::RgbaImage,
    page_path: &Path,
    source_rect: OverlayRectPx,
    source_size: [usize; 2],
    overlay_chunk: Option<egui::ColorImage>,
) -> Result<egui::ColorImage, String> {
    let source_w = source_size[0];
    let source_h = source_size[1];
    if source_w == 0 || source_h == 0 || source_rect.w == 0 || source_rect.h == 0 {
        return Err(t!("cleaning.region.invalid_selection_size_error").to_string());
    }

    let base_w = base.width() as usize;
    let base_h = base.height() as usize;
    if base_w == 0 || base_h == 0 {
        return Err(tf!("cleaning.region.page_empty_size_error", page_path = page_path.display()));
    }

    // Both sizes were checked non-zero above, so the ratio always answers; the error is kept
    // so a future change to its contract cannot turn into a panic here.
    let Some(crop) = layout_rect_to_decoded_rect(source_rect, source_size, [base_w, base_h]) else {
        return Err(t!("cleaning.region.invalid_selection_size_error").to_string());
    };
    let (x0, y0, out_w, out_h) = (crop.x, crop.y, crop.w, crop.h);
    let mut out_rgba = vec![0u8; out_w.saturating_mul(out_h).saturating_mul(4)];
    let src = base.as_raw();
    let src_stride = base_w.saturating_mul(4);
    let crop_x = x0.saturating_mul(4);
    let row_copy_len = out_w.saturating_mul(4);
    for y in 0..out_h {
        let sy = y0 + y;
        let src_row = sy.saturating_mul(src_stride);
        let src_start = src_row.saturating_add(crop_x);
        let src_end = src_start.saturating_add(row_copy_len);
        let dst_row = y.saturating_mul(out_w).saturating_mul(4);
        let dst_end = dst_row.saturating_add(row_copy_len);
        if src_end <= src.len() && dst_end <= out_rgba.len() {
            out_rgba[dst_row..dst_end].copy_from_slice(&src[src_start..src_end]);
        }
    }
    let mut base_chunk = egui::ColorImage::from_rgba_unmultiplied([out_w, out_h], &out_rgba);

    if let Some(overlay_chunk) = overlay_chunk {
        let overlay_chunk = if overlay_chunk.size == base_chunk.size {
            overlay_chunk
        } else {
            resize_color_image_nearest(&overlay_chunk, base_chunk.size)
        };
        composite_source_over(&mut base_chunk, &overlay_chunk);
    }
    Ok(base_chunk)
}

/// Maps a rect in LAYOUT page pixels (the space of a selection's `source_rect`, see
/// `build_selection`) onto the DECODED page, whose size may differ from the layout size.
///
/// The one owner of this ratio: every tool that cuts a canvas selection out of a decoded page
/// goes through here. Each edge is scaled by `decoded / layout` and rounded half away from
/// zero, then clamped to the decoded image. The answer is never empty: an edge pair that
/// rounds onto one column / row keeps one pixel. In the degenerate case where the START
/// rounds onto the far edge (`x == decoded_w` or `y == decoded_h`), that one pixel lies
/// OUTSIDE the image, so a caller that indexes pixels must bounds-check (the region loader's
/// copy skips such a row).
///
/// Returns `None` when any of the two sizes or the rect itself has a zero side.
pub(super) fn layout_rect_to_decoded_rect(rect: OverlayRectPx, layout_size: [usize; 2], decoded_size: [usize; 2]) -> Option<OverlayRectPx> {
    let [layout_w, layout_h] = layout_size;
    let [decoded_w, decoded_h] = decoded_size;
    if layout_w == 0 || layout_h == 0 || decoded_w == 0 || decoded_h == 0 || rect.w == 0 || rect.h == 0 {
        return None;
    }
    // `as f32` / `as isize`: page sides are capped by `ms_raster::page_limits` (65 535 px), so
    // every value here is exact in f32 and in range for isize; the f32 maths is the recorded
    // behaviour of the region loader (pinned by the characterization tests) and stays as is.
    let x0f = rect.x as f32 / layout_w as f32;
    let y0f = rect.y as f32 / layout_h as f32;
    let x1f = (rect.x + rect.w) as f32 / layout_w as f32;
    let y1f = (rect.y + rect.h) as f32 / layout_h as f32;
    let mut x0 = (x0f * decoded_w as f32).round() as isize;
    let mut y0 = (y0f * decoded_h as f32).round() as isize;
    let mut x1 = (x1f * decoded_w as f32).round() as isize;
    let mut y1 = (y1f * decoded_h as f32).round() as isize;
    x0 = x0.clamp(0, decoded_w as isize);
    y0 = y0.clamp(0, decoded_h as isize);
    x1 = x1.clamp(0, decoded_w as isize);
    y1 = y1.clamp(0, decoded_h as isize);
    if x1 <= x0 {
        x1 = (x0 + 1).min(decoded_w as isize);
    }
    if y1 <= y0 {
        y1 = (y0 + 1).min(decoded_h as isize);
    }
    // Clamped to `0..=decoded` above, so the starts are non-negative; the sides are at least 1.
    Some(OverlayRectPx {
        x: x0.unsigned_abs(),
        y: y0.unsigned_abs(),
        w: (x1 - x0).max(1).unsigned_abs(),
        h: (y1 - y0).max(1).unsigned_abs(),
    })
}

fn resize_color_image_nearest(src: &egui::ColorImage, target_size: [usize; 2]) -> egui::ColorImage {
    let target_w = target_size[0].max(1);
    let target_h = target_size[1].max(1);
    let src_w = src.size[0].max(1);
    let src_h = src.size[1].max(1);
    let mut out = egui::ColorImage::filled([target_w, target_h], Color32::TRANSPARENT);
    for y in 0..target_h {
        let sy = ((y as f32 + 0.5) * src_h as f32 / target_h as f32)
            .floor()
            .clamp(0.0, (src_h - 1) as f32) as usize;
        let dst_row = y.saturating_mul(target_w);
        let src_row = sy.saturating_mul(src_w);
        for x in 0..target_w {
            let sx = ((x as f32 + 0.5) * src_w as f32 / target_w as f32)
                .floor()
                .clamp(0.0, (src_w - 1) as f32) as usize;
            let dst_idx = dst_row.saturating_add(x);
            let src_idx = src_row.saturating_add(sx);
            out.pixels[dst_idx] = src.pixels[src_idx];
        }
    }
    out
}

fn composite_source_over(base: &mut egui::ColorImage, overlay: &egui::ColorImage) {
    if base.size != overlay.size {
        return;
    }
    for (dst_px, src_px) in base.pixels.iter_mut().zip(overlay.pixels.iter()) {
        let sa = src_px.a();
        if sa == 0 {
            continue;
        }
        if sa == 255 || dst_px.a() == 0 {
            *dst_px = *src_px;
            continue;
        }
        let [br, bg, bb, ba] = dst_px.to_srgba_unmultiplied();
        let [sr, sg, sb, sa] = src_px.to_srgba_unmultiplied();
        let ba_f = ba as f32 / 255.0;
        let sa_f = sa as f32 / 255.0;
        let out_a = sa_f + ba_f * (1.0 - sa_f);
        if out_a <= f32::EPSILON {
            *dst_px = Color32::TRANSPARENT;
            continue;
        }
        let out_r = (sr as f32 * sa_f + br as f32 * ba_f * (1.0 - sa_f)) / out_a;
        let out_g = (sg as f32 * sa_f + bg as f32 * ba_f * (1.0 - sa_f)) / out_a;
        let out_b = (sb as f32 * sa_f + bb as f32 * ba_f * (1.0 - sa_f)) / out_a;
        *dst_px = Color32::from_rgba_unmultiplied(
            out_r.round().clamp(0.0, 255.0) as u8,
            out_g.round().clamp(0.0, 255.0) as u8,
            out_b.round().clamp(0.0, 255.0) as u8,
            (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
        );
    }
}

/// Copies the clean-overlay pixels of `page_idx` under `scene_rect` into a standalone image.
///
/// `scene_rect` is in scene (== screen) points; it is converted to overlay pixels first, so a
/// rect that maps to an empty region yields `None`, as does a page with no overlay allocated.
/// `pub(super)` so the whole `tools` subtree can reuse it instead of copying it (D10 of
/// `dev-docs/region_edit_v2_plan.md`).
#[must_use]
pub(super) fn capture_overlay_chunk(
    canvas: &CanvasView,
    page_idx: usize,
    scene_rect: Rect,
) -> Option<egui::ColorImage> {
    let overlay = canvas.overlay_image(page_idx)?;
    let overlay_rect = canvas.scene_rect_to_overlay_rect(page_idx, scene_rect)?;
    if overlay_rect.w == 0 || overlay_rect.h == 0 {
        return None;
    }
    Some(extract_overlay_chunk(overlay, overlay_rect))
}

fn source_rect_to_scene_rect(
    page_scene_rect: Rect,
    source_rect: OverlayRectPx,
    source_size: [usize; 2],
) -> Option<Rect> {
    let source_w = source_size[0];
    let source_h = source_size[1];
    if source_w == 0 || source_h == 0 || source_rect.w == 0 || source_rect.h == 0 {
        return None;
    }
    let w = source_w as f32;
    let h = source_h as f32;
    let left = page_scene_rect.left() + page_scene_rect.width() * (source_rect.x as f32 / w);
    let top = page_scene_rect.top() + page_scene_rect.height() * (source_rect.y as f32 / h);
    let right = page_scene_rect.left()
        + page_scene_rect.width() * ((source_rect.x + source_rect.w) as f32 / w);
    let bottom = page_scene_rect.top()
        + page_scene_rect.height() * ((source_rect.y + source_rect.h) as f32 / h);
    let rect = Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom));
    rect.is_positive().then_some(rect)
}

/// The user-facing reason a finished drag produced no rectangle.
///
/// `page_laid_out` says whether the canvas still has a scene rect for the page the drag
/// started on. Without one the drag ended somewhere the tool cannot map to page pixels at all;
/// with one, the rect simply collapsed — the pointer came back to where it started, or the
/// whole drag landed inside a single source pixel.
///
/// Split out of `end_selection` so both messages can be pinned by a test: producing the
/// collapsed-rect case needs a page laid out by `ms-canvas`, whose scene rects a unit test of
/// this crate cannot build. `gesture` is the binding text of the selection gesture the collapsed
/// case tells the user to repeat.
#[must_use]
fn no_selection_reason(page_laid_out: bool, page_idx: usize, gesture: &str) -> String {
    if page_laid_out {
        tf!("cleaning.region.no_rectangle_error", gesture = gesture)
    } else {
        tf!("cleaning.region.page_not_found_error", page_idx = page_idx)
    }
}

fn clamp_scene_pos_to_rect(pos: Pos2, rect: Rect) -> Pos2 {
    egui::pos2(
        pos.x.clamp(rect.left(), rect.right()),
        pos.y.clamp(rect.top(), rect.bottom()),
    )
}

/// A scene (== screen) position as SOURCE PAGE PIXELS of the page drawn at `page_scene_rect`.
///
/// The position is clamped into the page, so the result is always inside
/// `0..=source_w` / `0..=source_h`. `pub(super)` for reuse across the `tools` subtree (D10).
#[must_use]
pub(super) fn scene_pos_to_source_xy(
    scene_pos: Pos2,
    page_scene_rect: Rect,
    source_w: usize,
    source_h: usize,
) -> (i32, i32) {
    let u = ((scene_pos.x - page_scene_rect.left()) / page_scene_rect.width()).clamp(0.0, 1.0);
    let v = ((scene_pos.y - page_scene_rect.top()) / page_scene_rect.height()).clamp(0.0, 1.0);
    let x = (u * source_w as f32).round().clamp(0.0, source_w as f32) as i32;
    let y = (v * source_h as f32).round().clamp(0.0, source_h as f32) as i32;
    (x, y)
}

/// A scene (== screen) position as FRACTIONAL clean-overlay pixels of `page_idx`.
///
/// Unlike `scene_pos_to_source_xy` this one resolves the page rect and the overlay size from
/// `canvas` itself, keeps the sub-pixel part (no rounding), and answers `None` when the page has
/// no scene rect, no overlay, a zero-sized overlay or a degenerate page rect. The position is
/// CLAMPED into the page, so the result is inside `0..=overlay_w` / `0..=overlay_h`.
///
/// Exact inverse of `overlay_pos_to_scene_pos` for any position inside the page.
/// `pub(super)` for reuse across the `tools` subtree (D10).
#[must_use]
pub(super) fn scene_pos_to_overlay_pos(
    canvas: &CanvasView,
    page_idx: usize,
    scene_pos: egui::Pos2,
) -> Option<egui::Pos2> {
    let page_rect = canvas.page_scene_rect(page_idx)?;
    let [overlay_w, overlay_h] = canvas.overlay_size(page_idx)?;
    if overlay_w == 0 || overlay_h == 0 || !page_rect.is_positive() {
        return None;
    }
    let u = ((scene_pos.x - page_rect.left()) / page_rect.width()).clamp(0.0, 1.0);
    let v = ((scene_pos.y - page_rect.top()) / page_rect.height()).clamp(0.0, 1.0);
    Some(egui::pos2(u * overlay_w as f32, v * overlay_h as f32))
}

/// A FRACTIONAL clean-overlay pixel position of `page_idx` as a scene (== screen) position.
///
/// The point version of `overlay_rect_to_scene_rect`, and the exact inverse of
/// `scene_pos_to_overlay_pos`: `overlay_pos` is CLAMPED to the overlay, so a point outside the
/// page comes back pinned to its border rather than off-page — a caller that must distinguish
/// the two has to bounds-check `overlay_pos` itself. `None` when the page has no scene rect, no
/// overlay, a zero-sized overlay or a degenerate page rect.
///
/// The mapping treats an overlay coordinate as a raw pixel INDEX, not a pixel centre.
/// `pub(super)` for reuse across the `tools` subtree (D10).
#[must_use]
pub(super) fn overlay_pos_to_scene_pos(
    canvas: &CanvasView,
    page_idx: usize,
    overlay_pos: [f32; 2],
) -> Option<egui::Pos2> {
    let page_rect = canvas.page_scene_rect(page_idx)?;
    let [overlay_w, overlay_h] = canvas.overlay_size(page_idx)?;
    if overlay_w == 0 || overlay_h == 0 || !page_rect.is_positive() {
        return None;
    }
    let u = (overlay_pos[0] / overlay_w as f32).clamp(0.0, 1.0);
    let v = (overlay_pos[1] / overlay_h as f32).clamp(0.0, 1.0);
    Some(egui::pos2(
        page_rect.left() + page_rect.width() * u,
        page_rect.top() + page_rect.height() * v,
    ))
}

/// A scene (== screen) position as a pixel index of the image drawn into `image_rect`.
///
/// The result is clamped to `0..image_size[i]`, i.e. it is always a valid index, and a
/// degenerate `image_rect` cannot divide by zero. `pub(super)` for reuse across the `tools`
/// subtree (D10).
#[must_use]
pub(super) fn scene_pointer_to_image_px(
    scene_pos: Pos2,
    image_rect: Rect,
    image_size: [usize; 2],
) -> (i32, i32) {
    let image_w = image_size[0].max(1);
    let image_h = image_size[1].max(1);
    let rect_w = image_rect.width().max(f32::EPSILON);
    let rect_h = image_rect.height().max(f32::EPSILON);
    let x = ((scene_pos.x - image_rect.left()) / rect_w * image_w as f32)
        .round()
        .clamp(0.0, (image_w.saturating_sub(1)) as f32) as i32;
    let y = ((scene_pos.y - image_rect.top()) / rect_h * image_h as f32)
        .round()
        .clamp(0.0, (image_h.saturating_sub(1)) as f32) as i32;
    (x, y)
}

fn snap_selection_end(start: i32, end: i32, max: i32, multiple: usize) -> i32 {
    let delta = end - start;
    if delta == 0 {
        return end.clamp(0, max);
    }
    let snapped = ((delta.unsigned_abs() as usize).div_ceil(multiple) * multiple) as i32;
    let mut out = start + delta.signum() * snapped;
    out = out.clamp(0, max);
    if out == start {
        out = (start + delta.signum()).clamp(0, max);
    }
    out
}

fn expand_overlay_rect(rect: OverlayRectPx, w: usize, h: usize, margin: usize) -> OverlayRectPx {
    if w == 0 || h == 0 {
        return rect;
    }
    let x0 = rect.x.saturating_sub(margin);
    let y0 = rect.y.saturating_sub(margin);
    let x1 = rect.x.saturating_add(rect.w).saturating_add(margin).min(w);
    let y1 = rect.y.saturating_add(rect.h).saturating_add(margin).min(h);
    OverlayRectPx {
        x: x0,
        y: y0,
        w: x1.saturating_sub(x0).max(1),
        h: y1.saturating_sub(y0).max(1),
    }
}

/// An overlay-pixel rectangle as a scene (== screen) rect inside `page_scene_rect`.
///
/// `None` when the overlay or the rectangle is empty, or when the mapped rect is degenerate.
/// `pub(super)` for reuse across the `tools` subtree (D10).
#[must_use]
pub(super) fn overlay_rect_to_scene_rect(
    page_scene_rect: Rect,
    overlay_w: usize,
    overlay_h: usize,
    rect: OverlayRectPx,
) -> Option<Rect> {
    if overlay_w == 0 || overlay_h == 0 || rect.w == 0 || rect.h == 0 {
        return None;
    }
    let w = overlay_w as f32;
    let h = overlay_h as f32;
    let left = page_scene_rect.left() + page_scene_rect.width() * (rect.x as f32 / w);
    let top = page_scene_rect.top() + page_scene_rect.height() * (rect.y as f32 / h);
    let right = page_scene_rect.left() + page_scene_rect.width() * ((rect.x + rect.w) as f32 / w);
    let bottom = page_scene_rect.top() + page_scene_rect.height() * ((rect.y + rect.h) as f32 / h);
    let out = Rect::from_min_max(egui::pos2(left, top), egui::pos2(right, bottom));
    out.is_positive().then_some(out)
}

/// Copies the sub-rectangle `rect` out of an already-loaded overlay image.
///
/// `rect` is in overlay pixels and is NOT required to be inside `image`: the part that falls
/// outside is left `Color32::TRANSPARENT`, so the result is always exactly `rect.w * rect.h`
/// pixels. `pub(super)` for reuse across the `tools` subtree — unlike `capture_overlay_chunk`
/// this one takes the image the caller already holds instead of going through `CanvasView`.
#[must_use]
pub(super) fn extract_overlay_chunk(image: &egui::ColorImage, rect: OverlayRectPx) -> egui::ColorImage {
    let mut out = egui::ColorImage::filled([rect.w, rect.h], Color32::TRANSPARENT);
    let src_w = image.size[0].max(1);
    let src_h = image.size[1].max(1);
    if rect.x >= src_w || rect.y >= src_h {
        return out;
    }
    let copy_w = rect.w.min(src_w.saturating_sub(rect.x));
    let copy_h = rect.h.min(src_h.saturating_sub(rect.y));
    for y in 0..copy_h {
        let sy = rect.y.saturating_add(y);
        let src_start = sy.saturating_mul(src_w).saturating_add(rect.x);
        let src_end = src_start.saturating_add(copy_w);
        let dst_start = y.saturating_mul(rect.w);
        let dst_end = dst_start.saturating_add(copy_w);
        if src_end <= image.pixels.len() && dst_end <= out.pixels.len() {
            out.pixels[dst_start..dst_end].copy_from_slice(&image.pixels[src_start..src_end]);
        }
    }
    out
}

/// The clean-overlay pixel solver, shared with the rest of the project.
///
/// Re-exported so the whole `tools` subtree keeps reaching it through `base::` while the maths
/// itself lives in `ms_tools::overlay_pixel`, where the host-neutral patch core's store step
/// can reach it too.
pub(super) use ms_tools::overlay_pixel_for_final_color;

fn mark_scratch_dirty_rect(stroke: &mut ScratchStroke, dirty_overlay: OverlayRectPx) {
    stroke.dirty_rect = Some(match stroke.dirty_rect {
        Some(existing) => union_overlay_rect(existing, dirty_overlay),
        None => dirty_overlay,
    });
    // Before the first draw this is a no-op: that draw uploads every tile anyway.
    if let Some(local) = overlay_rect_to_local_rect(stroke.overlay_rect, dirty_overlay) {
        stroke.preview.mark_dirty(PxRect::new(local.x, local.y, local.w, local.h));
    }
}

fn scratch_preview_texture_options(canvas: &CanvasView) -> TextureOptions {
    if canvas.pixel_sampling_nearest() {
        TextureOptions::NEAREST
    } else {
        CLEANING_PREVIEW_TEXTURE_OPTIONS
    }
}

/// Brings `stroke`'s preview textures up to date (`texture_options`, dirty tiles) and paints them
/// stretched over `scene_rect`; tiles outside the ui's clip rect are skipped. A grid error is
/// logged once by the owner (`TiledImage::sync_logged`) and the stroke then draws no preview.
fn sync_and_paint_scratch_preview(stroke: &mut ScratchStroke, ui: &mut egui::Ui, scene_rect: Rect, texture_options: TextureOptions) {
    stroke.preview.set_options(texture_options);
    let page = stroke.page_idx;
    // Unlimited budget: a stroke's preview must show every painted pixel in the frame it was painted.
    if stroke.preview.sync_logged(ui.ctx(), &stroke.image, &mut UploadBudget::unlimited(), || format!("cleaning: the brush preview of page {page}")).is_some() {
        // `ui.painter()` clips to `ui.clip_rect()`: the cull is the ui's clip rect.
        stroke.preview.paint_fitted_clipped(ui.painter(), scene_rect, Color32::WHITE);
    }
}

fn union_overlay_rect(a: OverlayRectPx, b: OverlayRectPx) -> OverlayRectPx {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = a.x.saturating_add(a.w).max(b.x.saturating_add(b.w));
    let y1 = a.y.saturating_add(a.h).max(b.y.saturating_add(b.h));
    OverlayRectPx {
        x: x0,
        y: y0,
        w: x1.saturating_sub(x0),
        h: y1.saturating_sub(y0),
    }
}

/// The shared soft-dab sampling of the cleaning brushes: strict pixel painting samples pixel
/// centres only (fractional dab centres), otherwise edge pixels get anti-aliased coverage.
fn soft_dab_sampling(strict_pixel_painting: bool) -> SoftDabSampling {
    if strict_pixel_painting { SoftDabSampling::PixelCentres } else { SoftDabSampling::Coverage }
}

fn apply_cleaning_brush_stroke(
    dst: &mut egui::ColorImage,
    base: &egui::ColorImage,
    mask: &[f32],
    color: Color32,
    erase: bool,
    blend_colors: bool,
    local_rect: Option<OverlayRectPx>,
) {
    if dst.size != base.size || dst.pixels.len() != mask.len() || base.pixels.len() != mask.len() {
        return;
    }
    let target = local_rect.unwrap_or(OverlayRectPx {
        x: 0,
        y: 0,
        w: dst.size[0],
        h: dst.size[1],
    });
    let max_x = target.x.saturating_add(target.w).min(dst.size[0]);
    let max_y = target.y.saturating_add(target.h).min(dst.size[1]);
    for y in target.y..max_y {
        let row_off = y.saturating_mul(dst.size[0]);
        for x in target.x..max_x {
            let idx = row_off.saturating_add(x);
            let Some(strength) = mask.get(idx).copied() else {
                continue;
            };
            let Some(base_px) = base.pixels.get(idx).copied() else {
                continue;
            };
            let Some(dst_px) = dst.pixels.get_mut(idx) else {
                continue;
            };
            if strength <= f32::EPSILON {
                *dst_px = base_px;
                continue;
            }
            let mut pixel = base_px;
            apply_cleaning_brush_pixel(&mut pixel, color, strength, erase, blend_colors);
            *dst_px = pixel;
        }
    }
}

fn apply_cleaning_brush_pixel(
    dst: &mut Color32,
    src: Color32,
    strength: f32,
    erase: bool,
    blend_colors: bool,
) {
    let pressure = strength.clamp(0.0, 1.0);
    if pressure <= f32::EPSILON {
        return;
    }

    if erase {
        erase_cleaning_brush_pixel(dst, pressure);
        return;
    }

    if !blend_colors {
        let [src_r, src_g, src_b, src_a] = src.to_srgba_unmultiplied();
        let out_alpha = ((src_a as f32 / 255.0) * pressure * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8;
        *dst = Color32::from_rgba_unmultiplied(src_r, src_g, src_b, out_alpha);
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

fn erase_cleaning_brush_pixel(dst: &mut Color32, pressure: f32) {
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

fn overlay_rect_to_local_rect(
    source_overlay_rect: OverlayRectPx,
    desired_overlay_rect: OverlayRectPx,
) -> Option<OverlayRectPx> {
    let x = desired_overlay_rect.x.checked_sub(source_overlay_rect.x)?;
    let y = desired_overlay_rect.y.checked_sub(source_overlay_rect.y)?;
    Some(OverlayRectPx {
        x,
        y,
        w: desired_overlay_rect
            .w
            .min(source_overlay_rect.w.saturating_sub(x)),
        h: desired_overlay_rect
            .h
            .min(source_overlay_rect.h.saturating_sub(y)),
    })
}

fn extract_local_chunk(
    source: &egui::ColorImage,
    source_overlay_rect: OverlayRectPx,
    desired_overlay_rect: OverlayRectPx,
) -> egui::ColorImage {
    let mut out = egui::ColorImage::filled(
        [desired_overlay_rect.w, desired_overlay_rect.h],
        Color32::TRANSPARENT,
    );
    for y in 0..desired_overlay_rect.h {
        let overlay_y = desired_overlay_rect.y + y;
        let Some(local_y) = overlay_y.checked_sub(source_overlay_rect.y) else {
            continue;
        };
        if local_y >= source_overlay_rect.h {
            continue;
        }
        let src_row = local_y.saturating_mul(source.size[0]);
        let dst_row = y.saturating_mul(desired_overlay_rect.w);
        for x in 0..desired_overlay_rect.w {
            let overlay_x = desired_overlay_rect.x + x;
            let Some(local_x) = overlay_x.checked_sub(source_overlay_rect.x) else {
                continue;
            };
            if local_x >= source_overlay_rect.w {
                continue;
            }
            let src_idx = src_row.saturating_add(local_x);
            let dst_idx = dst_row.saturating_add(x);
            if let (Some(src_px), Some(dst_px)) =
                (source.pixels.get(src_idx), out.pixels.get_mut(dst_idx))
            {
                *dst_px = *src_px;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Per tile of `layer`: the size of every upload queued since the last call (tile order).
    fn queued_tile_sizes(ctx: &egui::Context, layer: &TiledLayer) -> Vec<(usize, [usize; 2])> {
        let mut delta = ctx.tex_manager().write().take_delta();
        let mut sizes = Vec::new();
        if let Some(texture) = layer.image.texture() {
            for index in 0..texture.grid().len() {
                let Some(deltas) = texture.texture(index).and_then(|handle| delta.set.get(&handle.id())) else { continue };
                sizes.extend(deltas.iter().map(|delta| (index, delta.image.size())));
            }
        }
        // No painter applies them here; dropping unapplied deltas is a debug assertion.
        delta.clear();
        sizes
    }

    /// A page-tall selection (500 x 18000, far above the 2048 limit of a headless context) is
    /// uploaded as tiles under the limit; an unchanged image uploads nothing; a replaced image
    /// (`texture_dirty`) re-uploads every tile in place; its removal mask follows the same rule.
    #[test]
    fn a_tall_region_editor_image_and_mask_are_tiled() {
        let ctx = egui::Context::default();
        let cap = ms_widgets::tiled_image::max_texture_side(&ctx);
        let size: [usize; 2] = [500, 18_000];
        let tiles = size[1].div_ceil(EDIT_TILE_SIDE);
        let mut editor = RegionEditorSession {
            page_idx: 0,
            target_rect_px: OverlayRectPx { x: 0, y: 0, w: size[0], h: size[1] },
            image: egui::ColorImage::filled(size, Color32::GRAY),
            texture: TiledLayer::new("cleaning-region-editor-test", REGION_EDITOR_TEXTURE_OPTIONS),
            texture_dirty: true,
            status: None,
            zoom: 1.0,
            scroll_id: 7,
            zoom_drag: ms_canvas::input::ZoomDrag::default(),
        };
        RegionEditToolBase::ensure_region_editor_texture(&mut editor, &ctx);
        let first = queued_tile_sizes(&ctx, &editor.texture);
        assert_eq!(first.len(), tiles);
        assert!(first.iter().all(|(_, tile)| tile[0] <= cap && tile[1] <= cap), "every tile under the {cap} limit");
        RegionEditToolBase::ensure_region_editor_texture(&mut editor, &ctx);
        assert!(queued_tile_sizes(&ctx, &editor.texture).is_empty(), "unchanged: nothing uploaded");
        editor.texture_dirty = true;
        RegionEditToolBase::ensure_region_editor_texture(&mut editor, &ctx);
        assert_eq!(queued_tile_sizes(&ctx, &editor.texture).len(), tiles, "replaced: every tile again");

        let mut state = RegionInpaintEditorState::new(editor.scroll_id, size, false);
        RegionMaskInpaintToolBase::ensure_mask_textures(&mut state, &ctx);
        let mask_uploads = queued_tile_sizes(&ctx, state.mask_texture.tiles());
        assert_eq!(mask_uploads.len(), tiles);
        assert!(mask_uploads.iter().all(|(_, tile)| tile[0] <= cap && tile[1] <= cap));
        assert!(!state.sample_mask_texture.tiles().is_resident(), "no sample mask: no sample tiles");
    }

    fn rect(x: usize, y: usize, w: usize, h: usize) -> OverlayRectPx {
        OverlayRectPx { x, y, w, h }
    }

    /// The REGRESSION half of the diversion: `base.rs` is shared by every region tool, and a
    /// tool that never diverts must reach the loader exactly as it always did.
    #[test]
    fn an_undiverted_selection_still_goes_to_the_region_editor() {
        let mut base = RegionEditToolBase::new("test.undiverted", None);
        assert!(!base.route_finished_selection(2, rect(4, 5, 16, 16), [200, 300]));
        assert!(base.take_diverted_selection().is_none());
        assert!(base.load_error.is_none());
    }

    /// An armed selection must leave NO trace of the ordinary editor path: nothing pending for
    /// the loader (`start_pending_job` returns immediately without a `pending_selection`), no
    /// job id, no error to render, and no editor.
    #[test]
    fn a_diverted_selection_produces_no_load_and_no_editor() {
        let mut base = RegionEditToolBase::new("test.diverted", None);
        base.set_selection_diverted(true);
        assert!(base.route_finished_selection(7, rect(10, 20, 30, 40), [200, 300]));
        assert!(base.pending_selection.is_none());
        assert!(base.pending_job_id.is_none());
        assert!(base.load_error.is_none());
        assert!(!base.has_open_editor());
        // `OverlayRectPx` carries no `PartialEq`, so the fields are compared one by one.
        let taken = base
            .take_diverted_selection()
            .expect("the diverted rect must be waiting for the tool");
        assert_eq!(taken.page_idx, 7);
        let r = taken.source_rect;
        assert_eq!((r.x, r.y, r.w, r.h), (10, 20, 30, 40));
        assert_eq!(taken.source_size, [200, 300], "the layout size the rect is expressed against travels with it");
        // Answered exactly once: the caller owns the rect afterwards.
        assert!(base.take_diverted_selection().is_none());
    }

    /// The size contract is not waived by diverting: a selection the limits refuse is refused
    /// whoever it was going to, and nothing is parked for the tool.
    #[test]
    fn the_size_limits_outrank_the_diversion() {
        let mut base = RegionEditToolBase::new("test.limits", None);
        base.max_selection_area_px2 = 64;
        base.set_selection_diverted(true);
        assert!(base.route_finished_selection(0, rect(0, 0, 100, 100), [200, 300]));
        assert!(base.take_diverted_selection().is_none());
        assert!(base.load_error.is_some());
    }

    /// Turning the diversion off drops an unclaimed rect, and so does cancelling. Both matter:
    /// the rect belongs to whatever armed the diversion, and one that outlived its reason would
    /// be consumed by the next arming.
    #[test]
    fn an_unclaimed_diverted_rect_dies_with_its_reason() {
        let mut base = RegionEditToolBase::new("test.drop", None);
        base.set_selection_diverted(true);
        assert!(base.route_finished_selection(1, rect(1, 1, 8, 8), [200, 300]));
        base.set_selection_diverted(false);
        assert!(base.take_diverted_selection().is_none());

        base.set_selection_diverted(true);
        assert!(base.route_finished_selection(1, rect(1, 1, 8, 8), [200, 300]));
        base.cancel_selection();
        assert!(base.take_diverted_selection().is_none());
    }

    // -----------------------------------------------------------------------------------------
    // Layout -> decoded crop ratio: characterization of the rect `build_composited_region_image`
    // cuts from the decoded page, pinned before the ratio moved into
    // `layout_rect_to_decoded_rect` and kept unchanged.
    // -----------------------------------------------------------------------------------------

    /// A decoded page whose every pixel names its own position: `(x, y, 7, 255)`.
    fn position_coded_page(width: u32, height: u32) -> image::RgbaImage {
        image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([u8::try_from(x).expect("test page < 256 px"), u8::try_from(y).expect("test page < 256 px"), 7, 255])
        })
    }

    /// Asserts that compositing `layout_rect` (in a `layout_size` page) over a position-coded
    /// `decoded_size` page cuts exactly `expected` from it.
    fn assert_composited_crop(layout_size: [usize; 2], decoded_size: [u32; 2], layout_rect: OverlayRectPx, expected: OverlayRectPx) {
        let page = position_coded_page(decoded_size[0], decoded_size[1]);
        let out = build_composited_region_image(&page, Path::new("/home/u/page.png"), layout_rect, layout_size, None)
            .expect("a valid selection composites");
        assert_eq!(out.size, [expected.w, expected.h], "crop size for {layout_rect:?} in {layout_size:?} over {decoded_size:?}");
        for row in 0..expected.h {
            for col in 0..expected.w {
                let want = Color32::from_rgba_unmultiplied(
                    u8::try_from(expected.x + col).expect("test page < 256 px"),
                    u8::try_from(expected.y + row).expect("test page < 256 px"),
                    7,
                    255,
                );
                assert_eq!(out.pixels[row * expected.w + col], want, "pixel ({col}, {row})");
            }
        }
    }

    /// Same layout and decoded size: the crop is the layout rect itself.
    #[test]
    fn the_crop_of_a_same_size_page_is_the_layout_rect() {
        assert_composited_crop([10, 8], [10, 8], rect(2, 3, 4, 2), rect(2, 3, 4, 2));
    }

    /// A decoded page half the layout size: each edge is scaled and rounded half away from zero
    /// (3/20*10 = 1.5 -> 2, 5/16*8 = 2.5 -> 3, 11/16*8 = 5.5 -> 6).
    #[test]
    fn the_crop_of_a_half_size_page_rounds_each_edge() {
        assert_composited_crop([20, 16], [10, 8], rect(3, 5, 7, 6), rect(2, 3, 3, 3));
    }

    /// Odd sizes in both directions (7x5 layout over an 11x9 page).
    #[test]
    fn the_crop_of_odd_sizes_rounds_each_edge() {
        assert_composited_crop([7, 5], [11, 9], rect(1, 1, 3, 2), rect(2, 2, 4, 3));
    }

    /// Both edges rounding onto one decoded column / row still give a one-pixel crop.
    #[test]
    fn a_crop_that_rounds_to_nothing_keeps_one_pixel() {
        assert_composited_crop([100, 100], [10, 10], rect(51, 51, 2, 2), rect(5, 5, 1, 1));
    }

    /// The degenerate far edge: a start that rounds onto the decoded width / height yields a
    /// one-pixel rect AT that edge (outside the image), and the row copy then copies nothing.
    #[test]
    fn a_crop_starting_on_the_far_edge_is_one_transparent_pixel() {
        let page = position_coded_page(1, 1);
        let out = build_composited_region_image(&page, Path::new("/home/u/page.png"), rect(999, 999, 1, 1), [1000, 1000], None)
            .expect("a valid selection composites");
        assert_eq!(out.size, [1, 1]);
        assert_eq!(out.pixels[0], Color32::TRANSPARENT);
    }

    /// The extracted ratio answers the same rects directly, and refuses every zero side.
    #[test]
    fn the_layout_to_decoded_ratio_maps_and_refuses_zero_sides() {
        let mapped = layout_rect_to_decoded_rect(rect(3, 5, 7, 6), [20, 16], [10, 8]).expect("valid sizes map");
        assert_eq!((mapped.x, mapped.y, mapped.w, mapped.h), (2, 3, 3, 3));
        let edge = layout_rect_to_decoded_rect(rect(999, 999, 1, 1), [1000, 1000], [1, 1]).expect("valid sizes map");
        assert_eq!((edge.x, edge.y, edge.w, edge.h), (1, 1, 1, 1), "the documented far-edge case");
        assert!(layout_rect_to_decoded_rect(rect(0, 0, 0, 4), [10, 10], [10, 10]).is_none());
        assert!(layout_rect_to_decoded_rect(rect(0, 0, 4, 4), [0, 10], [10, 10]).is_none());
        assert!(layout_rect_to_decoded_rect(rect(0, 0, 4, 4), [10, 10], [10, 0]).is_none());
    }

    /// One stroke point, as the cleaning tab's stroke driver delivers it.
    fn plain_point() -> StrokePoint {
        StrokePoint { page_idx: 0, scene_pos: Pos2::new(10.0, 10.0), modes: StrokeModes::default() }
    }

    /// THE BUG this guards: a plain drag while a reservation is armed must start the selection.
    /// Armed, the button the user just pressed IS the statement of intent, so the base publishes
    /// `REGION_ARMED` (the plain-drag selection) next to `REGION_SELECT` (the selection-mode drag).
    /// The other half is the REGRESSION guard: un-armed, only `REGION_SELECT` is published, and an
    /// open editor window takes the canvas selection away entirely.
    #[test]
    fn an_armed_reservation_publishes_the_plain_drag_selection() {
        let mut base = RegionEditToolBase::new("test.gate", None);
        assert_eq!(base.input_contexts(), vec![input::REGION_SELECT], "with nothing armed only the selection-mode drag selects");
        base.set_selection_diverted(true);
        assert_eq!(base.input_contexts(), vec![input::REGION_SELECT, input::REGION_ARMED]);
        base.set_selection_diverted(false);
        assert_eq!(base.input_contexts(), vec![input::REGION_SELECT], "letting the reservation go restores the gate");
    }

    /// The hint must name the gesture the tool ACTUALLY accepts in that state, from the current
    /// bindings — a hint naming a gesture the tool refuses is what sent the user to drag with
    /// nothing happening.
    #[test]
    fn the_hint_names_the_gesture_that_is_actually_accepted() {
        let _guard = locale_guard();
        let labels = Arc::new(CleaningLabels::from_registry(&crate::input::test_support::registry()));
        let mut base = RegionEditToolBase::new("test.hint", None);
        base.set_input_labels(&labels);
        assert_eq!(base.selection_hint(), tf!("cleaning.region.select_gesture_hint", gesture = labels.select_rect));
        assert!(base.selection_hint().contains("Shift+LMB drag"), "{}", base.selection_hint());
        base.set_selection_diverted(true);
        let armed = base.selection_hint();
        assert_eq!(armed, tf!("cleaning.region.select_armed_gesture_hint", armed = labels.select_rect_armed, gesture = labels.select_rect));
        assert!(armed.contains("LMB drag") && armed.contains("Shift+LMB drag"), "{armed}");
        base.set_selection_diverted(false);
        assert_ne!(base.selection_hint(), armed);
    }

    /// A finished drag that produced NO rectangle is REFUSED WITH A REASON, never dropped in
    /// silence — that silence is how a selection could do nothing at all with no trace.
    ///
    /// Driven through the real `begin_selection` -> `end_selection` pair on a real
    /// `CanvasView`, which is the path no test used to enter (every diversion test starts at
    /// `park_diverted_selection`, i.e. after the rect already exists).
    #[test]
    fn a_drag_that_produces_no_rectangle_is_refused_with_a_reason() {
        let _guard = locale_guard();
        let canvas = CanvasView::default();
        let mut base = RegionEditToolBase::new("test.empty", None);
        base.set_selection_diverted(true);

        base.begin_selection(&canvas, plain_point());
        base.end_selection(&canvas);

        assert!(
            base.take_diverted_selection().is_none(),
            "no rectangle means nothing to park"
        );
        let refusal = base
            .take_selection_refusal()
            .expect("a drag that produced nothing must say so");
        assert!(!refusal.is_empty());
        assert_eq!(
            base.load_error.as_deref(),
            Some(refusal.as_str()),
            "the tool's own dock body keeps the same reason"
        );
        assert!(
            base.take_selection_refusal().is_none(),
            "the refusal is a one-shot: it is answered once and owned by the caller"
        );
    }

    /// Both reasons a drag can produce no rectangle are distinct, non-empty sentences.
    ///
    /// The COLLAPSED-rect case cannot be reached through `end_selection` from this crate: it
    /// needs a page with a laid-out scene rect, and `CanvasSceneState::page_rects` is private
    /// to `ms-canvas`. `no_selection_reason` is the whole decision `end_selection` makes, so it
    /// is pinned here directly instead of being stubbed through a seam.
    #[test]
    fn a_collapsed_rect_and_a_missing_page_read_differently() {
        let _guard = locale_guard();
        let collapsed = no_selection_reason(true, 4, "LMB drag");
        let missing = no_selection_reason(false, 4, "LMB drag");
        assert!(!collapsed.is_empty() && !missing.is_empty());
        assert_ne!(collapsed, missing);
        assert_eq!(collapsed, tf!("cleaning.region.no_rectangle_error", gesture = "LMB drag"));
        assert!(collapsed.contains("LMB drag"), "the reason names the gesture to repeat: {collapsed}");
    }

    /// A selection the size limits refuse must ALSO reach a diverting tool: the region base's
    /// own dock body is not the surface such a tool draws the user's attention onto.
    #[test]
    fn a_refused_size_limit_reaches_a_diverting_tool_too() {
        let mut base = RegionEditToolBase::new("test.limit-refusal", None);
        base.max_selection_area_px2 = 64;
        base.set_selection_diverted(true);
        assert!(base.route_finished_selection(0, rect(0, 0, 100, 100), [200, 300]));
        let refusal = base
            .take_selection_refusal()
            .expect("a refused size must be drainable by the owning tool");
        assert_eq!(base.load_error.as_deref(), Some(refusal.as_str()));
    }

    /// A one-pixel scratch stroke of `page_idx`, as `begin_scratch_stroke` would cut it.
    fn test_stroke(page_idx: usize) -> ScratchStroke {
        ScratchStroke::new(page_idx, rect(0, 0, 1, 1), egui::ColorImage::filled([1, 1], Color32::TRANSPARENT))
    }

    // -----------------------------------------------------------------------------------------
    // Scratch preview: characterization of the tiled preview upload and paint, written against
    // the private 1024-px tiler before it moved onto `ms_widgets::tiled_image` and kept unchanged.
    // Uploads are observed as texture deltas, draws as the frame's textured meshes, both on a
    // windowless `egui::Context`.
    // -----------------------------------------------------------------------------------------

    const PROBE_SCREEN: Rect = Rect { min: Pos2::ZERO, max: Pos2 { x: 2000.0, y: 2000.0 } };

    /// One uploaded image: whole-texture size, nearest sampling, FNV-1a hash of its pixels.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    struct UploadProbe {
        size: [usize; 2],
        nearest: bool,
        pixels: u64,
    }

    /// One textured quad of a frame: its texture, screen rect and uv rect as bits, and tint.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct DrawProbe {
        texture: egui::TextureId,
        rect: [u32; 4],
        uv: [u32; 4],
        tint: Color32,
    }

    fn pixels_hash(image: &egui::ColorImage) -> u64 {
        image.pixels.iter().flat_map(|px| px.to_array()).fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    }

    fn rect_bits(rect: Rect) -> [u32; 4] {
        [rect.min.x.to_bits(), rect.min.y.to_bits(), rect.max.x.to_bits(), rect.max.y.to_bits()]
    }

    /// Runs one frame (backend limit 2048) and returns its whole-texture uploads (font atlas
    /// excluded, sorted by id) and its textured meshes in paint order. Deltas are discarded.
    fn probe_frame(ctx: &egui::Context, mut run: impl FnMut(&mut egui::Ui)) -> (Vec<(egui::TextureId, UploadProbe)>, Vec<DrawProbe>) {
        let input = egui::RawInput { screen_rect: Some(PROBE_SCREEN), max_texture_side: Some(2048), ..Default::default() };
        let mut output = ctx.run_ui(input, |ui| run(ui));
        let mut uploads: Vec<_> = output
            .textures_delta
            .set
            .iter()
            .filter(|(id, _)| **id != egui::TextureId::default())
            .flat_map(|(id, deltas)| {
                deltas.iter().map(move |delta| {
                    assert!(delta.pos.is_none(), "the preview uploads whole tiles only");
                    let egui::ImageData::Color(image) = &delta.image;
                    (*id, UploadProbe { size: image.size, nearest: delta.options == TextureOptions::NEAREST, pixels: pixels_hash(image) })
                })
            })
            .collect();
        uploads.sort_by_key(|(id, _)| *id);
        output.textures_delta.clear();
        let draws = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Mesh(mesh) if mesh.texture_id != egui::TextureId::default() => {
                    let positions: Vec<Pos2> = mesh.vertices.iter().map(|v| v.pos).collect();
                    let uvs: Vec<Pos2> = mesh.vertices.iter().map(|v| v.uv).collect();
                    let tint = mesh.vertices.first().map_or(Color32::TRANSPARENT, |v| v.color);
                    Some(DrawProbe { texture: mesh.texture_id, rect: rect_bits(Rect::from_points(&positions)), uv: rect_bits(Rect::from_points(&uvs)), tint })
                }
                _ => None,
            })
            .collect();
        (uploads, draws)
    }

    /// A deterministic, non-uniform test image.
    fn probe_image(size: [usize; 2], seed: u8) -> egui::ColorImage {
        let mut image = egui::ColorImage::filled(size, Color32::TRANSPARENT);
        for (index, px) in image.pixels.iter_mut().enumerate() {
            let (x, y) = (index % size[0], index / size[0]);
            let r = u8::try_from(x % 251).unwrap_or(u8::MAX);
            let g = u8::try_from(y % 241).unwrap_or(u8::MAX);
            *px = Color32::from_rgba_premultiplied(r.min(200), g.min(200), seed, 200);
        }
        image
    }

    /// Verbatim copy of the old private tiler's tile crop: the oracle of a tile's pixels.
    fn build_local_tile_image(
        source: &egui::ColorImage,
        origin_x: usize,
        origin_y: usize,
        width: usize,
        height: usize,
    ) -> egui::ColorImage {
        let mut out = egui::ColorImage::filled([width, height], Color32::TRANSPARENT);
        for y in 0..height {
            let src_y = origin_y.saturating_add(y);
            let src_row = src_y.saturating_mul(source.size[0]);
            let dst_row = y.saturating_mul(width);
            for x in 0..width {
                let src_x = origin_x.saturating_add(x);
                let src_idx = src_row.saturating_add(src_x);
                let dst_idx = dst_row.saturating_add(x);
                if let (Some(src_px), Some(dst_px)) =
                    (source.pixels.get(src_idx), out.pixels.get_mut(dst_idx))
                {
                    *dst_px = *src_px;
                }
            }
        }
        out
    }

    /// The pixels the preview tile at `(x, y, w, h)` (stroke-local) must carry.
    fn expected_tile(image: &egui::ColorImage, x: usize, y: usize, w: usize, h: usize, nearest: bool) -> UploadProbe {
        UploadProbe { size: [w, h], nearest, pixels: pixels_hash(&build_local_tile_image(image, x, y, w, h)) }
    }

    /// The 1500x1100 preview's four 1024-px tiles, row-major, as `(x, y, w, h)`.
    const PROBE_TILES: [(usize, usize, usize, usize); 4] = [(0, 0, 1024, 1024), (1024, 0, 476, 1024), (0, 1024, 1024, 76), (1024, 1024, 476, 76)];

    /// Verbatim oracle of the old `paint_scratch_tiles` destination rect of a tile (its `as f32`
    /// casts are exact here: every value is below 2^24).
    fn expected_tile_rect(scene_rect: Rect, size: [usize; 2], tile: (usize, usize, usize, usize)) -> [u32; 4] {
        let (src_w, src_h) = (size[0] as f32, size[1] as f32);
        let (ox, oy, tw, th) = (tile.0 as f32, tile.1 as f32, tile.2 as f32, tile.3 as f32);
        rect_bits(Rect::from_min_size(
            egui::pos2(scene_rect.left() + scene_rect.width() * (ox / src_w), scene_rect.top() + scene_rect.height() * (oy / src_h)),
            egui::vec2(scene_rect.width() * (tw / src_w), scene_rect.height() * (th / src_h)),
        ))
    }

    fn probe_stroke() -> ScratchStroke {
        ScratchStroke::new(0, rect(100, 50, 1500, 1100), probe_image([1500, 1100], 7))
    }

    /// The first draw uploads every tile once, with exactly its pixels, and paints each one,
    /// row-major, stretched over its share of the scene rect; a second draw uploads nothing.
    #[test]
    fn the_scratch_preview_uploads_every_tile_once_and_paints_fitted_rects() {
        let ctx = egui::Context::default();
        let mut stroke = probe_stroke();
        let scene_rect = Rect::from_min_size(Pos2::new(10.5, 20.25), egui::vec2(1125.0, 825.0));
        let (uploads, draws) = probe_frame(&ctx, |ui| sync_and_paint_scratch_preview(&mut stroke, ui, scene_rect, TextureOptions::LINEAR));
        let mut contents: Vec<UploadProbe> = uploads.iter().map(|(_, probe)| *probe).collect();
        contents.sort();
        let mut expected: Vec<UploadProbe> = PROBE_TILES.iter().map(|&(x, y, w, h)| expected_tile(&stroke.image, x, y, w, h, false)).collect();
        expected.sort();
        assert_eq!(contents, expected, "every tile uploaded once with its own pixels");
        let by_id: std::collections::HashMap<egui::TextureId, UploadProbe> = uploads.into_iter().collect();
        assert_eq!(draws.len(), 4);
        for (draw, &tile) in draws.iter().zip(&PROBE_TILES) {
            assert_eq!(by_id.get(&draw.texture), Some(&expected_tile(&stroke.image, tile.0, tile.1, tile.2, tile.3, false)), "row-major draw order");
            assert_eq!(draw.rect, expected_tile_rect(scene_rect, [1500, 1100], tile));
            assert_eq!(draw.uv, rect_bits(Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))));
            assert_eq!(draw.tint, Color32::WHITE);
        }
        let (again, redraws) = probe_frame(&ctx, |ui| sync_and_paint_scratch_preview(&mut stroke, ui, scene_rect, TextureOptions::LINEAR));
        assert!(again.is_empty(), "nothing is re-uploaded without a change");
        assert_eq!(redraws, draws);
    }

    /// A painted rect re-uploads exactly the tiles it touches, whole and in place (same texture
    /// ids), with the new pixels; a sampling switch re-uploads every tile in place.
    #[test]
    fn a_dirty_rect_reuploads_only_the_touched_tiles_in_place() {
        let ctx = egui::Context::default();
        let mut stroke = probe_stroke();
        let scene_rect = Rect::from_min_size(Pos2::new(0.0, 0.0), egui::vec2(1500.0, 1100.0));
        let (first, _) = probe_frame(&ctx, |ui| sync_and_paint_scratch_preview(&mut stroke, ui, scene_rect, TextureOptions::LINEAR));
        let ids: Vec<egui::TextureId> = first.iter().map(|(id, _)| *id).collect();
        // Stroke-local rects: one across the tile 0 / tile 1 border, one inside tile 3.
        for (x0, y0, w, h) in [(1020, 10, 8, 4), (1100, 1050, 10, 10)] {
            for y in y0..y0 + h {
                for x in x0..x0 + w {
                    stroke.image.pixels[y * 1500 + x] = Color32::from_rgba_premultiplied(1, 2, 3, 4);
                }
            }
            mark_scratch_dirty_rect(&mut stroke, rect(100 + x0, 50 + y0, w, h));
        }
        let (dirty, draws) = probe_frame(&ctx, |ui| sync_and_paint_scratch_preview(&mut stroke, ui, scene_rect, TextureOptions::LINEAR));
        let mut contents: Vec<UploadProbe> = dirty.iter().map(|(_, probe)| *probe).collect();
        contents.sort();
        let mut expected: Vec<UploadProbe> =
            [0, 1, 3].iter().map(|&i| PROBE_TILES[i]).map(|(x, y, w, h)| expected_tile(&stroke.image, x, y, w, h, false)).collect();
        expected.sort();
        assert_eq!(contents, expected, "tiles 0, 1 and 3 re-uploaded whole with the painted pixels");
        assert!(dirty.iter().all(|(id, _)| ids.contains(id)), "re-uploads land in the existing textures");
        assert_eq!(draws.len(), 4);
        let union = stroke.dirty_rect.map(|r| (r.x, r.y, r.w, r.h));
        assert_eq!(union, Some((1120, 60, 90, 1050)), "the commit rect is the union of the painted rects");

        let (nearest, _) = probe_frame(&ctx, |ui| sync_and_paint_scratch_preview(&mut stroke, ui, scene_rect, TextureOptions::NEAREST));
        assert_eq!(nearest.len(), 4, "a sampling switch re-uploads every tile");
        assert!(nearest.iter().all(|(id, probe)| ids.contains(id) && probe.nearest));
    }

    /// Named delta of the move onto `ms_widgets::tiled_image`: tiles outside the ui's clip rect
    /// are no longer drawn (the private tiler drew every tile); the visible ones are unchanged.
    #[test]
    fn the_scratch_preview_skips_tiles_outside_the_clip_rect() {
        let ctx = egui::Context::default();
        let mut stroke = probe_stroke();
        // 1:1 at x = 1200: the right column (x >= 2224) lies past the 2000-px screen.
        let scene_rect = Rect::from_min_size(Pos2::new(1200.0, 0.0), egui::vec2(1500.0, 1100.0));
        let (uploads, draws) = probe_frame(&ctx, |ui| sync_and_paint_scratch_preview(&mut stroke, ui, scene_rect, TextureOptions::LINEAR));
        assert_eq!(uploads.len(), 4, "every tile is still uploaded");
        let rects: Vec<[u32; 4]> = draws.iter().map(|draw| draw.rect).collect();
        assert_eq!(rects, vec![expected_tile_rect(scene_rect, [1500, 1100], PROBE_TILES[0]), expected_tile_rect(scene_rect, [1500, 1100], PROBE_TILES[2])]);
    }

    fn retiring(page_idx: usize, overlay_generation: u64) -> RetiringPreview<ScratchStroke> {
        RetiringPreview { preview: test_stroke(page_idx), page_idx, overlay_generation }
    }

    fn facts(overlay_generation: u64, settled: bool) -> RetiringPageFacts {
        RetiringPageFacts { overlay_generation, settled }
    }

    /// THE BUG this guards (S-096): a committed stroke's preview must keep standing in for its
    /// page while the canvas is still uploading the committed pixels, and go exactly when the
    /// page settled — earlier is a blank or stale frame, never is a stale preview.
    #[test]
    fn a_retiring_preview_is_held_until_its_page_settles() {
        let mut slot = Some(retiring(3, 7));
        assert!(release_retiring_preview(&mut slot, |page_idx| {
            assert_eq!(page_idx, 3, "the facts are read for the preview's own page");
            facts(7, false)
        }));
        assert!(slot.is_some(), "unsettled and unchanged: the preview still stands in");
        assert!(!release_retiring_preview(&mut slot, |_| facts(7, true)));
        assert!(slot.is_none(), "settled: the canvas shows the committed pixels itself");
        assert!(!release_retiring_preview(&mut slot, |_| facts(7, false)), "nothing retiring, nothing to wait for");
    }

    /// An undo / redo or another writer changed the page after the commit: the preview shows
    /// pixels that are no longer the overlay, so it goes at once, settled or not.
    #[test]
    fn a_retiring_preview_goes_at_once_when_its_page_changed_after_the_commit() {
        let mut slot = Some(retiring(0, 7));
        assert!(!release_retiring_preview(&mut slot, |_| facts(8, false)));
        assert!(slot.is_none());
    }

    /// A new stroke on the retiring page replaces the preview (its base already holds the
    /// committed pixels; both drawn would composite the stroke twice); on another page both stay,
    /// and both pages are suppressed.
    #[test]
    fn a_new_stroke_replaces_a_retiring_preview_of_its_own_page_only() {
        let mut brush = BrushToolBase { retiring: Some(retiring(1, 4)), ..BrushToolBase::default() };
        brush.install_scratch(test_stroke(2));
        assert!(brush.retiring.is_some(), "a preview of another page keeps retiring");
        assert_eq!(brush.preview_pages(), vec![2, 1]);

        brush.cancel_scratch_stroke();
        brush.install_scratch(test_stroke(1));
        assert!(brush.retiring.is_none(), "the same page's preview is replaced by the new scratch");
        assert_eq!(brush.preview_pages(), vec![1]);
    }

    /// Cancelling a scratch leaves a retiring preview alone; deactivating the tool drops it, since
    /// an inactive tool is never asked to release it.
    #[test]
    fn deactivation_drops_the_retiring_preview_and_a_cancel_does_not() {
        let mut brush = BrushToolBase { retiring: Some(retiring(0, 1)), ..BrushToolBase::default() };
        brush.install_scratch(test_stroke(5));
        brush.cancel_scratch_stroke();
        assert_eq!(brush.preview_pages(), vec![0]);
        brush.drop_retiring_preview();
        assert!(brush.preview_pages().is_empty());
    }

    /// A commit that writes nothing (no scratch, nothing painted, no laid-out page) leaves the
    /// overlay unchanged, so nothing may retire and nothing stays suppressed.
    #[test]
    fn a_commit_that_wrote_nothing_leaves_no_retiring_preview() {
        let mut canvas = CanvasView::default();
        let mut brush = BrushToolBase::default();
        assert_eq!(brush.commit_scratch_stroke(&mut canvas), None);
        brush.install_scratch(test_stroke(0));
        assert_eq!(brush.commit_scratch_stroke(&mut canvas), None, "nothing was painted");
        assert!(brush.retiring.is_none() && brush.scratch.is_none());
        assert!(brush.preview_pages().is_empty());
    }

    /// On a page the canvas never drew, waiting is pointless: the facts read from a real canvas
    /// release a preview right away instead of stranding it.
    #[test]
    fn a_preview_of_a_page_the_canvas_never_drew_is_released() {
        let canvas = CanvasView::default();
        assert_eq!(RetiringPageFacts::of(&canvas, 4), facts(0, true));
        let mut slot = Some(RetiringPreview::after_commit(&canvas, 4, test_stroke(4)));
        assert!(!release_retiring_preview(&mut slot, |page_idx| RetiringPageFacts::of(&canvas, page_idx)));
        assert!(slot.is_none());
    }

    #[test]
    fn preview_pages_lists_each_page_once() {
        assert!(preview_pages(None, None).is_empty());
        assert_eq!(preview_pages(Some(1), None), vec![1]);
        assert_eq!(preview_pages(None, Some(2)), vec![2]);
        assert_eq!(preview_pages(Some(3), Some(3)), vec![3]);
        assert_eq!(preview_pages(Some(3), Some(4)), vec![3, 4]);
    }

    /// Installs the embedded English catalog for the tests that compare localized text.
    /// Serialized on the process-global locale lock, like every other locale-sensitive test
    /// in this crate.
    fn locale_guard() -> std::sync::MutexGuard<'static, ()> {
        let guard = ms_config::locale_store::GLOBAL_LOCALE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tag = ms_i18n::LocaleTag::parse("en").expect("the `en` tag parses");
        ms_i18n::set_locale(&tag).expect("the embedded English catalog installs");
        guard
    }
}
