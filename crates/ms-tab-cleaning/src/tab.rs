/*
FILE HEADER (tabs/cleaning/tab.rs)
- Назначение: состояние вкладки Cleaning и координация `CanvasView` + активного cleaning-инструмента.
- Ключевые поля `CleaningTabState`:
  - `canvas`: холст с overlay-слоями клина. The Cleaning tab has NO bottom-hint (the canvas
    `bottom_hint` stays `None`, so the overlay is not drawn) and does not persist a collapsed flag.
  - `tools` / `active_tool_idx`: набор инструментов и выбранный инструмент.
  - `strokes`: the stroke driver (`crate::canvas_input`) that turns this frame's canvas-wide
    claim (a mouse drag or a finger long-press drag alike) into the active tool's stroke calls.
  - `labels`: the binding-text cache the tool hints are built from (`crate::input`).
  - `panel_rects`: прямоугольники панелей ДОКА, нарисованных в этом кадре (добавляются в список
    после `canvas.draw`); tools cut them out of the viewport. Input occlusion is the router's
    (a dock panel is not the canvas view). Своих плавающих окон у вкладки больше нет.
  - `text_mask_model`: shared-модель маски текста для mask-layer overlay в cleaning-canvas.
  - `quick_text_mask_panel_open`: видимость вкладки дока «Быстрый клин найденного текста».
    Единственный источник истины: он же гейтит оверлей текстовой маски на холсте.
  - `text_mask_textures`: tile-кэш текстовой маски для оверлея в cleaning-canvas with LRU metadata
    for memory-pressure eviction; each page is a `ms_widgets::tiled_image::TiledImage` (tile side
    capped at the backend's `max_texture_side`), never a private tiler.
  - `text_mask_load_*`: асинхронная подзагрузка масок из `text_detection`, если в shared-модели ещё нет данных.
- `quick_clean_*`: состояние быстрого клина по маске текста (UI-параметры, фоновые job-события, прогресс).
- `overlays_model`: shared clean-overlay model; committed edits land there and use its diff-based undo/redo history.
- `clean_folder_status`: the «Клин» tab's clean-folder status area (`clean_status.rs`): worker scan of
  the clean folders, rescanned on the first draw, on every entry into the tab and on
  `request_orphan_clean_rescan` (the app calls it after a successful save), plus session-only dismissals.
- Ключевые методы:
  - `draw`: кадр вкладки (гейты input, рендер canvas, UI панелей, overlay UI инструмента);
    все входы кадра приходят одним `CleaningDrawParams`, среди них `panel_dock` — состояние
    панельного дока, которым владеет приложение и которое одалживается на кадр.
  - `draw_canvas_overlay_top_left` (in `CleaningHooks`): the ONE place this program tab runs the
    dock. It declares «Лента» through `canvas::declare_ribbon_tab` plus SIX tabs of its own —
    «Клин» (`CLEANING_CLEAN_TAB`), «Инструменты клина» (`CLEANING_TOOLS_TAB`), «Выбранный
    инструмент» (`CLEANING_ACTIVE_TOOL_TAB`), «Быстрый клин найденного текста»
    (`CLEANING_QUICK_CLEAN_TAB`, visible while `quick_text_mask_panel_open`), «Редактор области»
    (`CLEANING_AREA_EDITOR_TAB`, visible while the active tool's `CleaningTool::wants_main_panel`)
    and «Библиотека знаков» (`CLEANING_WATERMARK_LIBRARY_TAB`, visible while the active tool's
    `CleaningTool::wants_library_panel`). The default arrangement is this tab's own
    (`cleaning_default_dock_layout`).
  - `draw_clean_tab_body` / `draw_tools_tab_body` / `draw_active_tool_tab_body` /
    `draw_quick_clean_tab_body` / `draw_area_editor_tab_body` (+ its pinned
    `draw_area_editor_tab_top` / `draw_area_editor_tab_bottom`) /
    `draw_watermark_library_tab_body`: the bodies of those six tabs. Всё, что требует `&mut CleaningTabState`
    (правки оверлея, запуск фоновых job-ов, смена инструмента), они не делают сами — идут внутри
    `canvas.draw` — а выставляют флаги `CleaningDockOut`, которые `apply_dock_out` применяет уже
    после `canvas.draw` в том же порядке, в каком это делали снесённые плавающие поверхности.
  - `draw_canvas_overlay_on_page` (in `CleaningHooks`): forwards each drawn page to the active
    tool's `CleaningTool::draw_page_marks` (`draw_active_tool_page_marks`); no other tool paints there.
  - `canvas_scrollbar_marks` (in `CleaningHooks`): the active tool's `CleaningTool::scrollbar_marks`
    (`active_tool_scrollbar_marks`), mapped to content space as thin stripes (`tool_scroll_mark`).
  - `CleaningTabState::default` creates the tab's `WatermarkDetections` and `WatermarkRemovals`
    stores and hands them to the tools that use them (`watermark_detections.rs`, `watermark_removals.rs`).
  - `active_cursor_occluder`: вычисляет scene-область активного курсора кисти для скрытия on_top/aside пузырей.
  - `start_text_mask_load_job_if_needed/poll_text_mask_load_job`: фоновые загрузка и применение масок.
  - `poll_background_jobs`: the `StudioTab::poll_background` body — the text-mask load and quick
    text clean polls, run every frame whatever tab is active.
  - `start_quick_text_clean_job/poll_quick_text_clean_job`: многопоточная обработка страниц по маске текста
    с прогрессом и применением patch-ов в `CleanOverlaysModel`; pixel-level autoclean algorithm lives in
    `autoclean.rs`.
  - `apply_history_commands`: `cleaning.clean.undo` / `redo` (declared actions) для committed
    overlay-дельт из shared history.
  - `drive_strokes`: the claimed canvas gesture -> the active tool (`canvas_input::StrokeDriver`).
  - `canvas` / `canvas_mut`: the tab's `CanvasView`, through which `StudioApp` syncs the shared
    viewport and page (`src/studio/view_sync.rs`) and reads the page window / pixel inspection.
- Input (English): the tab reads NO key, modifier or wheel. Every binding is a declared action
  (`crate::input`); the tab publishes the canvas' and the active tool's contexts
  (`StudioTab::input_contexts`), applies the history commands and the tool's `apply_input` before
  `canvas.draw`, drives strokes from the canvas claim after it, and hands the frame to the tool's
  `draw_overlay_ui`. Stroke points are screen positions, so the page must not move under a
  running stroke: the canvas locks its zoom and wheel scrolling itself while any claim of ours
  runs on its view, and keeps its capture `Area` down while `view.pan` is held, so Space+drag
  pans (the stroke driver ignores claims meanwhile).
*/
use super::autoclean::{autoclean_page, AutocleanInputError, UnevenBackgroundTool};
use super::clean_status::{draw_clean_status, CleanFolderStatus, CleanStatusDismiss, CleanStatusView};
use super::canvas_input::{StrokeDriver, StrokeEvent, claim_sample};
use super::input::{self as cleaning_input, CleaningLabels, CleaningLabelsCache, StrokeModes};
use super::text_mask_storage::read_stored_text_mask;
use super::tools::{
    ai_api_editor_tool, ai_editor_tool, CleaningCursorOccluder, CleaningTool,
    FluxFillInpaintTool, GradientFillTool, PatchTool, StampTool,
    StrokePoint, TextureSynthesisInpaintTool, ToolScrollMark, WatermarkTemplatesTool,
    ZamazkaTool,
};
use super::watermark_detections::WatermarkDetections;
use super::watermark_removals::WatermarkRemovals;
use ms_models::page_view::{PageImageInfo, PageTexture};
use ms_canvas::{
    self, CanvasDrawParams, CanvasHooks, CanvasScrollbarContext, CanvasUiStatus, CanvasView,
    SourceTextureUploadBudget,
};
use ms_memory::{
    CacheEvictionReport, CacheEvictionRequest, CacheReloadCost, CacheResourceInfo,
    CacheResourceKind, select_eviction_candidates,
};
use ms_models::bubbles_model::BubblesModel;
use ms_models::clean_overlays_model::CleanOverlaysModel;
use ms_models::SessionCapabilities;
use ms_models::text_mask_model::TextMaskModel;
use ms_project::ProjectData;
use ms_config::app_tab::AppTab;
use ms_input::{ContextId, InputFrame, InputRegistry, view};
use ms_local_ai::backend_health::AiBackendHealthSnapshot;
use ms_widgets::panel_dock::{
    DockArea, DockEdge, DockLayout, HostId, PanelAnchor, PanelDock, PanelDockState, PanelId,
    PanelNode, TabId,
};
use ms_widgets::tiled_image::{EDIT_TILE_SIDE, PxRect, TileContent, TileGrid, TiledImage, UploadBudget};
use ms_widgets::{AiButton, AiCaps, AiRequirement, ScrollMark, ScrollSpan, WheelComboBox, WheelSlider};
use eframe::egui;
use egui::{Color32, Pos2, Rect, Vec2};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use ms_thread as thread;

const STROKE_OVERLAY_UPLOAD_MIN_INTERVAL_S: f64 = 1.0 / 30.0;
const TEXT_MASK_VISUAL_ALPHA_MAX: u8 = 96;

// Dock tabs of the «Клининг» program tab. Every id is a stable, non-localised
// literal: it is the identity the persisted layout and every egui id of the
// owning panel derive from (`dev-docs/i18n_exclusions.md` §A9).
/// «Клин» — clean-layer visibility, the clear-layer action and the quick-clean
/// entry point. Clean edits have no save button of their own: they are autosaved to
/// the chapter's unsaved session and committed by «Сохранить проект».
const CLEANING_CLEAN_TAB: TabId = TabId::new("cleaning.clean");
/// «Инструменты клина» — the tool picker alone.
const CLEANING_TOOLS_TAB: TabId = TabId::new("cleaning.tools");
/// «Выбранный инструмент» — the active tool's own UI (`CleaningTool::draw_ui`).
const CLEANING_ACTIVE_TOOL_TAB: TabId = TabId::new("cleaning.active_tool");
/// «Быстрый клин найденного текста» — the quick-clean parameters, its two run
/// buttons and its progress. Shown only while `quick_text_mask_panel_open`.
const CLEANING_QUICK_CLEAN_TAB: TabId = TabId::new("cleaning.quick_clean");
/// «Редактор области» — the main interface of a tool that edits a region ON the
/// canvas (`CleaningTool::draw_main_panel`). Shown only while the active tool asks
/// for it through `CleaningTool::wants_main_panel`.
const CLEANING_AREA_EDITOR_TAB: TabId = TabId::new("cleaning.area_editor");
/// «Библиотека знаков» — the second tool-owned panel
/// (`CleaningTool::draw_library_panel`). Shown only while the active tool asks for it
/// through `CleaningTool::wants_library_panel` (the «Водяные знаки» tool, while active). The
/// id is a persisted layout key (users' saved layouts keep the slot).
const CLEANING_WATERMARK_LIBRARY_TAB: TabId = TabId::new("cleaning.watermark_library");

/// Runtime marker painted on the badge of every Torch-backed tool button. A
/// runtime NAME rather than prose, so it stays a literal
/// (`dev-docs/i18n_exclusions.md` §A10).
const CLEANING_AI_TOOL_MARKER: &str = "Torch";

/// Runtime marker of a tool that runs on PyTorch OR Stable-Diffusion.cpp (the AI region
/// editor). Runtime NAMES, a literal for the same reason as [`CLEANING_AI_TOOL_MARKER`].
const CLEANING_AI_TOOL_MARKER_TORCH_OR_SDCPP: &str = "Torch / SD.cpp";

/// Runtime marker of a tool that runs on Stable-Diffusion.cpp only (same literal rule).
const CLEANING_AI_TOOL_MARKER_SDCPP: &str = "SD.cpp";

/// The badge a tool button with `requirement` carries: the runtime names it needs. `None`
/// (no badge) for the requirements no cleaning tool declares — they are backend / onnxruntime
/// facts this tab has no tool for. Pure; the button and the width budget both read it, so the
/// drawn badge and the reserved room cannot drift.
#[must_use]
fn cleaning_tool_marker(requirement: AiRequirement) -> Option<&'static str> {
    match requirement {
        AiRequirement::Torch => Some(CLEANING_AI_TOOL_MARKER),
        AiRequirement::TorchOrSdcpp => Some(CLEANING_AI_TOOL_MARKER_TORCH_OR_SDCPP),
        AiRequirement::Sdcpp => Some(CLEANING_AI_TOOL_MARKER_SDCPP),
        AiRequirement::Backend | AiRequirement::Onnx | AiRequirement::TorchOrOnnx => None,
    }
}

/// Smallest outer HEIGHT, in points, the dock may shrink the «Клин» panel to. Its
/// body scrolls, so the floor only has to keep the two control rows on screen. The
/// WIDTH half of the floor is measured per frame from the captions
/// ([`cleaning_clean_tab_size_bounds`]).
const CLEANING_CLEAN_TAB_MIN_HEIGHT_PX: f32 = 110.0;
/// Outer HEIGHT, in points, the «Клин» panel starts at: two control rows, the two
/// hint lines, with room to spare.
const CLEANING_CLEAN_TAB_INITIAL_HEIGHT_PX: f32 = 150.0;

/// Smallest outer HEIGHT, in points, the dock may shrink the «Инструменты клина»
/// panel to. The width half of that floor is measured per frame from the widest
/// tool button ([`cleaning_tab_outer_width`]); this is the height that keeps one
/// button row plus its category label visible.
const CLEANING_TOOLS_TAB_MIN_HEIGHT_PX: f32 = 96.0;
/// Outer size, in points, the «Инструменты клина» panel starts at — the width the
/// tool window used before the migration, which fits three buttons per row.
const CLEANING_TOOLS_TAB_INITIAL_SIZE_PX: Vec2 = Vec2::new(352.0, 220.0);

/// Smallest outer HEIGHT, in points, the dock may shrink the «Быстрый клин
/// найденного текста» panel to: the two parameter rows and the run buttons. Its
/// width floor is measured per frame ([`cleaning_quick_clean_tab_size_bounds`]).
const CLEANING_QUICK_CLEAN_TAB_MIN_HEIGHT_PX: f32 = 120.0;
/// Outer HEIGHT, in points, the «Быстрый клин найденного текста» panel starts at:
/// the two parameter rows, the run buttons, the progress bar and two status lines,
/// which is what it shows while a run is in flight.
const CLEANING_QUICK_CLEAN_TAB_INITIAL_HEIGHT_PX: f32 = 230.0;

/// Smallest outer size, in points, the dock may shrink the «Выбранный инструмент»
/// panel to. The per-tool UIs differ wildly and the body scrolls, so the floor is a
/// usable strip, not a fit.
const CLEANING_ACTIVE_TOOL_TAB_MIN_SIZE_PX: Vec2 = Vec2::new(240.0, 140.0);
/// Outer size, in points, the «Выбранный инструмент» panel starts at: the tool
/// window's own width, and enough height for the larger tool UIs to show their
/// first controls without scrolling on the first frame.
const CLEANING_ACTIVE_TOOL_TAB_INITIAL_SIZE_PX: Vec2 = Vec2::new(352.0, 360.0);

/// Smallest outer size, in points, the dock may shrink the «Редактор области» panel
/// to. FIXED numbers rather than caption-derived ones, for the same reason as
/// «Выбранный инструмент»: the body is opaque per-tool UI, so this tab cannot measure
/// the captions it is about to draw. The height is deliberately NOT raised to hold the
/// pinned sections (progress on top, the «Обработать» section at the bottom): a taller
/// floor would make the panel taller for every user whose panel is solved smaller. A
/// rect shorter than the pinned parts is handled by the dock, which clamps the scroll
/// viewport to zero and clips the pinned parts and the frame to the panel's rect.
const CLEANING_AREA_EDITOR_TAB_MIN_SIZE_PX: Vec2 = Vec2::new(240.0, 160.0);
/// Outer size, in points, the «Редактор области» panel starts at: the geometry lines,
/// the constraint lines, one row per mask layer, the run button and two status lines.
///
/// The width is the WIDEST this arrangement admits, not a guess: at 320 the engine
/// bodies — the model paths, the translator row, the prompt-cache library — wrap every
/// row, so the panel is opened wider than it starts. It cannot simply be set to the
/// width a user works at: «Редактор области» hangs under «Лента» on the left chain and
/// the quick-clean panel sits on the same chain, so anything from 348 pt up lays the
/// two on top of each other on an ordinary 1600 pt area — which
/// `the_default_dock_layout_solves_into_disjoint_panels` pins.
const CLEANING_AREA_EDITOR_TAB_INITIAL_SIZE_PX: Vec2 = Vec2::new(344.0, 300.0);

/// Smallest outer size, in points, the dock may shrink the «Библиотека знаков» panel
/// to. FIXED numbers rather than caption-derived ones, for the same reason as
/// «Редактор области»: the body is opaque per-tool UI whose captions this tab cannot
/// measure. Its own rows wrap, and it scrolls, so the floor only has to keep an
/// entry's preview plus one control column on screen.
const CLEANING_WATERMARK_LIBRARY_TAB_MIN_SIZE_PX: Vec2 = Vec2::new(240.0, 180.0);
/// Outer size, in points, the «Библиотека знаков» panel starts at.
///
/// The HEIGHT is the one a user settled on after working the panel — enough for the
/// action row, the hint and status lines and about four entry rows without scrolling.
///
/// The WIDTH is NOT that user's, and cannot be: it is bounded by the same ceiling as
/// «Редактор области», and for the same reason. This panel sits on the left chain
/// under «Лента», whose own 340 pt plus the dock gap is where «Клин» starts, so
/// anything from 348 pt up lays the two columns on top of each other on an ordinary
/// 1600 pt area — `the_default_dock_layout_solves_into_disjoint_panels` pins it, and
/// fails at the 506 pt the same user works at. Their width survives as their panel's
/// own `size_override`; this constant is what a panel with no override starts from,
/// and the left chain is what bounds it.
const CLEANING_WATERMARK_LIBRARY_TAB_INITIAL_SIZE_PX: Vec2 = Vec2::new(344.0, 483.0);

/// Extra width, in points, added to every measured tool-button caption before the
/// «Инструменты клина» minimum is folded out of them.
///
/// [`cleaning_tool_button_width`] reconstructs egui's own sizing from the caption
/// galley and `Spacing::button_padding`, but the real frame margin also carries
/// the widget's expansion and its border stroke
/// (`egui-0.35.0/src/widget_style.rs:161-165`), both of which vary with the
/// interaction state. Erring HIGH costs a few points of panel width; erring low
/// clips the caption the floor exists to protect. Same rationale and value as
/// `settings::typesetting::font_groups::BUTTON_WIDTH_SLACK`.
const CLEANING_TOOL_BUTTON_WIDTH_SLACK_PX: f32 = 4.0;

/// Width, in points, a dock panel spends on its own chrome before its body — the
/// `Frame::popup` inner margin on both sides plus its border stroke on both sides.
///
/// A tab's `min_size` is an OUTER size (`panel_dock/MODULE_README.md`), so a floor
/// derived from content width has to include it. Measured at 14 pt in the default
/// style (`Margin::same(6)` per side, `egui-0.35.0/src/style.rs:1451`, plus a 1 pt
/// `window_stroke` per side, `:1519`); rounded up because both are style-dependent
/// and a floor that is a little too wide costs nothing while one that is too
/// narrow clips a caption.
const CLEANING_PANEL_CHROME_WIDTH_PX: f32 = 16.0;

const BRUSH_TOOL_INDICES: [usize; 3] = [0, 1, 2];
const MASK_REMOVAL_TOOL_INDICES: [usize; 2] = [3, 4];
// Инструменты редактирования области (FLUX.1 Fill, ИИ-редактор области,
// ИИ редактирование (API), Водяные знаки) — отдельной строкой. FLUX.2 klein, AOT, Lama и SDXL Inpaint
// больше не являются самостоятельными инструментами: это движки ИИ-редактора области
// (`tools/ai_editor/engines/`). Индекс, отсутствующий в этих массивах,
// зарегистрирован, но не рисуется ни в одной группе панели инструментов.
const AREA_EDIT_TOOL_INDICES: [usize; 4] = [5, 6, 7, 8];

/// Every tool index the «Инструменты клина» tab draws a button for, in draw order.
///
/// The three groups are separate constants because they are drawn under separate
/// category labels; this is the one place that needs them as a whole — the tab's
/// width floor is the maximum over ALL of them, and a tool missing here would be
/// a tool whose caption the floor does not protect.
///
/// No `#[must_use]`: `impl Iterator` already carries one, and repeating it is
/// `clippy::double_must_use`.
fn drawn_tool_indices() -> impl Iterator<Item = usize> {
    BRUSH_TOOL_INDICES
        .into_iter()
        .chain(MASK_REMOVAL_TOOL_INDICES)
        .chain(AREA_EDIT_TOOL_INDICES)
}

/// Builds the default dock arrangement of the «Клининг» program tab.
///
/// Seven panels reproducing where the migrated surfaces floated: the canvas' own
/// «Лента» flush with the left edge, «Библиотека знаков» docked UNDER it and
/// «Редактор области» under that, «Клин» to the ribbon's right where the island sat,
/// «Быстрый клин найденного текста» under «Клин» — the button that opens it lives
/// there, and the left column is where the vertical room is, while hanging it off the
/// right column would put an on-demand panel under a tool UI that is already the
/// tallest thing on screen —, «Инструменты клина» flush with the right edge where the
/// tool window sat, and «Выбранный инструмент» docked under it. All seven are
/// content-sized: their width is driven by their tabs' own `min_size`, and pinning a
/// size here would only make the first solve fight it.
///
/// The left column is a CHAIN rather than two children of the ribbon, because two
/// panels sharing a `target` + `edge` + `align` solve to the very same rect — the
/// solver places every child of an anchor independently and the model checks only
/// self-target, cross-host and cycles — so the second one would be buried and
/// unreachable. «Библиотека знаков» takes the ribbon's `Bottom` slot and «Редактор
/// области» hangs under IT. Both are conditional and both are leaves of what hangs
/// off them, so dropping either for a frame costs nothing: `remove_panel` hands a
/// dropped panel's own anchor down, so a frame without the library panel gives
/// «Редактор области» `{ribbon, Bottom, 0.0}` — exactly where it sat before the
/// library tab existed — and a frame without either leaves the remaining five panels
/// at their unchanged rects
/// (`hiding_the_area_editor_leaves_every_other_panel_untouched`,
/// `hiding_the_library_panel_re_anchors_the_area_editor_to_the_ribbon`).
///
/// Anchoring that column under the ribbon rather than beside it is what makes those
/// leaf positions possible: «Лента» is itself `ViewportEdge::Left`, so a panel
/// anchored to its `Left` would land outside the dock area and the solver's
/// whole-chain translation would un-flush the ribbon.
///
/// No two panels share a `target` + `edge` + `align`: the four `Bottom` anchors name
/// different targets («Лента», «Библиотека знаков», «Клин» and «Инструменты клина»),
/// which is what keeps the solver — a total function of whatever layout it is given —
/// from laying one panel exactly on top of another.
///
/// Every canvas program tab needs a builder of ITS own — there is no shared
/// ribbon-only one left — because the default layout doubles as the DICTIONARY the
/// persistence layer resolves stored tab keys against: a `TabId` missing from it is
/// dropped from the user's arrangement on every load
/// (`panel_dock/persist.rs::known_tabs`).
///
/// Used only when no layout exists yet for this program tab; a restored one always
/// wins. Handed to the app-owned dock state as a plain `fn` pointer, both when the
/// persisted layouts are restored before the first frame and by
/// `ensure_default_layout` on every frame this tab draws. A model refusal is
/// logged and skipped, never panicked on: the dock then creates a panel for the
/// orphaned tab on its own, which is a degraded arrangement rather than a lost tab.
#[must_use]
pub fn cleaning_default_dock_layout() -> DockLayout {
    let mut layout = DockLayout::new();
    let ribbon = PanelId::new(0);
    let clean = PanelId::new(1);
    let tools = PanelId::new(2);
    // A new id rather than a renumbering: «Лента» keeps id 0 so a user who already
    // arranged it under an earlier build finds their panel where they left it.
    let area_editor = PanelId::new(5);
    let watermark_library = PanelId::new(6);
    let panels = [
        // Insertion order is anchor order: `insert_panel` rejects an anchor whose
        // target does not exist yet, so the ribbon comes before every panel that
        // hangs off it — «Библиотека знаков» below and «Клин» to its right — and the
        // library panel comes before «Редактор области», which hangs off IT.
        (
            ribbon,
            vec![ms_canvas::CANVAS_RIBBON_TAB],
            PanelAnchor::ViewportEdge {
                edge: DockEdge::Left,
                along: 0.0,
            },
        ),
        (
            watermark_library,
            vec![CLEANING_WATERMARK_LIBRARY_TAB],
            PanelAnchor::Panel {
                target: ribbon,
                edge: DockEdge::Bottom,
                align: 0.0,
            },
        ),
        (
            area_editor,
            vec![CLEANING_AREA_EDITOR_TAB],
            PanelAnchor::Panel {
                target: watermark_library,
                edge: DockEdge::Bottom,
                align: 0.0,
            },
        ),
        (
            clean,
            vec![CLEANING_CLEAN_TAB],
            PanelAnchor::Panel {
                target: ribbon,
                edge: DockEdge::Right,
                align: 0.0,
            },
        ),
        (
            tools,
            vec![CLEANING_TOOLS_TAB],
            PanelAnchor::ViewportEdge {
                edge: DockEdge::Right,
                along: 0.0,
            },
        ),
        (
            PanelId::new(3),
            vec![CLEANING_ACTIVE_TOOL_TAB],
            PanelAnchor::Panel {
                target: tools,
                edge: DockEdge::Bottom,
                align: 0.0,
            },
        ),
        (
            PanelId::new(4),
            vec![CLEANING_QUICK_CLEAN_TAB],
            PanelAnchor::Panel {
                target: clean,
                edge: DockEdge::Bottom,
                align: 0.0,
            },
        ),
    ];
    for (id, tabs, anchor) in panels {
        let node = match PanelNode::new(id, HostId::MainWindow, tabs) {
            Ok(mut node) => {
                node.anchor = anchor;
                node
            }
            Err(error) => {
                ms_log::runtime_log::log_warn(format!(
                    "[cleaning] default dock layout: could not build panel {id} ({error}); \
                     the dock will create one per orphaned tab on its own"
                ));
                continue;
            }
        };
        if let Err(error) = layout.insert_panel(node) {
            ms_log::runtime_log::log_warn(format!(
                "[cleaning] default dock layout: could not insert panel {id} ({error}); \
                 the dock will create one per orphaned tab on its own"
            ));
        }
    }
    layout
}

/// Width, in points, the caption `label` lays out to in the button text style.
///
/// Text LAYOUT only — no painting and no I/O — so it is safe on the GUI thread, and
/// egui caches galleys, so re-measuring a fixed caption every frame costs a lookup.
#[must_use]
fn cleaning_caption_width(ctx: &egui::Context, style: &egui::Style, label: &str) -> f32 {
    let font_id = egui::TextStyle::Button.resolve(style);
    // The colour is irrelevant to the measurement; the galley is never painted.
    ctx.fonts_mut(|fonts| {
        fonts
            .layout_no_wrap(label.to_string(), font_id, Color32::WHITE)
            .size()
            .x
    })
}

/// Width, in points, `label` needs as a cleaning tool button under `style`.
///
/// The caption's laid-out width plus the style's horizontal button padding on both
/// sides plus [`CLEANING_TOOL_BUTTON_WIDTH_SLACK_PX`]. For a button that carries a
/// `marker` badge (an AI-gated tool, [`cleaning_tool_marker`]) it also adds that badge's
/// overhang, which is painted OUTSIDE the button's own rect
/// (`widgets::marker_badge_overhang`).
///
/// What that badge term buys is narrow and worth stating exactly: it keeps the
/// badge inside the panel for a button that starts a row at the tab's WIDTH FLOOR,
/// which is the case the floor is computed for. It is not a general "the badge is
/// never clipped" guarantee — at any wider width a wrapped row can still end with a
/// badged button flush against the body's right edge, and there the badge is drawn
/// over whatever is beside it exactly as it was before this migration.
///
/// The whole number is an ESTIMATE by construction: egui 0.35 derives the real
/// button padding from `Style::button_style`, where it varies with the widget's
/// interaction state, so this deliberately errs high.
#[must_use]
fn cleaning_tool_button_width(
    ctx: &egui::Context,
    style: &egui::Style,
    label: &str,
    marker: Option<&str>,
) -> f32 {
    let badge = marker.map_or(0.0, |marker| ms_widgets::marker_badge_overhang(ctx, style, marker));
    cleaning_caption_width(ctx, style, label)
        + style.spacing.button_padding.x * 2.0
        + CLEANING_TOOL_BUTTON_WIDTH_SLACK_PX
        + badge
}

/// Width, in points, `label` needs as a `ui.checkbox` under `style`.
///
/// egui 0.35 lays a checkbox out as an `AtomLayout` of an icon square plus the
/// caption, in a frame with NO padding of its own
/// (`Style::checkbox_style`, `egui-0.35.0/src/widget_style.rs:174-189`;
/// `egui-0.35.0/src/widgets/checkbox.rs:85-100`): `Spacing::icon_width` for the
/// square, `Spacing::icon_spacing` for the gap
/// (`egui-0.35.0/src/atomics/atom_layout.rs:302`), and a floor of
/// `Spacing::interact_size.y`. The same slack as a button is added on top, for the
/// same reason.
#[must_use]
fn cleaning_checkbox_width(ctx: &egui::Context, style: &egui::Style, label: &str) -> f32 {
    let spacing = &style.spacing;
    let content = spacing.icon_width
        + spacing.icon_spacing
        + cleaning_caption_width(ctx, style, label)
        + CLEANING_TOOL_BUTTON_WIDTH_SLACK_PX;
    content.max(spacing.interact_size.y)
}

/// Natural width, in points, of `widths` laid out side by side in one row.
///
/// One `item_spacing.x` per gap, none after the last widget. An empty row is `0.0`.
#[must_use]
fn cleaning_row_width(widths: &[f32], item_spacing_x: f32) -> f32 {
    let gaps = widths.len().saturating_sub(1);
    // `usize -> f32` through `u16`: a row holds a handful of controls, so the
    // saturating conversion is exact here and cannot lose precision even if it
    // ever saturated.
    let gap_total = item_spacing_x * f32::from(u16::try_from(gaps).unwrap_or(u16::MAX));
    widths.iter().copied().filter(|w| w.is_finite()).sum::<f32>() + gap_total
}

/// Folds measured CONTENT widths into an OUTER panel width: the widest one plus the
/// panel's own chrome and the body scrollbar's reserve.
///
/// Non-finite and non-positive measurements are ignored rather than propagated (a
/// `min_size` reaching the solver as `NaN` would poison the whole layout); with no
/// usable measurement at all the result is the chrome and the reserve alone, and the
/// solver's own `PANEL_MIN_WIDTH` still applies underneath.
#[must_use]
fn cleaning_tab_outer_width(
    content_widths: impl IntoIterator<Item = f32>,
    scrollbar_reserve: f32,
) -> f32 {
    content_widths
        .into_iter()
        .filter(|width| width.is_finite() && *width > 0.0)
        .fold(0.0_f32, f32::max)
        + CLEANING_PANEL_CHROME_WIDTH_PX
        + scrollbar_reserve
}

/// Width, in points, a dock panel's body must keep clear on its right for the
/// vertical scroll bar.
///
/// Verified against the LIVE style rather than taken from the dock's readme: nothing
/// in this repo assigns `Spacing::scroll`, so it is egui's `ScrollStyle::default()`,
/// which is `floating()` (`egui-0.35.0/src/style.rs:581-585`). A floating bar
/// allocates NO width from the content (`floating_allocated_width: 0.0`, `:644`;
/// `allocated_width()`, `:652-658`) — but it PAINTS over the rightmost `bar_width`
/// points of the body when it is visible, and at the width floor that strip is
/// exactly where a badged button's marker sits. So the reserve is the wider of what
/// the bar TAKES and what it COVERS, which keeps this correct if the style is ever
/// switched to a solid preset (where the two coincide).
#[must_use]
fn cleaning_scrollbar_reserve(style: &egui::Style) -> f32 {
    let scroll = &style.spacing.scroll;
    scroll
        .allocated_width()
        .max(scroll.bar_width + scroll.bar_outer_margin)
}

/// Width, in points, a `WheelSlider` with a value box needs under `style`.
///
/// It wraps `egui::Slider`, whose width is the rail (`Spacing::slider_width`) plus
/// one item gap plus the value `DragValue`, and a `DragValue`'s minimum size is
/// `Spacing::interact_size` (`egui-0.35.0/src/style.rs:406-411`). The caption is not
/// part of it here: this tab draws the label as a separate widget beside the slider.
#[must_use]
fn cleaning_slider_width(style: &egui::Style) -> f32 {
    let spacing = &style.spacing;
    spacing.slider_width
        + spacing.item_spacing.x
        + spacing.interact_size.x
        + CLEANING_TOOL_BUTTON_WIDTH_SLACK_PX
}

/// Width, in points, a `WheelComboBox` showing `selected_text` needs under `style`.
///
/// It wraps `egui::ComboBox`, for which `Spacing::combo_width` is a MINIMUM rather
/// than a fixed width (`egui-0.35.0/src/containers/combo_box.rs:345-347`): the box
/// grows to fit its selected text plus the button padding and the drop-down arrow,
/// which is an icon of `Spacing::icon_width` one `icon_spacing` away.
#[must_use]
fn cleaning_combo_width(ctx: &egui::Context, style: &egui::Style, selected_text: &str) -> f32 {
    let spacing = &style.spacing;
    let content = cleaning_caption_width(ctx, style, selected_text)
        + spacing.button_padding.x * 2.0
        + spacing.icon_spacing
        + spacing.icon_width
        + CLEANING_TOOL_BUTTON_WIDTH_SLACK_PX;
    content.max(spacing.combo_width)
}

/// Smallest and starting OUTER size of the «Клин» tab under `style`, measured from
/// the captions it is about to draw.
///
/// Both bounds are per-locale by necessity. The dock never re-measures a tab's
/// WIDTH — it stores the width the panel ASKED for (`panel_dock/frame_plan.rs`,
/// `PanelPlan::assumed_size`) — so `initial_size.x` is the panel's width until the
/// user drags it, and a fixed number sized for Russian opens the French panel on a
/// permanent horizontal scrollbar.
///
/// - the MINIMUM is the widest SINGLE control, because the two controls of the
///   first row wrap ([`draw_clean_tab_body`]); the second row does not wrap, so its
///   button counts as a single control here too;
/// - the START is the widest natural ROW, so the first frame shows the first row
///   unwrapped, exactly as the island did.
#[must_use]
fn cleaning_clean_tab_size_bounds(ctx: &egui::Context, style: &egui::Style) -> (Vec2, Vec2) {
    let first_row = [
        cleaning_checkbox_width(ctx, style, t!("cleaning.tab.show_layer_button")),
        cleaning_tool_button_width(
            ctx,
            style,
            t!("cleaning.tab.clear_current_layer_button"),
            None,
        ),
    ];
    let quick_clean = cleaning_tool_button_width(
        ctx,
        style,
        t!("cleaning.tab.quick_clean_heading"),
        None,
    );
    let reserve = cleaning_scrollbar_reserve(style);
    let min_width = cleaning_tab_outer_width(
        first_row.into_iter().chain(std::iter::once(quick_clean)),
        reserve,
    );
    let initial_width = cleaning_tab_outer_width(
        [
            cleaning_row_width(&first_row, style.spacing.item_spacing.x),
            quick_clean,
        ],
        reserve,
    );
    (
        Vec2::new(min_width, CLEANING_CLEAN_TAB_MIN_HEIGHT_PX),
        Vec2::new(
            initial_width.max(min_width),
            CLEANING_CLEAN_TAB_INITIAL_HEIGHT_PX,
        ),
    )
}

/// Smallest and starting OUTER size of the «Быстрый клин найденного текста» tab
/// under `style`, measured from the controls it is about to draw.
///
/// Same rule and the same reasons as [`cleaning_clean_tab_size_bounds`]: all three
/// of this body's rows wrap, so the MINIMUM is the widest single control, while the
/// START is the widest natural row so nothing wraps on the first frame. Its width is
/// caption-driven like the other tabs' — the two parameter labels and the two run
/// buttons are the widest things in it, and they are the ones that grow in Spanish
/// and French. The progress bar and the status lines below are not measured: a
/// `ProgressBar` takes the width it is given and a `ui.small` wraps.
#[must_use]
fn cleaning_quick_clean_tab_size_bounds(ctx: &egui::Context, style: &egui::Style) -> (Vec2, Vec2) {
    let spread_row = [
        cleaning_caption_width(ctx, style, t!("cleaning.tab.mask_spread_radius_label")),
        cleaning_slider_width(style),
    ];
    let background_row = [
        cleaning_caption_width(ctx, style, t!("cleaning.tab.uneven_background_tool_label")),
        // The widest option the combo can show, not the one selected right now: the
        // floor must not move when the user picks another entry.
        cleaning_combo_width(ctx, style, UnevenBackgroundTool::NoProcessing.title()),
    ];
    let run_row = [
        cleaning_tool_button_width(
            ctx,
            style,
            t!("cleaning.tab.clean_current_page_button"),
            None,
        ),
        cleaning_tool_button_width(ctx, style, t!("cleaning.tab.clean_all_pages_button"), None),
    ];
    let reserve = cleaning_scrollbar_reserve(style);
    let gap = style.spacing.item_spacing.x;
    let min_width = cleaning_tab_outer_width(
        spread_row
            .into_iter()
            .chain(background_row)
            .chain(run_row),
        reserve,
    );
    let initial_width = cleaning_tab_outer_width(
        [
            cleaning_row_width(&spread_row, gap),
            cleaning_row_width(&background_row, gap),
            cleaning_row_width(&run_row, gap),
        ],
        reserve,
    );
    (
        Vec2::new(min_width, CLEANING_QUICK_CLEAN_TAB_MIN_HEIGHT_PX),
        Vec2::new(
            initial_width.max(min_width),
            CLEANING_QUICK_CLEAN_TAB_INITIAL_HEIGHT_PX,
        ),
    )
}

/// One page's text-mask overlay on the GPU: a reconstructable display cache of the mask, tiled
/// by the one owner of images larger than a texture (`ms_widgets::tiled_image`).
struct TextMaskTexturePage {
    /// Mask size `[width, height]` the tiles were built for; another size starts a new page.
    size: [usize; 2],
    /// The tiles. Their sampling follows the active pixel-inspection mode (switched in place,
    /// so the mask matches the source / overlay sampling).
    image: TiledImage,
    last_used_frame: u64,
}

impl TextMaskTexturePage {
    /// An empty page for a mask of `size` (no GPU work until the first draw).
    fn new(page_idx: usize, size: [usize; 2], texture_options: egui::TextureOptions) -> Self {
        Self {
            size,
            image: TiledImage::new(format!("cleaning-text-mask-{page_idx}"), texture_options, EDIT_TILE_SIDE),
            last_used_frame: 0,
        }
    }
}

#[derive(Debug, Clone)]
struct TextMaskLoadPage {
    page_idx: usize,
    /// Source-page pixel size `[w, h]` — the space `blocks` live in. Used to scale
    /// detector boxes into page space for autoclean; `[0, 0]` when unknown.
    source_size: [u32; 2],
    mask_size: [u32; 2],
    mask_alpha: Vec<u8>,
    /// Detector text boxes `[x1, y1, x2, y2]` in source-page pixel space, or `None`
    /// when unknown (manual mask edit, or the disk fallback which has no blocks JSON).
    blocks: Option<Vec<[i32; 4]>>,
}

#[derive(Debug)]
struct TextMaskLoadResult {
    pages: Vec<TextMaskLoadPage>,
    loaded: usize,
    missing: usize,
    failed: usize,
}

#[derive(Debug, Clone)]
struct QuickTextCleanTask {
    page_idx: usize,
    page_path: PathBuf,
    /// The chapter's detector store (`ProjectPaths::text_detection_dir`): the disk fallback
    /// when the shared model has no mask for the page.
    storage_dir: PathBuf,
    mask_from_model: Option<TextMaskLoadPage>,
}

#[derive(Debug)]
struct QuickTextCleanPageResult {
    page_idx: usize,
    patch: Option<egui::ColorImage>,
    regions_total: usize,
    regions_filled: usize,
    regions_skipped: usize,
    regions_partial: usize,
    error: Option<String>,
    missing_mask: bool,
}

#[derive(Debug)]
enum QuickTextCleanJobEvent {
    Started { total_pages: usize },
    PageProcessed(QuickTextCleanPageResult),
    Finished,
}

#[derive(Debug, Default, Clone)]
struct QuickTextCleanProgress {
    total_pages: usize,
    done_pages: usize,
    regions_total: usize,
    regions_filled: usize,
    regions_skipped: usize,
    regions_partial: usize,
    failed_pages: usize,
    missing_masks: usize,
}

/// Everything one frame of [`CleaningTabState::draw`] needs.
///
/// A parameter struct rather than a parameter list: the app-owned `panel_dock`
/// borrow raised the call over clippy's `too_many_arguments` budget, and the
/// shape mirrors `CanvasDrawParams`, which this tab already builds from these
/// very fields.
pub struct CleaningDrawParams<'a> {
    pub ctx: &'a egui::Context,
    pub ui: &'a mut egui::Ui,
    pub project: &'a ProjectData,
    pub page_infos: &'a HashMap<usize, PageImageInfo>,
    pub texture_cache: &'a mut HashMap<usize, PageTexture>,
    pub status: CanvasUiStatus,
    /// The studio window's dock state, owned by `StudioApp` and LENT for this
    /// frame. It is not a field of this tab because one studio window has exactly
    /// one dock state, shared by every program tab that hosts panels
    /// (`src/widgets/panel_dock/MODULE_README.md`); the lent-in borrow is also
    /// what keeps it disjoint from the fields the tab bodies touch.
    pub panel_dock: &'a mut PanelDockState,
    /// This frame's input (`InputRouter::begin_frame`, run by the studio before any tab draws):
    /// the tab's commands, the tools' commands / axes / gestures, the canvas' shared `view.*`
    /// set and its gestures.
    pub input: &'a InputFrame,
    /// The studio's input registry (binding labels of the canvas' chips and the tool hints).
    pub input_registry: &'a InputRegistry,
}

pub struct CleaningTabState {
    canvas: CanvasView,
    tools: Vec<Box<dyn CleaningTool>>,
    active_tool_idx: usize,
    /// The canvas claim -> tool stroke driver (`crate::canvas_input`).
    strokes: StrokeDriver,
    /// The binding texts of the tool hints, rebuilt only when the registry or the UI language
    /// changes (`crate::input`).
    labels: CleaningLabelsCache,
    panel_rects: Vec<egui::Rect>,
    text_mask_model: Option<Arc<Mutex<TextMaskModel>>>,
    quick_text_mask_panel_open: bool,
    text_mask_textures: HashMap<usize, TextMaskTexturePage>,
    text_mask_synced_revision: u64,
    text_mask_load_in_progress: bool,
    text_mask_load_rx: Option<Receiver<Result<TextMaskLoadResult, String>>>,
    text_mask_load_status: Option<String>,
    overlays_model: Option<Arc<Mutex<CleanOverlaysModel>>>,
    quick_clean_spread_radius_px: i32,
    quick_clean_uneven_background_tool: UnevenBackgroundTool,
    quick_clean_job_in_progress: bool,
    quick_clean_job_rx: Option<Receiver<QuickTextCleanJobEvent>>,
    quick_clean_progress: QuickTextCleanProgress,
    quick_clean_status_text: Option<String>,
    ai_backend_health: Option<Arc<Mutex<AiBackendHealthSnapshot>>>,
    /// Clean-folder scan and dismiss state behind the «Клин» tab's status area.
    clean_folder_status: CleanFolderStatus,
    /// What the open session offers (`set_session_capabilities`, pushed once by the root):
    /// `clean_scan` gates the clean-folder scan; the whole value is re-pushed to the active tool
    /// every frame (`CleaningTool::set_session_capabilities`).
    session_caps: SessionCapabilities,
}

impl Default for CleaningTabState {
    fn default() -> Self {
        let mut canvas = CanvasView::default();
        canvas.editable = false;

        // The tab's watermark detection records and removal layers: created here, handed to the
        // tools that use them, dropped with the tab (chapter switch, page-op rebuild).
        let watermark_detections = WatermarkDetections::shared();
        let tools: Vec<Box<dyn CleaningTool>> = vec![
            Box::<ZamazkaTool>::default(),
            Box::<StampTool>::default(),
            Box::<PatchTool>::default(),
            Box::<GradientFillTool>::default(),
            Box::<TextureSynthesisInpaintTool>::default(),
            Box::<FluxFillInpaintTool>::default(),
            Box::new(ai_editor_tool()),
            Box::new(ai_api_editor_tool()),
            Box::new(WatermarkTemplatesTool::new(watermark_detections, WatermarkRemovals::shared())),
        ];
        let mut state = Self {
            canvas,
            tools,
            active_tool_idx: 0,
            strokes: StrokeDriver::default(),
            labels: CleaningLabelsCache::default(),
            // The six default dock panels, which is the most this tab puts on
            // screen at once. Nothing else is added: every floating surface of this
            // tab is a dock panel now.
            panel_rects: Vec::with_capacity(6),
            text_mask_model: None,
            quick_text_mask_panel_open: false,
            text_mask_textures: HashMap::new(),
            text_mask_synced_revision: 0,
            text_mask_load_in_progress: false,
            text_mask_load_rx: None,
            text_mask_load_status: None,
            overlays_model: None,
            quick_clean_spread_radius_px: 48,
            quick_clean_uneven_background_tool: UnevenBackgroundTool::NoProcessing,
            quick_clean_job_in_progress: false,
            quick_clean_job_rx: None,
            quick_clean_progress: QuickTextCleanProgress::default(),
            quick_clean_status_text: None,
            ai_backend_health: None,
            clean_folder_status: CleanFolderStatus::default(),
            session_caps: SessionCapabilities::default(),
        };
        state.activate_tool(0);
        state
    }
}

impl CleaningTabState {
    pub fn set_bubbles_model(&mut self, model: Arc<Mutex<BubblesModel>>) {
        self.canvas.set_bubbles_model(model);
    }

    pub fn set_overlays_model(&mut self, model: Arc<Mutex<CleanOverlaysModel>>) {
        self.canvas.set_overlays_model(Arc::clone(&model));
        self.overlays_model = Some(model);
    }

    pub fn set_text_mask_model(&mut self, model: Arc<Mutex<TextMaskModel>>) {
        self.text_mask_model = Some(model);
        self.text_mask_synced_revision = 0;
        self.text_mask_textures.clear();
        self.text_mask_load_status = None;
    }

    pub fn set_ai_backend_health(&mut self, snapshot: Arc<Mutex<AiBackendHealthSnapshot>>) {
        self.ai_backend_health = Some(snapshot);
    }

    /// Sets what the open session offers (`SessionMode::capabilities` in the root). The root pushes it
    /// once, right after construction; the session kind never changes during the tab's lifetime.
    pub fn set_session_capabilities(&mut self, caps: SessionCapabilities) {
        self.session_caps = caps;
    }

    /// Asks the «Клин» status area to rescan the chapter's clean folders on a worker at the next
    /// draw. For disk changes the tab cannot see itself — the app calls it once «Сохранить проект»
    /// has merged the staging tree. Entering the tab rescans on its own. Cheap; never blocks.
    pub fn request_orphan_clean_rescan(&mut self) {
        self.clean_folder_status.request_rescan();
    }

    /// Teardown only: synchronously writes every settings value a tool still owes to its own
    /// settings file (`CleaningTool::flush_settings_blocking` of every registered tool, active
    /// or not). Blocks; the tab's `StudioTab::flush_debounced_stores_blocking` body, run on the
    /// studio's teardown worker.
    pub(crate) fn flush_tool_settings_blocking(&mut self) {
        for tool in &mut self.tools {
            tool.flush_settings_blocking();
        }
    }

    pub fn set_canvas_scroll_area_id_salt(&mut self, id_salt: &'static str) {
        self.canvas.set_scroll_area_id_salt(id_salt);
    }

    /// This tab's page + bubble canvas. The studio reads its viewport, page window and
    /// pixel-inspection state through it (view sync, page residency).
    #[must_use]
    pub fn canvas(&self) -> &CanvasView {
        &self.canvas
    }

    /// This tab's page + bubble canvas, mutably: the studio applies the shared viewport snapshot
    /// and explicit page focus through it. Tab-specific canvas configuration stays behind this
    /// tab's own setters.
    pub fn canvas_mut(&mut self) -> &mut CanvasView {
        &mut self.canvas
    }

    /// The input contexts of the active tool in its current state (`CleaningTool::input_contexts`),
    /// forwarded by `StudioTab::input_contexts`.
    #[must_use]
    pub(crate) fn active_tool_input_contexts(&self) -> Vec<ContextId> {
        self.tools.get(self.active_tool_idx).map(|tool| tool.input_contexts()).unwrap_or_default()
    }

    /// Every registered tool's contexts in its current state, in registration order, with its
    /// `CleaningTool::takes_canvas_gesture_when_idle` answer.
    #[cfg(test)]
    pub(crate) fn tool_input_contexts_for_tests(&self) -> Vec<(bool, Vec<ContextId>)> {
        self.tools.iter().map(|tool| (tool.takes_canvas_gesture_when_idle(), tool.input_contexts())).collect()
    }

    pub fn cleaning_mask_gpu_memory_snapshot(
        &self,
        pinned_pages: &BTreeSet<usize>,
    ) -> Vec<CacheResourceInfo> {
        self.text_mask_textures
            .iter()
            .map(|(page_idx, page_tex)| CacheResourceInfo {
                id: format!("cleaning-mask-gpu:{page_idx}"),
                kind: CacheResourceKind::CleaningMaskGpu,
                page_idx: Some(*page_idx),
                estimated_bytes: text_mask_texture_page_estimated_bytes(page_tex),
                last_used_frame: page_tex.last_used_frame,
                reload_cost: CacheReloadCost::RebuildFromModel,
                dirty: false,
                visible: pinned_pages.contains(page_idx),
                reconstructable: true,
            })
            .collect()
    }

    pub fn evict_cleaning_mask_gpu_cache(
        &mut self,
        request: &CacheEvictionRequest,
    ) -> CacheEvictionReport {
        let snapshot = self.cleaning_mask_gpu_memory_snapshot(&request.pinned_pages);
        let candidates = select_eviction_candidates(&snapshot, request);
        let mut evicted = Vec::new();
        let mut freed = 0_u64;
        for resource in candidates.resources {
            let Some(page_idx) = resource.page_idx else {
                continue;
            };
            if self.text_mask_textures.remove(&page_idx).is_some() {
                freed = freed.saturating_add(resource.estimated_bytes);
                evicted.push(resource);
            }
        }
        CacheEvictionReport {
            resources: evicted,
            estimated_freed_bytes: freed,
        }
    }

    pub fn evict_clean_overlay_gpu_cache(
        &mut self,
        request: &CacheEvictionRequest,
    ) -> CacheEvictionReport {
        self.canvas.evict_clean_overlay_gpu_cache(request)
    }

    /// Draws one frame of the «Клининг» tab into `params.ui`.
    ///
    /// The panel-dock state is LENT by the application for the frame (see
    /// [`CleaningDrawParams::panel_dock`]); this tab owns none of it.
    pub fn draw(&mut self, params: CleaningDrawParams<'_>) {
        let CleaningDrawParams {
            ctx,
            ui,
            project,
            page_infos,
            texture_cache,
            status,
            panel_dock,
            input,
            input_registry,
        } = params;
        // This feeds a value a dock tab READS, and the dock runs inside
        // `canvas.draw`, so it has to run ahead of it or «Инструменты клина» would
        // show a tool that is no longer available as selected for one frame. It is
        // safe here: it commits the stroke in flight and swaps the active tool before
        // anything has been drawn.
        self.ensure_active_tool_available();
        let canvas_rect = ui.max_rect();
        let labels = std::sync::Arc::clone(self.labels.refresh(input_registry));
        // Commands and axes BEFORE `canvas.draw`: a radius or rotation changed by a key shows in
        // this frame's cursor, and the dock bodies drawn inside the canvas see the new state.
        let history_changed = self.apply_history_commands(input);
        let tool_changed = self.tools.get_mut(self.active_tool_idx).is_some_and(|tool| tool.apply_input(input));
        let stroking = self.strokes.stroking();
        // A committed stroke's preview stands in for its page until the canvas shows the written
        // pixels; it is released HERE, at the top of the frame and before the suppression set is
        // taken, so the frame that stops suppressing the page also paints its (settled) overlay —
        // never a frame with neither. The stroke itself commits later in this frame
        // (`drive_strokes`, after `canvas.draw`), which is why the preview must outlive it.
        let preview_retiring = self
            .tools
            .get_mut(self.active_tool_idx)
            .is_some_and(|tool| tool.release_settled_preview(&self.canvas));
        let suppressed_pages = self
            .tools
            .get(self.active_tool_idx)
            .map(|tool| tool.overlay_suppressed_pages())
            .unwrap_or_default();
        self.canvas
            .set_overlay_render_suppressed_pages(&suppressed_pages);

        if let Some(active_tool) = self.tools.get_mut(self.active_tool_idx) {
            // Before `canvas.draw`: the tool's dock bodies run inside it, hide what the session
            // does not offer and name the current bindings.
            active_tool.set_session_capabilities(self.session_caps);
            active_tool.set_input_labels(&labels);
        }
        self.canvas
            .set_overlay_upload_min_interval_s(if stroking {
                STROKE_OVERLAY_UPLOAD_MIN_INTERVAL_S
            } else {
                0.0
            });
        // NEAREST sampling and the pixel grid switch together from one
        // DPI-correct magnification threshold (device px per source px).
        let pixel_inspection_enabled = self.canvas.pixel_inspection_recommended(ctx);
        self.canvas
            .set_pixel_sampling_nearest(pixel_inspection_enabled);
        self.canvas.set_pixel_grid_visible(pixel_inspection_enabled);

        self.poll_text_mask_load_job();
        self.poll_quick_text_clean_job();
        // Read by the «Клин» body, so polled before `canvas.draw` like every other body input.
        self.clean_folder_status.note_frame(ctx.cumulative_frame_nr());
        self.clean_folder_status.poll();
        self.clean_folder_status.start_scan_if_needed(ctx, project, self.session_caps.clean_scan);
        let cursor_occluder = self.active_cursor_occluder(ctx, canvas_rect, input);
        let mut hooks = CleaningHooks {
            quick_text_mask_panel_open: self.quick_text_mask_panel_open,
            text_mask_model: self.text_mask_model.as_ref().cloned(),
            text_mask_textures: &mut self.text_mask_textures,
            text_mask_synced_revision: &mut self.text_mask_synced_revision,
            cursor_occluder,
            dock_panel_rects: Vec::new(),
            tools: &mut self.tools,
            active_tool_idx: self.active_tool_idx,
            quick_clean_spread_radius_px: &mut self.quick_clean_spread_radius_px,
            quick_clean_uneven_background_tool: &mut self.quick_clean_uneven_background_tool,
            quick_clean_job_in_progress: self.quick_clean_job_in_progress,
            quick_clean_progress: &self.quick_clean_progress,
            quick_clean_status_text: self.quick_clean_status_text.as_deref(),
            text_mask_load_in_progress: self.text_mask_load_in_progress,
            text_mask_load_status: self.text_mask_load_status.as_deref(),
            clean_status: self.clean_folder_status.view(),
            labels: &labels,
            dock_out: CleaningDockOut::default(),
        };
        let mut source_upload_budget = SourceTextureUploadBudget::source_page_reupload_default();
        self.canvas.draw(CanvasDrawParams {
            ctx,
            ui,
            project,
            page_infos,
            texture_cache,
            status,
            source_upload_budget: &mut source_upload_budget,
            hooks: &mut hooks,
            panel_dock,
            input,
            input_registry,
        });
        // Taken while `hooks` is still alive and BEFORE the `&mut self` calls below, which would
        // otherwise conflict with the field borrows `hooks` holds.
        let dock_panel_rects = std::mem::take(&mut hooks.dock_panel_rects);
        let dock_out = std::mem::take(&mut hooks.dock_out);
        self.panel_rects.clear();
        // The dock drew its panels DURING `canvas.draw`, i.e. before this frame's `clear`, so its
        // rects are re-added here: the active tool cuts them out of the viewport
        // (`set_panel_rects`). They are the WHOLE list now — every floating surface of this tab is
        // a dock panel, so nothing else is ever pushed into it. Input occlusion does not need them:
        // a dock panel is not the canvas view for the router. They are MAIN-WINDOW rects by
        // construction — `drawn_panels` never reports a panel the user detached into a sub-window,
        // whose rect would otherwise blank out this window's top-left corner (`PanelDockOutput`).
        self.panel_rects.extend(dock_panel_rects);
        self.apply_dock_out(dock_out, project);
        self.drive_strokes(ctx, input, project);
        let ai_backend_available = self.ai_backend_available();
        let ai_backend_torch_available = self.ai_backend_torch_available();
        if let Some(active_tool) = self.tools.get_mut(self.active_tool_idx) {
            active_tool.set_ai_backend_available(ai_backend_available);
            active_tool.set_ai_backend_torch_available(ai_backend_torch_available);
            // `panel_rects` was refilled from the dock a few lines above and describes THIS
            // frame, so a tool that draws on the canvas can cut the panels out of the
            // viewport before `draw_overlay_ui` places anything against it.
            active_tool.set_panel_rects(&self.panel_rects);
            active_tool.draw_overlay_ui(ctx, &mut self.canvas, project, input);
            // Wherever the pointer is: a render-suppressed page shows nothing but this preview.
            active_tool.draw_stroke_preview(ui, &self.canvas);
        }
        self.draw_active_tool_cursor(ctx, ui, canvas_rect, input);
        self.canvas.draw_pixel_grid_overlay(ui);
        // Request a repaint only on real activity. A merely open quick-clean panel
        // must not force 60 fps: egui already repaints on panel interaction (drag,
        // resize, hover), and its spinners/progress are gated on the in-progress
        // flags below, so an idle open panel has nothing to animate.
        // A retiring preview waits for the canvas' uploads, which raise no input event: keep
        // frames coming until the top-of-frame release lets it go.
        if tool_changed
            || history_changed
            || preview_retiring
            || self.text_mask_load_in_progress
            || self.quick_clean_job_in_progress
        {
            ctx.request_repaint();
        }
    }

    fn ai_backend_available(&self) -> bool {
        let Some(snapshot) = self.ai_backend_health.as_ref() else {
            return false;
        };
        match snapshot.lock() {
            Ok(guard) => guard.connected,
            Err(poisoned) => poisoned.into_inner().connected,
        }
    }

    fn ai_backend_torch_available(&self) -> bool {
        let Some(snapshot) = self.ai_backend_health.as_ref() else {
            return false;
        };
        match snapshot.lock() {
            Ok(guard) => guard.is_torch_available.unwrap_or(true),
            Err(poisoned) => poisoned.into_inner().is_torch_available.unwrap_or(true),
        }
    }

    fn tool_available(&self, idx: usize) -> bool {
        // AI tools gate on their requirement against the process-global capabilities
        // (strict), the same signal their `AiButton` selection buttons use, so the
        // active-tool auto-switch and the button enabled state stay in agreement.
        self.tools.get(idx).is_some_and(|tool| {
            tool.ai_requirement()
                .is_none_or(|requirement| requirement.satisfied(&AiCaps::current()))
        })
    }

    fn first_available_tool_idx(&self) -> Option<usize> {
        self.tools
            .iter()
            .enumerate()
            .find_map(|(idx, _)| self.tool_available(idx).then_some(idx))
    }

    fn ensure_active_tool_available(&mut self) {
        if self.tool_available(self.active_tool_idx) {
            return;
        }
        if let Some(idx) = self.first_available_tool_idx() {
            self.activate_tool(idx);
        }
    }

    fn activate_tool(&mut self, idx: usize) {
        if idx >= self.tools.len() {
            return;
        }

        self.finish_stroke();

        if let Some(current) = self.tools.get_mut(self.active_tool_idx) {
            current.deactivate(&mut self.canvas);
        }

        self.active_tool_idx = idx;

        if let Some(active) = self.tools.get_mut(self.active_tool_idx) {
            active.activate(&mut self.canvas);
        }
    }

    /// Ends the stroke in flight on the tab's own initiative (a tool switch): a mouse stroke
    /// commits (`stroke_end`); a finger selection is dropped (`stroke_cancel`), exactly as a tool
    /// switch mid-drag means "not this one". The rest of the claim is ignored.
    fn finish_stroke(&mut self) {
        let finger = self.strokes.touch_point().is_some();
        if !self.strokes.abort() {
            return;
        }
        if let Some(active) = self.tools.get_mut(self.active_tool_idx) {
            if finger {
                active.stroke_cancel(&mut self.canvas);
            } else {
                active.stroke_end(&mut self.canvas);
            }
        }
    }

    /// Applies the deferred results of this frame's dock tab bodies, in the order
    /// the two migrated floating surfaces applied theirs.
    ///
    /// The bodies run INSIDE `CanvasView::draw` — the dock is driven from
    /// [`CleaningHooks::draw_canvas_overlay_top_left`] — where `&mut self` is not
    /// reachable at all and where committing an overlay edit would land in the
    /// middle of the canvas' own frame. A body therefore only RAISES a flag, and
    /// every mutation happens here, at the point in the frame the island and the
    /// tool window used to run: same calls, same order, same observable behaviour.
    ///
    /// `project` is needed by the two background-job starters and by nothing else.
    fn apply_dock_out(&mut self, out: CleaningDockOut, project: &ProjectData) {
        if let Some(visible) = out.set_overlays_visible
            && visible != self.canvas.clean_overlays_visible()
        {
            self.canvas.set_clean_overlays_visible(visible);
        }

        if let Some(page_idx) = out.clean_status_dismiss.mismatch_page {
            self.clean_folder_status.dismiss_mismatch_page(page_idx);
        }
        if out.clean_status_dismiss.orphan {
            self.clean_folder_status.dismiss_orphan_notice();
        }

        if out.clear_current_layer {
            self.canvas
                .clear_overlay_index(self.canvas.current_page_idx());
        }

        if out.toggle_quick_clean_panel {
            let next_open = !self.quick_text_mask_panel_open;
            self.quick_text_mask_panel_open = next_open;
            if next_open {
                self.start_text_mask_load_job_if_needed(project);
            }
        }

        // `ensure_active_tool_available` ran at the top of the tool window's own
        // draw, i.e. AHEAD of this click; it now runs at the top of the frame
        // instead (see [`CleaningTabState::draw`]), which keeps that order.
        if let Some(idx) = out.activate_tool_idx
            && idx != self.active_tool_idx
            && self.tool_available(idx)
        {
            self.activate_tool(idx);
        }

        // Last, because the quick-clean window ran last among the migrated surfaces.
        // Each run re-checks the mask load first, exactly as it did there; the job
        // orchestration itself stays in `start_quick_text_clean_job`.
        if out.run_quick_clean_current_page {
            self.start_text_mask_load_job_if_needed(project);
            self.start_quick_text_clean_job(project, vec![self.canvas.current_page_idx()]);
        }
        if out.run_quick_clean_all_pages {
            self.start_text_mask_load_job_if_needed(project);
            let page_indices: Vec<usize> = project.pages.iter().map(|page| page.idx).collect();
            self.start_quick_text_clean_job(project, page_indices);
        }
    }

    fn start_text_mask_load_job_if_needed(&mut self, project: &ProjectData) {
        if self.text_mask_load_in_progress {
            return;
        }
        let Some(model) = self.text_mask_model.as_ref().cloned() else {
            return;
        };
        let mut missing_indices = Vec::<usize>::new();
        if let Ok(model) = model.lock() {
            for page in &project.pages {
                if model.page(page.idx).is_none() {
                    missing_indices.push(page.idx);
                }
            }
        } else {
            return;
        }
        if missing_indices.is_empty() {
            self.text_mask_load_status = Some(t!("cleaning.tab.mask_already_loaded_status").to_string());
            return;
        }

        let storage_dir = project.paths.text_detection_dir.clone();
        let (tx, rx) = mpsc::channel::<Result<TextMaskLoadResult, String>>();
        self.text_mask_load_rx = Some(rx);
        self.text_mask_load_in_progress = true;
        self.text_mask_load_status =
            Some(t!("cleaning.tab.mask_load_attempt_status").to_string());
        thread::spawn(move || {
            let _ = tx.send(load_text_masks_from_storage(&storage_dir, &missing_indices));
        });
    }

    /// The tab's `StudioTab::poll_background` body: drains the text-mask load and the quick text
    /// clean even while another tab is active, so their results reach `TextMaskModel` /
    /// `CleanOverlaysModel` (which other tabs read) instead of piling up in the channel — every
    /// quick-clean page event carries a whole-page patch. The same polls `draw` runs (no `Ui`
    /// involved), so whichever caller sees an event first applies it, exactly once. Returns
    /// whether either job is still running: their workers wake no frame.
    pub(crate) fn poll_background_jobs(&mut self) -> bool {
        self.poll_text_mask_load_job();
        self.poll_quick_text_clean_job();
        self.text_mask_load_in_progress || self.quick_clean_job_in_progress
    }

    fn poll_text_mask_load_job(&mut self) {
        let Some(rx) = self.text_mask_load_rx.as_ref() else {
            return;
        };
        let event = match rx.try_recv() {
            Ok(event) => event,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.text_mask_load_in_progress = false;
                self.text_mask_load_rx = None;
                self.text_mask_load_status =
                    Some(t!("cleaning.tab.mask_load_aborted_status").to_string());
                return;
            }
        };
        self.text_mask_load_in_progress = false;
        self.text_mask_load_rx = None;

        match event {
            Ok(result) => {
                let mut applied = 0usize;
                if let Some(model) = self.text_mask_model.as_ref()
                    && let Ok(mut model) = model.lock()
                {
                    for page in result.pages {
                        // The recorded source size, not the raster's: a mask stored at a
                        // scaled size is still the mask of THIS page (`text_mask_storage`).
                        model.set_page(
                            page.page_idx,
                            page.source_size,
                            page.mask_size,
                            page.mask_alpha,
                        );
                        applied = applied.saturating_add(1);
                    }
                }
                self.text_mask_load_status = Some(tf!("cleaning.tab.mask_load_progress_status", applied = applied, total = result
                        .loaded
                        .saturating_add(result.missing)
                        .saturating_add(result.failed), loaded = result.loaded, missing = result.missing, failed = result.failed));
            }
            Err(error) => {
                self.text_mask_load_status = Some(tf!("cleaning.tab.mask_load_error", error = error));
            }
        }
    }

    fn start_quick_text_clean_job(&mut self, project: &ProjectData, page_indices: Vec<usize>) {
        if self.quick_clean_job_in_progress {
            return;
        }
        if page_indices.is_empty() {
            self.quick_clean_status_text = Some(t!("cleaning.tab.no_pages_error").to_string());
            return;
        }
        if self.overlays_model.is_none() {
            self.quick_clean_status_text =
                Some(t!("cleaning.tab.quick_clean_unavailable_no_model_error").to_string());
            return;
        }
        let text_mask_model = self.text_mask_model.as_ref().cloned();
        let mut tasks = Vec::new();
        for page_idx in page_indices {
            let Some(page) = project.pages.iter().find(|page| page.idx == page_idx) else {
                continue;
            };
            let mask_from_model = text_mask_model
                .as_ref()
                .and_then(|model| model.lock().ok())
                .and_then(|model| model.page(page_idx).cloned())
                .map(|page| TextMaskLoadPage {
                    page_idx,
                    source_size: page.source_size,
                    mask_size: page.mask_size,
                    mask_alpha: page.mask_alpha,
                    blocks: page.blocks,
                });
            tasks.push(QuickTextCleanTask {
                page_idx,
                page_path: page.path.clone(),
                storage_dir: project.paths.text_detection_dir.clone(),
                mask_from_model,
            });
        }
        if tasks.is_empty() {
            self.quick_clean_status_text = Some(t!("cleaning.tab.no_available_pages_error").to_string());
            return;
        }

        let spread_radius_px = self.quick_clean_spread_radius_px.clamp(0, 128) as usize;
        let uneven_tool = self.quick_clean_uneven_background_tool;
        let (tx, rx) = mpsc::channel::<QuickTextCleanJobEvent>();
        self.quick_clean_job_rx = Some(rx);
        self.quick_clean_job_in_progress = true;
        self.quick_clean_progress = QuickTextCleanProgress::default();
        self.quick_clean_status_text = Some(t!("cleaning.tab.quick_clean_started_status").to_string());

        thread::spawn(move || {
            let _ = tx.send(QuickTextCleanJobEvent::Started {
                total_pages: tasks.len(),
            });
            let worker_count = thread::available_parallelism()
                .map(|count| count.get().saturating_sub(1).max(1))
                .unwrap_or(1)
                .min(tasks.len().max(1));

            let (task_tx, task_rx) = mpsc::channel::<QuickTextCleanTask>();
            let task_rx = Arc::new(Mutex::new(task_rx));
            let (result_tx, result_rx) = mpsc::channel::<QuickTextCleanPageResult>();
            let mut workers = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                let worker_rx = Arc::clone(&task_rx);
                let worker_tx = result_tx.clone();
                workers.push(thread::spawn(move || {
                    loop {
                        let task = {
                            let Ok(rx) = worker_rx.lock() else {
                                break;
                            };
                            match rx.recv() {
                                Ok(task) => task,
                                Err(_) => break,
                            }
                        };
                        let result =
                            run_quick_text_clean_on_page(task, spread_radius_px, uneven_tool);
                        if worker_tx.send(result).is_err() {
                            break;
                        }
                    }
                }));
            }
            drop(result_tx);

            for task in tasks {
                if task_tx.send(task).is_err() {
                    break;
                }
            }
            drop(task_tx);

            while let Ok(result) = result_rx.recv() {
                let _ = tx.send(QuickTextCleanJobEvent::PageProcessed(result));
            }
            for worker in workers {
                let _ = worker.join();
            }
            let _ = tx.send(QuickTextCleanJobEvent::Finished);
        });
    }

    fn poll_quick_text_clean_job(&mut self) {
        loop {
            let event = {
                let Some(rx) = self.quick_clean_job_rx.as_ref() else {
                    return;
                };
                rx.try_recv()
            };
            match event {
                Ok(QuickTextCleanJobEvent::Started { total_pages }) => {
                    self.quick_clean_progress = QuickTextCleanProgress {
                        total_pages,
                        ..QuickTextCleanProgress::default()
                    };
                    self.quick_clean_status_text =
                        Some(t!("cleaning.tab.quick_clean_reading_status").to_string());
                }
                Ok(QuickTextCleanJobEvent::PageProcessed(result)) => {
                    self.quick_clean_progress.done_pages =
                        self.quick_clean_progress.done_pages.saturating_add(1);
                    self.quick_clean_progress.regions_total = self
                        .quick_clean_progress
                        .regions_total
                        .saturating_add(result.regions_total);
                    self.quick_clean_progress.regions_filled = self
                        .quick_clean_progress
                        .regions_filled
                        .saturating_add(result.regions_filled);
                    self.quick_clean_progress.regions_skipped = self
                        .quick_clean_progress
                        .regions_skipped
                        .saturating_add(result.regions_skipped);
                    self.quick_clean_progress.regions_partial = self
                        .quick_clean_progress
                        .regions_partial
                        .saturating_add(result.regions_partial);
                    if result.missing_mask {
                        self.quick_clean_progress.missing_masks =
                            self.quick_clean_progress.missing_masks.saturating_add(1);
                    }
                    if result.error.is_some() {
                        self.quick_clean_progress.failed_pages =
                            self.quick_clean_progress.failed_pages.saturating_add(1);
                    }
                    if let Some(patch) = result.patch {
                        self.apply_quick_text_patch_to_overlay(result.page_idx, patch);
                    }
                    self.quick_clean_status_text = Some(tf!("cleaning.tab.quick_clean_page_done_status", page = result.page_idx, regions = result.regions_total, filled = result.regions_filled, skipped = result.regions_skipped, partial = result.regions_partial));
                }
                Ok(QuickTextCleanJobEvent::Finished) => {
                    self.quick_clean_job_in_progress = false;
                    self.quick_clean_job_rx = None;
                    self.quick_clean_status_text = Some(tf!("cleaning.tab.quick_clean_finished_status", done = self.quick_clean_progress.done_pages, total = self.quick_clean_progress.total_pages, filled = self.quick_clean_progress.regions_filled, skipped = self.quick_clean_progress.regions_skipped, partial = self.quick_clean_progress.regions_partial, errors = self.quick_clean_progress.failed_pages, missing = self.quick_clean_progress.missing_masks));
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.quick_clean_job_in_progress = false;
                    self.quick_clean_job_rx = None;
                    self.quick_clean_status_text =
                        Some(t!("cleaning.tab.quick_clean_aborted_status").to_string());
                    break;
                }
            }
        }
    }

    fn apply_quick_text_patch_to_overlay(&mut self, page_idx: usize, patch: egui::ColorImage) {
        if patch.size[0] == 0 || patch.size[1] == 0 {
            return;
        }
        let Some(model) = self.overlays_model.as_ref() else {
            return;
        };
        let Ok(mut model) = model.lock() else {
            return;
        };
        let mut base = model
            .get(page_idx)
            .cloned()
            .unwrap_or_else(|| egui::ColorImage::filled(patch.size, egui::Color32::TRANSPARENT));
        if base.size != patch.size {
            base = resize_color_image_nearest(&base, patch.size[0], patch.size[1]);
        }
        let mut applied = false;
        for (dst, src) in base.pixels.iter_mut().zip(patch.pixels.iter()) {
            if src.a() == 0 {
                continue;
            }
            *dst = *src;
            applied = true;
        }
        if applied {
            model.replace(page_idx, &base);
        }
    }

    /// The clean-overlay history commands (`cleaning.clean.undo` / `redo`; the router fires them
    /// only while no legacy editor window is open, and the frame's own stroke undo shadows the
    /// undo while the region frame is up). Nothing happens while a stroke runs. Returns whether
    /// the history moved.
    fn apply_history_commands(&mut self, input: &InputFrame) -> bool {
        let redo = input.fired(cleaning_input::CLEAN_REDO).is_some();
        let undo = input.fired(cleaning_input::CLEAN_UNDO).is_some();
        if !(redo || undo) || self.strokes.stroking() {
            return false;
        }
        let Some(model) = self.overlays_model.as_ref() else {
            return false;
        };
        let Ok(mut model) = model.lock() else {
            ms_log::runtime_log::log_warn("[cleaning] clean-overlay undo/redo skipped: the overlay model lock is poisoned");
            return false;
        };
        // Redo first, as the old consume order did; one press fires only one of them.
        (redo && model.redo_overlay_history()) || (undo && model.undo_overlay_history())
    }

    /// Drives this frame's canvas claim into the active tool (`crate::canvas_input`). A stroke is
    /// blocked while `view.pan` is held, and for a mouse claim while the pointer is off the
    /// canvas view (a dock panel, the region frame, a window) or over a canvas scrollbar.
    fn drive_strokes(&mut self, ctx: &egui::Context, input: &InputFrame, project: &ProjectData) {
        let view_id = self.canvas.view_id();
        let claim = claim_sample(input, view_id);
        let mouse_off_canvas = claim.is_some_and(|claim| {
            !claim.touch && (input.view_under_pointer() != Some(view_id) || self.canvas.pointer_over_scrollbar(claim.pos))
        });
        let blocked = input.mode_active(view::PAN) || mouse_off_canvas;
        let Self { tools, canvas, strokes, active_tool_idx, .. } = self;
        let Some(tool) = tools.get_mut(*active_tool_idx) else {
            return;
        };
        let events = {
            let canvas: &CanvasView = canvas;
            strokes.step(
                claim,
                blocked,
                |pos, preferred| preferred.filter(|idx| canvas.page_contains_scene_pos(*idx, pos)).or_else(|| canvas.page_index_at_scene_pos(pos)),
                |point| tool.wants_primary_stroke(point),
            )
        };
        if events.is_empty() {
            return;
        }
        for event in events {
            match event {
                StrokeEvent::Press { action, point } => {
                    // The answer only says whether the tool used it; the repaint below runs anyway.
                    tool.on_page_press(canvas, project, action, point);
                }
                StrokeEvent::Begin(point) => tool.stroke_begin(canvas, point),
                StrokeEvent::Update { from, to } => tool.stroke_update(canvas, from, to),
                StrokeEvent::Seam(point) => {
                    tool.stroke_end(canvas);
                    tool.stroke_begin(canvas, point);
                }
                StrokeEvent::End => tool.stroke_end(canvas),
                StrokeEvent::Cancel => tool.stroke_cancel(canvas),
            }
        }
        ctx.request_repaint();
    }

    /// Whether the active tool's cursor belongs on the canvas this frame: a finger stroke runs,
    /// or the mouse pointer is on the canvas view (not over a dock panel, the region frame, a
    /// window or a scrollbar).
    fn cursor_on_canvas(&self, input: &InputFrame, pointer_pos: Pos2) -> bool {
        self.strokes.touch_point().is_some()
            || (input.view_under_pointer() == Some(self.canvas.view_id()) && !self.canvas.pointer_over_scrollbar(pointer_pos))
    }

    /// Where the active tool's cursor (and a region tool's rubber band) is drawn this frame:
    /// see [`cursor_anchor_pos`].
    fn active_cursor_pos(&self, ctx: &egui::Context) -> Option<egui::Pos2> {
        let (interact, hover) = ctx.input(|i| (i.pointer.interact_pos(), i.pointer.hover_pos()));
        cursor_anchor_pos(self.strokes.touch_point(), interact, hover, self.strokes.last_point())
    }

    fn draw_active_tool_cursor(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        canvas_rect: egui::Rect,
        input: &InputFrame,
    ) {
        let Some(pointer_pos) = self.active_cursor_pos(ctx) else {
            return;
        };
        if !canvas_rect.contains(pointer_pos) || !self.cursor_on_canvas(input, pointer_pos) {
            return;
        }
        let page_idx = self.canvas.page_index_at_scene_pos(pointer_pos);
        let Some(active_tool) = self.tools.get_mut(self.active_tool_idx) else {
            return;
        };
        if let Some(page_idx) = page_idx {
            // A hover point carries the modes held now (a stroke samples its own).
            let modes = StrokeModes { erase: input.mode_active(cleaning_input::ERASE_MODE), rect: input.mode_active(cleaning_input::RECT_MODE) };
            active_tool.ensure_hover_overlay(&mut self.canvas, StrokePoint { page_idx, scene_pos: pointer_pos, modes });
        }
        active_tool.draw_cursor(ui, &self.canvas, Some(pointer_pos));
    }

    fn active_cursor_occluder(
        &self,
        ctx: &egui::Context,
        canvas_rect: egui::Rect,
        input: &InputFrame,
    ) -> Option<CleaningCursorOccluder> {
        let pointer_pos = self.active_cursor_pos(ctx)?;
        if !canvas_rect.contains(pointer_pos) || !self.cursor_on_canvas(input, pointer_pos) {
            return None;
        }
        self.tools
            .get(self.active_tool_idx)
            .and_then(|tool| tool.bubble_occluder(&self.canvas, Some(pointer_pos)))
    }
}

/// The scene position the active tool's cursor and rubber band are drawn at, in priority order:
/// the finger selection drag in flight (`touch`), egui's interact / hover pointer, then the
/// mouse stroke's last point.
///
/// The finger comes FIRST: the router claims the finger, so egui has no pointer for it, and a
/// stale mouse hover elsewhere must not move the band's crosshair off the finger (the band itself
/// is painted only when a position exists, `RegionEditToolBase::draw_cursor_tinted`).
fn cursor_anchor_pos(
    touch: Option<StrokePoint>,
    interact: Option<Pos2>,
    hover: Option<Pos2>,
    last_stroke: Option<StrokePoint>,
) -> Option<Pos2> {
    touch
        .map(|point| point.scene_pos)
        .or(interact)
        .or(hover)
        .or_else(|| last_stroke.map(|point| point.scene_pos))
}

/// What one frame of the «Клининг» dock tab bodies decided, drained by
/// [`CleaningTabState::apply_dock_out`] once `CanvasView::draw` has returned.
///
/// The bodies cannot mutate the tab: they run inside the canvas draw, behind the
/// dock's per-frame context, and the calls they stand for
/// (`start_text_mask_load_job_if_needed`, `activate_tool`, the canvas' own overlay
/// edits) all need `&mut CleaningTabState` and must not land mid-canvas-frame.
/// Every field is therefore a REQUEST, applied later in the frame in the order the
/// migrated floating surfaces applied theirs.
#[derive(Debug, Default)]
struct CleaningDockOut {
    /// New clean-overlay visibility asked for by the «Клин» checkbox, if the user
    /// touched it this frame.
    set_overlays_visible: Option<bool>,
    /// «Очистить текущий слой» was pressed.
    clear_current_layer: bool,
    /// «Быстрый клин найденного текста» was pressed: flip the quick-clean window
    /// and, when it opens, start the mask load.
    toggle_quick_clean_panel: bool,
    /// Tool index the «Инструменты клина» buttons ended the frame on. `None` while
    /// the tab was not drawn at all, which must not be read as "activate tool 0".
    activate_tool_idx: Option<usize>,
    /// «Заклинить текущую страницу» was pressed.
    run_quick_clean_current_page: bool,
    /// «Заклинить все страницы» was pressed.
    run_quick_clean_all_pages: bool,
    /// Crosses of the «Клин» status area clicked this frame.
    clean_status_dismiss: CleanStatusDismiss,
}

/// Per-frame context the panel dock hands to one «Клининг» tab body at a time.
///
/// The bodies capture nothing of their own: «Лента» needs the shared `CanvasView`,
/// «Инструменты клина» and «Выбранный инструмент» both need the tool list (the
/// second one mutably), and «Клин» needs the canvas and the quick-clean flag. Closures capturing those
/// borrows directly could not coexist in the dock's queue; exclusive, sequential
/// access through this context lets every body reach exactly what it needs.
///
/// Every field is a borrow of a DISJOINT field of [`CleaningHooks`] or a plain
/// copy, and none of them is the `PanelDockState` the dock itself borrows for the
/// frame.
struct CleaningDockCx<'a> {
    /// Owner of the «Лента» body — the hook's own `canvas` parameter, which is
    /// borrow-independent of the tab state the hook was called on.
    canvas: &'a mut CanvasView,
    /// Project page count, shown by the «Лента» tab's page counter.
    total_pages: usize,
    /// The registered cleaning tools: captions and Torch requirement for
    /// «Инструменты клина», `draw_ui` for «Выбранный инструмент».
    tools: &'a mut [Box<dyn CleaningTool>],
    /// Index of the tool that is active as this frame's dock runs. The tools tab
    /// starts its own optimistic selection from it (see [`CleaningDockOut`]).
    active_tool_idx: usize,
    /// Whether the quick-clean tab is open. Read by «Клин», whose button is the one
    /// affordance that toggles it, so the button can show itself as pressed.
    quick_clean_panel_open: bool,
    /// Quick-clean spread radius, in page pixels — the tab's own `WheelSlider`.
    quick_clean_spread_radius_px: &'a mut i32,
    /// Quick-clean uneven-background tool — the tab's own `WheelComboBox`.
    quick_clean_uneven_background_tool: &'a mut UnevenBackgroundTool,
    /// Whether a quick-clean run is in flight: disables both run buttons and drives
    /// the running spinner.
    quick_clean_job_in_progress: bool,
    /// Progress of the quick-clean run in flight, shown as a bar plus a line of
    /// counters once it has a page total.
    quick_clean_progress: &'a QuickTextCleanProgress,
    /// Last quick-clean status line.
    quick_clean_status_text: Option<&'a str>,
    /// Whether a text-mask load is in flight, shown above the run buttons.
    text_mask_load_in_progress: bool,
    /// Last text-mask load status line.
    text_mask_load_status: Option<&'a str>,
    /// Clean-folder scan result and dismiss state, read by the «Клин» status area.
    clean_status: CleanStatusView<'a>,
    /// The binding texts of the «Клин» hints.
    labels: &'a CleaningLabels,
    /// Everything the bodies decided this frame; drained after the canvas draw.
    out: &'a mut CleaningDockOut,
}

/// Draws the «Клин» tab body: clean-layer visibility, the clear-layer action, the
/// quick-clean entry point, the two hint lines and, below them, the clean-folder status
/// area (`clean_status.rs`), which takes no space at all while it has nothing to say.
///
/// Mutates nothing but [`CleaningDockOut`] — see there for why.
///
/// The first row WRAPS, on the same rule as the tool rows: a panel the user narrows
/// below its two controls must break the row rather than hide a control behind a
/// horizontal scrollbar. The second row is a single button, so it has nothing to
/// wrap.
fn draw_clean_tab_body(ui: &mut egui::Ui, cx: &mut CleaningDockCx<'_>) {
    let mut overlays_visible = cx.canvas.clean_overlays_visible();
    ui.vertical(|ui| {
        ui.horizontal_wrapped(|ui| {
            // Inside a wrapping layout egui defaults widget text to
            // `TextWrapMode::Wrap` (`egui-0.35.0/src/ui.rs:588-600`), which breaks a
            // caption over two lines instead of moving its control to the next row.
            // Same fix, and same reason, as `draw_tool_button_rows`.
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            if ui
                .checkbox(&mut overlays_visible, t!("cleaning.tab.show_layer_button"))
                .changed()
            {
                cx.out.set_overlays_visible = Some(overlays_visible);
            }
            if ui
                .button(t!("cleaning.tab.clear_current_layer_button"))
                .clicked()
            {
                cx.out.clear_current_layer = true;
            }
        });
        ui.horizontal(|ui| {
            // Shown PRESSED while the quick-clean tab is open. That look is this
            // button's whole close affordance: the panel used to be an
            // `egui::Window` with a title-bar ✕, and a dock tab deliberately has
            // none (a tab is only ever MOVED), so the one control that opens it has
            // to read as the one that closes it again.
            if ui
                .add(
                    egui::Button::new(t!("cleaning.tab.quick_clean_heading"))
                        .selected(cx.quick_clean_panel_open),
                )
                .clicked()
            {
                cx.out.toggle_quick_clean_panel = true;
            }
        });

        let labels = cx.labels;
        ui.small(tf!("cleaning.tab.stroke_controls_hint", stroke = labels.stroke, erase = labels.erase_mode));
        ui.small(tf!("cleaning.tab.pan_brush_hint", pan = labels.pan, smaller = labels.brush_smaller, larger = labels.brush_larger));

        // Derived here rather than before `canvas.draw`: the canvas' current page is read at
        // the moment the body runs, so the message follows the page on the very frame it changes.
        let messages = cx.clean_status.messages(cx.canvas.current_page_idx());
        cx.out.clean_status_dismiss = draw_clean_status(ui, &messages);
    });
}

/// Draws the «Инструменты клина» tab body: the three tool groups and nothing else.
///
/// Selection is OPTIMISTIC within the frame — a click marks its button selected
/// straight away, and the actual `activate_tool` runs after the canvas draw — so
/// the running selection is carried in [`CleaningDockOut::activate_tool_idx`]
/// rather than read back from the tab state.
fn draw_tools_tab_body(ui: &mut egui::Ui, cx: &mut CleaningDockCx<'_>) {
    let mut activate_tool_idx = cx.out.activate_tool_idx.unwrap_or(cx.active_tool_idx);
    draw_tool_button_group(
        ui,
        t!("cleaning.tab.brushes_label"),
        cx.tools,
        &BRUSH_TOOL_INDICES,
        &mut activate_tool_idx,
    );
    ui.add_space(6.0);
    draw_tool_button_group(
        ui,
        t!("cleaning.tab.mask_removal_label"),
        cx.tools,
        &MASK_REMOVAL_TOOL_INDICES,
        &mut activate_tool_idx,
    );
    // The area-edit tools (FLUX.1 Fill, the AI area editor, the cloud AI editor, the
    // watermark templates)
    // deliberately carry no category label of their own — they read as a continuation
    // of the list.
    draw_tool_button_rows(ui, cx.tools, &AREA_EDIT_TOOL_INDICES, &mut activate_tool_idx);
    cx.out.activate_tool_idx = Some(activate_tool_idx);
}

/// Draws the «Быстрый клин найденного текста» tab body: the two parameters, the two
/// run buttons, the mask-load and run status, and the progress of a run in flight.
///
/// Mutates the two parameter values it owns directly — they are plain settings the
/// widgets edit in place — and defers the two RUNS, which start worker jobs through
/// `&mut CleaningTabState` and would otherwise fire in the middle of the canvas'
/// own frame ([`CleaningDockOut`]).
///
/// All three rows wrap on the same rule as the rest of this tab's bodies.
fn draw_quick_clean_tab_body(ui: &mut egui::Ui, cx: &mut CleaningDockCx<'_>) {
    ui.horizontal_wrapped(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        ui.label(t!("cleaning.tab.mask_spread_radius_label"))
            .on_hover_text(t!("cleaning.tab.mask_spread_radius_hint"));
        ui.add(
            WheelSlider::new(cx.quick_clean_spread_radius_px, 0..=128)
                .suffix(t!("cleaning.tab.pixels_suffix")),
        );
    });
    ui.horizontal_wrapped(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        ui.label(t!("cleaning.tab.uneven_background_tool_label"));
        WheelComboBox::from_id_salt("quick-clean-uneven-bg-tool")
            .selected_text(cx.quick_clean_uneven_background_tool.title())
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    cx.quick_clean_uneven_background_tool,
                    UnevenBackgroundTool::NoProcessing,
                    UnevenBackgroundTool::NoProcessing.title(),
                );
            });
    });
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        if ui
            .add_enabled(
                !cx.quick_clean_job_in_progress,
                egui::Button::new(t!("cleaning.tab.clean_current_page_button")),
            )
            .clicked()
        {
            cx.out.run_quick_clean_current_page = true;
        }
        if ui
            .add_enabled(
                !cx.quick_clean_job_in_progress,
                egui::Button::new(t!("cleaning.tab.clean_all_pages_button")),
            )
            .clicked()
        {
            cx.out.run_quick_clean_all_pages = true;
        }
    });
    if cx.text_mask_load_in_progress {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.small(t!("cleaning.tab.mask_loading_status"));
        });
    } else if let Some(status) = cx.text_mask_load_status {
        ui.small(status);
    }
    if cx.quick_clean_job_in_progress {
        ui.separator();
        ui.horizontal(|ui| {
            ui.spinner();
            ui.small(t!("cleaning.tab.quick_clean_running_status"));
        });
    }
    let progress = cx.quick_clean_progress;
    if progress.total_pages > 0 {
        // Page counts through `u32` (total, so an absurd count saturates rather than
        // wrapping) and then `f64`, which represents every `u32` exactly. `total` is
        // non-zero inside this branch, and the quotient is clamped into `0..=1`, so
        // the one narrowing step below cannot lose anything that matters.
        let done = f64::from(u32::try_from(progress.done_pages).unwrap_or(u32::MAX));
        let total = f64::from(u32::try_from(progress.total_pages).unwrap_or(u32::MAX));
        let ratio = (done / total.max(1.0)).clamp(0.0, 1.0) as f32;
        ui.add(egui::ProgressBar::new(ratio).text(tf!(
            "cleaning.tab.pages_progress_status",
            done = progress.done_pages,
            total = progress.total_pages
        )));
        ui.small(tf!(
            "cleaning.tab.regions_progress_status",
            filled = progress.regions_filled,
            skipped = progress.regions_skipped,
            partial = progress.regions_partial,
            page_errors = progress.failed_pages,
            missing = progress.missing_masks
        ));
    }
    if let Some(status) = cx.quick_clean_status_text {
        ui.small(status);
    }
}

/// Draws the «Выбранный инструмент» tab body: the active tool's own UI, with no
/// heading of its own — the tab caption is the heading.
fn draw_active_tool_tab_body(ui: &mut egui::Ui, cx: &mut CleaningDockCx<'_>) {
    if let Some(tool) = cx.tools.get_mut(cx.active_tool_idx) {
        tool.draw_ui(ui);
    }
}

/// Draws the «Редактор области» tab body: the MAIN interface of a tool that edits a
/// region on the canvas.
///
/// Dispatched exactly like `draw_active_tool_tab_body`, and reached only while the
/// active tool asked for this panel — the tab is hidden otherwise, so a tool that
/// draws nothing here can never be the reason the panel appears.
fn draw_area_editor_tab_body(ui: &mut egui::Ui, cx: &mut CleaningDockCx<'_>) {
    if let Some(tool) = cx.tools.get_mut(cx.active_tool_idx) {
        tool.draw_main_panel(ui);
    }
}

/// Draws the section pinned at the TOP of «Редактор области», above the scrolled body
/// (`CleaningTool::draw_main_panel_top`). Dispatched like `draw_area_editor_tab_body`.
fn draw_area_editor_tab_top(ui: &mut egui::Ui, cx: &mut CleaningDockCx<'_>) {
    if let Some(tool) = cx.tools.get_mut(cx.active_tool_idx) {
        tool.draw_main_panel_top(ui);
    }
}

/// Draws the section pinned at the BOTTOM of «Редактор области», under the scrolled body
/// (`CleaningTool::draw_main_panel_bottom`). Dispatched like `draw_area_editor_tab_body`.
fn draw_area_editor_tab_bottom(ui: &mut egui::Ui, cx: &mut CleaningDockCx<'_>) {
    if let Some(tool) = cx.tools.get_mut(cx.active_tool_idx) {
        tool.draw_main_panel_bottom(ui);
    }
}

/// Draws the «Библиотека знаков» tab body: the second panel a tool may own.
///
/// Dispatched exactly like `draw_area_editor_tab_body`, and reached only while the
/// active tool asked for this panel through `CleaningTool::wants_library_panel`.
fn draw_watermark_library_tab_body(ui: &mut egui::Ui, cx: &mut CleaningDockCx<'_>) {
    if let Some(tool) = cx.tools.get_mut(cx.active_tool_idx) {
        tool.draw_library_panel(ui);
    }
}

/// Draws one labelled group of tool buttons.
fn draw_tool_button_group(
    ui: &mut egui::Ui,
    title: &str,
    tools: &[Box<dyn CleaningTool>],
    tool_indices: &[usize],
    activate_tool_idx: &mut usize,
) {
    ui.label(egui::RichText::new(title).strong());
    draw_tool_button_rows(ui, tools, tool_indices, activate_tool_idx);
}

/// Lays the buttons of `tool_indices` out in rows that wrap to the available width.
///
/// A button never splits across rows and a row always holds at least one button,
/// however narrow the panel: egui breaks a wrapping row only when the cursor has
/// already left the row start (`egui-0.35.0/src/layout.rs:516-518`), so a button
/// wider than the whole row still gets a row of its own instead of looping.
fn draw_tool_button_rows(
    ui: &mut egui::Ui,
    tools: &[Box<dyn CleaningTool>],
    tool_indices: &[usize],
    activate_tool_idx: &mut usize,
) {
    ui.horizontal_wrapped(|ui| {
        // Inside a wrapping horizontal layout egui defaults every widget's text to
        // `TextWrapMode::Wrap` (`Ui::wrap_mode`, `egui-0.35.0/src/ui.rs:588-600`),
        // which would break a long caption over two LINES instead of moving its
        // button to the next ROW. `Extend` restores "the caption keeps its natural
        // width, the row wraps", which is what the panel's own width floor is
        // measured against (`cleaning_tab_outer_width`). Scoped to this child
        // `Ui`, so the category labels above keep egui's own wrapping.
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        for &idx in tool_indices {
            let Some(tool) = tools.get(idx) else {
                continue;
            };
            // Resolved at draw time, not cached: a caption cached once at
            // construction would keep the language the app started in.
            let label = tool.title();
            let is_selected = *activate_tool_idx == idx;
            // AI tools use a self-gating `AiButton` (the tool's requirement, framed
            // to match the plain tool buttons) with a runtime marker naming what it
            // needs; it disables itself and shows the reason when that runtime is
            // unavailable. Non-AI tools stay plain always-enabled buttons.
            let clicked = if let Some(requirement) = tool.ai_requirement() {
                let mut button = AiButton::new(label, requirement).selected(is_selected);
                if let Some(marker) = cleaning_tool_marker(requirement) {
                    button = button.marker(marker);
                }
                button.draw(ui).response.clicked()
            } else {
                ui.add(egui::Button::new(label).selected(is_selected))
                    .clicked()
            };
            if clicked {
                *activate_tool_idx = idx;
            }
        }
    });
}

struct CleaningHooks<'a> {
    quick_text_mask_panel_open: bool,
    text_mask_model: Option<Arc<Mutex<TextMaskModel>>>,
    text_mask_textures: &'a mut HashMap<usize, TextMaskTexturePage>,
    text_mask_synced_revision: &'a mut u64,
    cursor_occluder: Option<CleaningCursorOccluder>,
    /// The registered cleaning tools, lent to the two tool tab bodies.
    tools: &'a mut [Box<dyn CleaningTool>],
    /// Active tool index as of the start of this frame.
    active_tool_idx: usize,
    /// Quick-clean parameters, lent to the «Быстрый клин найденного текста» body.
    quick_clean_spread_radius_px: &'a mut i32,
    quick_clean_uneven_background_tool: &'a mut UnevenBackgroundTool,
    /// Quick-clean and mask-load progress, read by that body.
    quick_clean_job_in_progress: bool,
    quick_clean_progress: &'a QuickTextCleanProgress,
    quick_clean_status_text: Option<&'a str>,
    text_mask_load_in_progress: bool,
    text_mask_load_status: Option<&'a str>,
    /// Clean-folder status, read by the «Клин» body.
    clean_status: CleanStatusView<'a>,
    /// The binding texts of the «Клин» body's hints.
    labels: &'a CleaningLabels,
    /// What the dock tab bodies decided this frame. Collected here for the same
    /// reason `dock_panel_rects` is: the hook runs inside `canvas.draw`, and every
    /// mutation it stands for needs `&mut CleaningTabState` after that call
    /// returns ([`CleaningTabState::apply_dock_out`]).
    dock_out: CleaningDockOut,
    /// Outer rects of the dock panels drawn this frame in THIS window, collected
    /// by `draw_canvas_overlay_top_left` and drained by `CleaningTabState::draw`
    /// into `panel_rects`. It cannot be written straight into that field: the
    /// hook runs inside `canvas.draw`, and the tab clears `panel_rects` after
    /// that call returns.
    ///
    /// Never holds a sub-window's rect: `PanelDockOutput::drawn_panels` reports
    /// main-window panels only, and a detached panel's rect — taken in that
    /// window's own frame — would occlude a corner of the canvas here.
    dock_panel_rects: Vec<Rect>,
}

/// Lets the ACTIVE tool, and only it, paint its marks on one drawn page (the body of
/// `CleaningHooks::draw_canvas_overlay_on_page`). An out-of-range index paints nothing.
fn draw_active_tool_page_marks(tools: &mut [Box<dyn CleaningTool>], active_tool_idx: usize, ui: &mut egui::Ui, page_idx: usize, image_rect: Rect) {
    if let Some(tool) = tools.get_mut(active_tool_idx) {
        tool.draw_page_marks(ui, page_idx, image_rect);
    }
}

/// The ACTIVE tool's scrollbar marks (the body of `CleaningHooks::canvas_scrollbar_marks`
/// before the mapping to content space). An out-of-range index asks no tool.
fn active_tool_scrollbar_marks(tools: &[Box<dyn CleaningTool>], active_tool_idx: usize) -> Vec<ToolScrollMark> {
    tools.get(active_tool_idx).map(|tool| tool.scrollbar_marks()).unwrap_or_default()
}

/// Half-height of a tool's scrollbar stripe, in points.
const TOOL_SCROLL_MARK_HALF_HEIGHT: f32 = 1.5;

/// A thin full-width stripe at `mark`'s position, or `None` when its page was not laid out
/// this frame.
fn tool_scroll_mark(ctx: &CanvasScrollbarContext<'_>, mark: ToolScrollMark) -> Option<ScrollMark> {
    let content_y = ctx.content_y(mark.page_idx, mark.v)?;
    let colour = mark.colour;
    Some(ScrollMark::custom(ScrollSpan::pixel_at(content_y), move |painter, _geometry, cell| {
        let center_y = cell.center().y;
        let stripe = Rect::from_min_max(Pos2::new(cell.left(), center_y - TOOL_SCROLL_MARK_HALF_HEIGHT), Pos2::new(cell.right(), center_y + TOOL_SCROLL_MARK_HALF_HEIGHT));
        painter.rect_filled(stripe, 0.0, colour);
    }))
}

impl CleaningHooks<'_> {
    fn draw_text_mask_overlay_on_page_if_enabled(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        page_idx: usize,
        page_rect: Rect,
        pixel_inspection_nearest: bool,
    ) {
        if !self.quick_text_mask_panel_open {
            return;
        }
        let Some(model) = self.text_mask_model.as_ref() else {
            return;
        };
        let clip_rect = ui.clip_rect().intersect(page_rect);
        if !clip_rect.is_positive() {
            return;
        }
        let painter = ui.painter().with_clip_rect(clip_rect);
        let guard = match model.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };

        let revision = guard.revision();
        if revision != *self.text_mask_synced_revision {
            *self.text_mask_synced_revision = revision;
            self.text_mask_textures.clear();
        }

        let Some(mask_page) = guard.page(page_idx) else {
            return;
        };
        if mask_page.mask_alpha.is_empty() {
            return;
        }
        let texture_options = if pixel_inspection_nearest {
            egui::TextureOptions::NEAREST
        } else {
            egui::TextureOptions::LINEAR
        };
        draw_text_mask_overlay_on_page(TextMaskOverlayDrawParams {
            textures: self.text_mask_textures,
            ctx,
            painter: &painter,
            page_idx,
            page_rect,
            mask_size: mask_page.mask_size,
            mask_alpha: &mask_page.mask_alpha,
            current_frame: ctx.cumulative_frame_nr(),
            texture_options,
        });
    }
}

impl CanvasHooks for CleaningHooks<'_> {
    /// Runs the «Клининг» tab's panel dock: the canvas' own «Лента» plus this tab's
    /// six — «Клин», «Инструменты клина», «Выбранный инструмент», «Быстрый клин
    /// найденного текста», «Редактор области» and «Библиотека знаков». The last
    /// three are conditional and are declared on every frame all the same, hidden
    /// through `.visible(..)`: an undeclared tab loses its panel and is re-seeded a
    /// fresh one on the next open.
    ///
    /// Implemented here, rather than after `canvas.draw` returns, for two reasons:
    /// the «Лента» body edits canvas settings and must land BEFORE
    /// `publish_canvas_settings` (which runs at the end of `CanvasView::draw`), and
    /// all three canvas tabs then run their dock at the same point of the frame with
    /// the same dock-area rule. It must also run on EVERY frame this tab is active:
    /// the dock's detached sub-windows are immediate viewports kept alive by
    /// `PanelDock::end` (this tab hosts the dock: `StudioTab::default_dock_layout`,
    /// `studio_tab.rs`).
    fn draw_canvas_overlay_top_left(
        &mut self,
        ctx: &egui::Context,
        canvas_rect: Rect,
        canvas: &mut CanvasView,
        _project: &ProjectData,
        status: CanvasUiStatus,
        panel_dock: &mut PanelDockState,
    ) {
        panel_dock.ensure_default_layout(AppTab::Cleaning.key(), cleaning_default_dock_layout);
        // Measured BEFORE the context takes the tool list: the tab's width floor is
        // a property of the captions it is about to draw, and `min_size` is re-read
        // fresh every frame, so a language switch moves it with no invalidation path
        // of its own.
        let style = ctx.style_of(ctx.theme());
        let scrollbar_reserve = cleaning_scrollbar_reserve(&style);
        let tools_min_size = egui::vec2(
            cleaning_tab_outer_width(
                drawn_tool_indices().filter_map(|idx| {
                    self.tools.get(idx).map(|tool| {
                        cleaning_tool_button_width(
                            ctx,
                            &style,
                            tool.title(),
                            tool.ai_requirement().and_then(cleaning_tool_marker),
                        )
                    })
                }),
                scrollbar_reserve,
            ),
            CLEANING_TOOLS_TAB_MIN_HEIGHT_PX,
        );
        let (clean_min_size, clean_initial_size) = cleaning_clean_tab_size_bounds(ctx, &style);
        let (quick_clean_min_size, quick_clean_initial_size) =
            cleaning_quick_clean_tab_size_bounds(ctx, &style);
        let quick_clean_panel_open = self.quick_text_mask_panel_open;
        // Asked BEFORE the context borrows the tool list, like every other per-frame
        // measurement above: `wants_main_panel` is a property of the active tool and
        // is re-read every frame, so a tool switch moves the panel with no
        // invalidation path of its own.
        let area_editor_panel_wanted = self
            .tools
            .get(self.active_tool_idx)
            .is_some_and(|tool| tool.wants_main_panel());
        // Same rule, same reason: the tool is the ONE source of truth for this panel's
        // visibility and is re-asked every frame.
        let library_panel_wanted = self
            .tools
            .get(self.active_tool_idx)
            .is_some_and(|tool| tool.wants_library_panel());
        let mut cx = CleaningDockCx {
            canvas,
            total_pages: status.total_pages,
            tools: &mut *self.tools,
            active_tool_idx: self.active_tool_idx,
            quick_clean_panel_open,
            quick_clean_spread_radius_px: &mut *self.quick_clean_spread_radius_px,
            quick_clean_uneven_background_tool: &mut *self.quick_clean_uneven_background_tool,
            quick_clean_job_in_progress: self.quick_clean_job_in_progress,
            quick_clean_progress: self.quick_clean_progress,
            quick_clean_status_text: self.quick_clean_status_text,
            text_mask_load_in_progress: self.text_mask_load_in_progress,
            text_mask_load_status: self.text_mask_load_status,
            clean_status: self.clean_status,
            labels: self.labels,
            out: &mut self.dock_out,
        };
        let mut dock = PanelDock::begin(
            ctx,
            panel_dock,
            DockArea {
                rect: ms_canvas::dock_area_rect(canvas_rect),
                layout_key: AppTab::Cleaning.key(),
            },
        );
        // The canvas owns this declaration; «Клининг» only says where its context
        // keeps the canvas and the page count.
        ms_canvas::declare_ribbon_tab(&mut dock, |cx: &mut CleaningDockCx<'_>| {
            (&mut *cx.canvas, cx.total_pages)
        });
        dock.tab(CLEANING_CLEAN_TAB)
            .title(|| t!("cleaning.tab.clean_tab"))
            .min_size(clean_min_size)
            .initial_size(clean_initial_size)
            .show(draw_clean_tab_body);
        dock.tab(CLEANING_TOOLS_TAB)
            .title(|| t!("cleaning.tab.tools_heading"))
            .min_size(tools_min_size)
            .initial_size(CLEANING_TOOLS_TAB_INITIAL_SIZE_PX)
            .show(draw_tools_tab_body);
        dock.tab(CLEANING_ACTIVE_TOOL_TAB)
            .title(|| t!("cleaning.tab.active_tool_tab"))
            .min_size(CLEANING_ACTIVE_TOOL_TAB_MIN_SIZE_PX)
            .initial_size(CLEANING_ACTIVE_TOOL_TAB_INITIAL_SIZE_PX)
            .show(draw_active_tool_tab_body);
        // Declared on EVERY frame, visible only while the toggle is on: a hidden tab
        // keeps its slot in the layout and only its panel is skipped, so closing and
        // reopening it returns it to wherever the user put it. Skipping the
        // declaration instead would make the dock treat it as another program tab's
        // and, on the next open, seed it a fresh panel.
        dock.tab(CLEANING_QUICK_CLEAN_TAB)
            .title(|| t!("cleaning.tab.quick_clean_heading"))
            .visible(quick_clean_panel_open)
            .min_size(quick_clean_min_size)
            .initial_size(quick_clean_initial_size)
            .show(draw_quick_clean_tab_body);
        // Declared on EVERY frame for the same reason as the quick-clean tab, and
        // visible only while the active tool asks for it. Hiding it costs the other
        // panels nothing: it is the last link of the left chain, so `frame_layout`
        // drops it with no dependant to re-anchor.
        dock.tab(CLEANING_AREA_EDITOR_TAB)
            .title(|| t!("cleaning.tab.area_editor_tab"))
            .visible(area_editor_panel_wanted)
            .min_size(CLEANING_AREA_EDITOR_TAB_MIN_SIZE_PX)
            .initial_size(CLEANING_AREA_EDITOR_TAB_INITIAL_SIZE_PX)
            // The engine's progress and the «Обработать» section stay on screen however far
            // the parameters are scrolled; the panel keeps its height and only the scroll
            // viewport between them gets shorter.
            .pinned_top(draw_area_editor_tab_top)
            .pinned_bottom(draw_area_editor_tab_bottom)
            .show(draw_area_editor_tab_body);
        // The third conditional tab, declared every frame like the other two. Hiding
        // it hands its own `{«Лента», Bottom, 0.0}` anchor down to «Редактор области»
        // (`DockLayout::remove_panel`), which is exactly where that panel sat before
        // this tab existed.
        dock.tab(CLEANING_WATERMARK_LIBRARY_TAB)
            .title(|| t!("cleaning.tab.watermark_library_tab"))
            .visible(library_panel_wanted)
            .min_size(CLEANING_WATERMARK_LIBRARY_TAB_MIN_SIZE_PX)
            .initial_size(CLEANING_WATERMARK_LIBRARY_TAB_INITIAL_SIZE_PX)
            .show(draw_watermark_library_tab_body);
        // MAIN-WINDOW panels only, by construction: `drawn_panels` never reports a
        // panel the user detached into a sub-window, whose rect lives in that
        // window's own frame and would carve a dead zone out of this window's
        // top-left corner (`PanelDockOutput`).
        let out = dock.end(&mut cx);
        self.dock_panel_rects
            .extend(out.drawn_panels().map(|(_, rect)| rect));
    }

    fn draw_canvas_mask_overlay_on_page(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        page_idx: usize,
        image_rect: Rect,
        zoom: f32,
    ) {
        // Mask sampling follows pixel inspection so a magnified source pixel
        // looks identical across source, clean overlay, and text mask.
        let pixel_inspection_nearest =
            ms_canvas::pixel_inspection_recommended_for(zoom, ctx.pixels_per_point());
        self.draw_text_mask_overlay_on_page_if_enabled(
            ui,
            ctx,
            page_idx,
            image_rect,
            pixel_inspection_nearest,
        );
    }

    /// Forwards the per-page paint pass to the active tool's `CleaningTool::draw_page_marks`.
    fn draw_canvas_overlay_on_page(
        &mut self,
        ui: &mut egui::Ui,
        _ctx: &egui::Context,
        page_idx: usize,
        image_rect: Rect,
        _zoom: f32,
    ) {
        draw_active_tool_page_marks(self.tools, self.active_tool_idx, ui, page_idx, image_rect);
    }

    /// The active tool's `CleaningTool::scrollbar_marks`, mapped to content space.
    fn canvas_scrollbar_marks(&mut self, ctx: &CanvasScrollbarContext<'_>) -> Vec<ScrollMark> {
        active_tool_scrollbar_marks(self.tools, self.active_tool_idx).into_iter().filter_map(|mark| tool_scroll_mark(ctx, mark)).collect()
    }

    fn should_hide_on_top_bubble(
        &mut self,
        page_idx: usize,
        _bubble: &ms_project::Bubble,
        bubble_rect: Rect,
    ) -> bool {
        self.cursor_occluder.is_some_and(|occluder| {
            occluder.page_idx == page_idx
                && circle_intersects_rect(
                    occluder.center_scene_pos,
                    occluder.radius_scene,
                    bubble_rect,
                )
        })
    }

    fn should_hide_aside_bubble_line(
        &mut self,
        page_idx: usize,
        _bubble: &ms_project::Bubble,
        line_start: Pos2,
        line_end: Pos2,
    ) -> bool {
        self.cursor_occluder.is_some_and(|occluder| {
            occluder.page_idx == page_idx
                && circle_intersects_segment(
                    occluder.center_scene_pos,
                    occluder.radius_scene,
                    line_start,
                    line_end,
                )
        })
    }
}

fn circle_intersects_rect(center: Pos2, radius: f32, rect: Rect) -> bool {
    let closest = Pos2::new(
        center.x.clamp(rect.left(), rect.right()),
        center.y.clamp(rect.top(), rect.bottom()),
    );
    center.distance_sq(closest) <= radius * radius
}

fn circle_intersects_segment(center: Pos2, radius: f32, start: Pos2, end: Pos2) -> bool {
    distance_sq_to_segment(center, start, end) <= radius * radius
}

fn distance_sq_to_segment(point: Pos2, start: Pos2, end: Pos2) -> f32 {
    let segment = end - start;
    let segment_len_sq = segment.length_sq();
    if segment_len_sq <= f32::EPSILON {
        return point.distance_sq(start);
    }
    let t = ((point - start).dot(segment) / segment_len_sq).clamp(0.0, 1.0);
    let projection = start + segment * t;
    point.distance_sq(projection)
}

fn run_quick_text_clean_on_page(
    task: QuickTextCleanTask,
    spread_radius_px: usize,
    uneven_tool: UnevenBackgroundTool,
) -> QuickTextCleanPageResult {
    let page_idx = task.page_idx;
    match run_quick_text_clean_on_page_impl(task, spread_radius_px, uneven_tool) {
        Ok(result) => result,
        Err(error) => QuickTextCleanPageResult {
            page_idx,
            patch: None,
            regions_total: 0,
            regions_filled: 0,
            regions_skipped: 0,
            regions_partial: 0,
            error: Some(error),
            missing_mask: false,
        },
    }
}

fn run_quick_text_clean_on_page_impl(
    task: QuickTextCleanTask,
    spread_radius_px: usize,
    uneven_tool: UnevenBackgroundTool,
) -> Result<QuickTextCleanPageResult, String> {
    let page_idx = task.page_idx;
    let base_rgba = image::open(&task.page_path)
        .map_err(|err| {
            tf!("cleaning.tab.open_page_error", path = task.page_path.display(), err = err)
        })?
        .to_rgba8();
    // `image` dimensions are u32; widening to usize is lossless on the supported 64-bit
    // targets. try_from keeps the narrowing-back path (below) honest and degrades a
    // pathological dimension to 0, which the engine treats as an empty page.
    let width = usize::try_from(base_rgba.width()).unwrap_or(0);
    let height = usize::try_from(base_rgba.height()).unwrap_or(0);
    let Some(mask_page) = resolve_quick_clean_mask_page(&task) else {
        return Ok(QuickTextCleanPageResult {
            page_idx,
            patch: None,
            regions_total: 0,
            regions_filled: 0,
            regions_skipped: 0,
            regions_partial: 0,
            error: None,
            missing_mask: true,
        });
    };
    if mask_page.mask_alpha.is_empty() {
        return Ok(QuickTextCleanPageResult {
            page_idx,
            patch: None,
            regions_total: 0,
            regions_filled: 0,
            regions_skipped: 0,
            regions_partial: 0,
            error: None,
            missing_mask: true,
        });
    }

    // Detector blocks live in source-page pixel space (`mask_page.source_size`).
    // Autoclean operates in page-pixel space (`width`/`height` of the opened page),
    // which is the SAME space the mask is resized into below. Blocks must therefore be
    // scaled by the source->page transform, NOT by the mask->page resize (mask_size ->
    // page). When source_size already equals the page size (the normal case) this is the
    // identity. See the plan's "Data plumbing" note.
    let blocks_page_space = mask_page.blocks.as_ref().map(|blocks| {
        scale_blocks_source_to_page(blocks, mask_page.source_size, width, height)
    });

    // Narrow the page size back to u32 for the mask-size comparison. `width`/`height`
    // originate from a u32 image dimension, so try_from cannot actually fail here; the
    // saturating fallback only guards against a future oversized source.
    let page_size_u32 = [
        u32::try_from(width).unwrap_or(u32::MAX),
        u32::try_from(height).unwrap_or(u32::MAX),
    ];
    let mut binary_mask = mask_page.mask_alpha;
    if mask_page.mask_size != page_size_u32 {
        binary_mask = resize_binary_mask_nearest(
            &binary_mask,
            mask_page.mask_size[0] as usize,
            mask_page.mask_size[1] as usize,
            width,
            height,
        );
    }
    for value in &mut binary_mask {
        *value = if *value > 0 { 255 } else { 0 };
    }

    let outcome = autoclean_page(
        &base_rgba,
        &binary_mask,
        width,
        height,
        spread_radius_px,
        uneven_tool,
        blocks_page_space.as_deref(),
    )
    .map_err(|err| match err {
        AutocleanInputError::PageTooLarge { width, height } => {
            tf!("cleaning.tab.quick_clean_page_too_large_error", width = width, height = height)
        }
        AutocleanInputError::MaskSizeMismatch { .. } => t!("cleaning.inpaint.size_mismatch_error").to_string(),
    })?;
    let has_patch = outcome.patch.pixels.iter().any(|px| px.a() > 0);
    Ok(QuickTextCleanPageResult {
        page_idx,
        patch: has_patch.then_some(outcome.patch),
        regions_total: outcome.regions_total,
        regions_filled: outcome.regions_filled,
        regions_skipped: outcome.regions_skipped,
        regions_partial: outcome.regions_partial,
        error: None,
        missing_mask: false,
    })
}

/// Scale detector blocks from source-page pixel space to page-pixel space.
///
/// `blocks` are `[x1, y1, x2, y2]` in `source_size` pixel space. When `source_size`
/// already matches `page_w`/`page_h` (the normal case) the boxes are returned
/// unchanged; otherwise each edge is scaled by the source->page ratio, flooring the
/// min corner and ceiling the max corner to preserve a covering rect. This is the
/// source->page transform only — the mask nearest-resize (mask_size -> page) never
/// touches blocks.
///
/// Returns NO blocks (an empty vector) when the source size is degenerate (zero width
/// or height) — a zero dimension defines no scale factor, so the caller must fall back
/// to the cluster bbox rather than pass the boxes through unscaled. Individual boxes
/// whose scaled edges are non-finite or fall outside the `i32` range are dropped (the
/// same graceful degrade); an all-dropped set also falls back to the cluster bbox.
fn scale_blocks_source_to_page(
    blocks: &[[i32; 4]],
    source_size: [u32; 2],
    page_w: usize,
    page_h: usize,
) -> Vec<[i32; 4]> {
    let (sw, sh) = (source_size[0], source_size[1]);
    // A degenerate source size cannot define a scale factor. Drop the blocks (return
    // none, NOT the unscaled set) so candidate B falls back to the cluster bbox.
    if sw == 0 || sh == 0 {
        return Vec::new();
    }
    // Identity fast path ONLY for an exact nonzero size match.
    if usize::try_from(sw) == Ok(page_w) && usize::try_from(sh) == Ok(page_h) {
        return blocks.to_vec();
    }
    // Page dims come from a decoded image (<= u32::MAX). If they somehow do not fit u32
    // we cannot form a scale — drop the blocks (graceful: cluster-bbox fallback).
    let (Ok(pw), Ok(ph)) = (u32::try_from(page_w), u32::try_from(page_h)) else {
        return Vec::new();
    };
    let (fx, fy) = (f64::from(pw) / f64::from(sw), f64::from(ph) / f64::from(sh));
    blocks
        .iter()
        .filter_map(|&[x1, y1, x2, y2]| {
            Some([
                scale_edge_to_i32(f64::from(x1) * fx, false)?,
                scale_edge_to_i32(f64::from(y1) * fy, false)?,
                scale_edge_to_i32(f64::from(x2) * fx, true)?,
                scale_edge_to_i32(f64::from(y2) * fy, true)?,
            ])
        })
        .collect()
}

/// Round a scaled block edge to `i32`, rejecting values that cannot be represented.
///
/// `ceil` rounds up (max corner) versus down (min corner) so the integer rect still
/// covers the float rect. Returns `None` when `value` is non-finite or its rounded form
/// falls outside the `i32` range, so the caller drops that block instead of wrapping a
/// stray coordinate into a valid-looking box.
fn scale_edge_to_i32(value: f64, ceil: bool) -> Option<i32> {
    if !value.is_finite() {
        return None;
    }
    let rounded = if ceil { value.ceil() } else { value.floor() };
    if rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
        return None;
    }
    // Bounds-checked, integral f64 -> i32: exact, no truncation.
    Some(rounded as i32)
}


/// The mask the quick text clean of `task` works from: the shared model's page, else the
/// stored detector mask (`text_mask_storage`, with its recorded sizes; no blocks, so autoclean
/// uses the cluster bbox). `None` when neither exists or the stored one cannot be read (logged).
fn resolve_quick_clean_mask_page(task: &QuickTextCleanTask) -> Option<TextMaskLoadPage> {
    if let Some(mask) = task.mask_from_model.as_ref() {
        return Some(mask.clone());
    }
    match read_stored_text_mask(&task.storage_dir, task.page_idx) {
        Ok(stored) => stored.map(|stored| TextMaskLoadPage {
            page_idx: task.page_idx,
            source_size: stored.source_size,
            mask_size: stored.mask_size,
            mask_alpha: stored.mask_alpha,
            blocks: None,
        }),
        Err(error) => {
            ms_log::runtime_log::log_warn(format!("[cleaning] quick text clean: the stored mask of page {} cannot be used: {error}", task.page_idx));
            None
        }
    }
}

fn resize_binary_mask_nearest(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Vec<u8> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || src.is_empty() {
        return vec![0u8; dst_w.saturating_mul(dst_h)];
    }
    let mut out = vec![0u8; dst_w.saturating_mul(dst_h)];
    for y in 0..dst_h {
        let sy = y.saturating_mul(src_h) / dst_h;
        for x in 0..dst_w {
            let sx = x.saturating_mul(src_w) / dst_w;
            let sidx = sy.saturating_mul(src_w).saturating_add(sx);
            let didx = y.saturating_mul(dst_w).saturating_add(x);
            out[didx] = src.get(sidx).copied().unwrap_or(0);
        }
    }
    out
}

fn resize_color_image_nearest(
    src: &egui::ColorImage,
    dst_w: usize,
    dst_h: usize,
) -> egui::ColorImage {
    if src.size[0] == 0 || src.size[1] == 0 || dst_w == 0 || dst_h == 0 {
        return egui::ColorImage::filled([dst_w.max(1), dst_h.max(1)], egui::Color32::TRANSPARENT);
    }
    let src_w = src.size[0];
    let src_h = src.size[1];
    let mut out = egui::ColorImage::filled([dst_w, dst_h], egui::Color32::TRANSPARENT);
    for y in 0..dst_h {
        let sy = y.saturating_mul(src_h) / dst_h;
        for x in 0..dst_w {
            let sx = x.saturating_mul(src_w) / dst_w;
            let sidx = sy.saturating_mul(src_w).saturating_add(sx);
            let didx = y.saturating_mul(dst_w).saturating_add(x);
            if let (Some(src_px), Some(dst_px)) = (src.pixels.get(sidx), out.pixels.get_mut(didx)) {
                *dst_px = *src_px;
            }
        }
    }
    out
}

fn load_text_masks_from_storage(
    storage_dir: &Path,
    page_indices: &[usize],
) -> Result<TextMaskLoadResult, String> {
    if !storage_dir.exists() {
        return Ok(TextMaskLoadResult {
            pages: Vec::new(),
            loaded: 0,
            missing: page_indices.len(),
            failed: 0,
        });
    }

    let mut pages = Vec::<TextMaskLoadPage>::new();
    let mut loaded = 0usize;
    let mut missing = 0usize;
    let mut failed = 0usize;

    for page_idx in page_indices {
        match read_stored_text_mask(storage_dir, *page_idx) {
            Ok(Some(stored)) => {
                pages.push(TextMaskLoadPage {
                    page_idx: *page_idx,
                    // Display-cache load: the mask with its recorded sizes, no detector blocks.
                    source_size: stored.source_size,
                    mask_size: stored.mask_size,
                    mask_alpha: stored.mask_alpha,
                    blocks: None,
                });
                loaded = loaded.saturating_add(1);
            }
            Ok(None) => missing = missing.saturating_add(1),
            Err(error) => {
                ms_log::runtime_log::log_warn(format!("[cleaning] the stored text mask of page {page_idx} cannot be loaded: {error}"));
                failed = failed.saturating_add(1);
            }
        }
    }

    Ok(TextMaskLoadResult {
        pages,
        loaded,
        missing,
        failed,
    })
}

struct TextMaskOverlayDrawParams<'a> {
    textures: &'a mut HashMap<usize, TextMaskTexturePage>,
    ctx: &'a egui::Context,
    painter: &'a egui::Painter,
    page_idx: usize,
    page_rect: Rect,
    mask_size: [u32; 2],
    mask_alpha: &'a [u8],
    current_frame: u64,
    texture_options: egui::TextureOptions,
}

/// Draws page `page_idx`'s text mask over `page_rect`, building or refreshing its cached tiles in
/// `textures` first. Draws nothing for an empty mask, a zero size, or a `mask_alpha` whose length
/// is not `width * height`; a grid that cannot be built is logged once and the page stays blank.
fn draw_text_mask_overlay_on_page(params: TextMaskOverlayDrawParams<'_>) {
    let TextMaskOverlayDrawParams {
        textures,
        ctx,
        painter,
        page_idx,
        page_rect,
        mask_size,
        mask_alpha,
        current_frame,
        texture_options,
    } = params;
    if mask_alpha.is_empty() {
        return;
    }
    let mask_w = mask_size[0] as usize;
    let mask_h = mask_size[1] as usize;
    if mask_w == 0 || mask_h == 0 {
        return;
    }
    let expected_len = mask_w.saturating_mul(mask_h);
    if expected_len == 0 || expected_len != mask_alpha.len() {
        return;
    }

    // A new mask size starts a fresh tile set; a sampling switch (pixel inspection) re-uploads
    // the tiles in place, so the mask matches the source / overlay sampling.
    let size = [mask_w, mask_h];
    if textures.get(&page_idx).is_none_or(|page| page.size != size) {
        textures.insert(page_idx, TextMaskTexturePage::new(page_idx, size, texture_options));
    }
    let Some(page_tex) = textures.get_mut(&page_idx) else {
        return;
    };
    page_tex.last_used_frame = current_frame;
    page_tex.image.set_options(texture_options);
    // Every tile is built and uploaded on the first draw (unlimited budget), as the overlay always
    // did; later draws upload nothing until the size, the sampling or the model revision changes.
    let mut source = |_: &TileGrid, _: usize, rect: PxRect| {
        TileContent::Image(Arc::new(build_text_mask_tile_image(size, mask_alpha, rect.x, rect.y, rect.width, rect.height)))
    };
    // A grid error is logged once by the owner and latched for this geometry: the page draws
    // nothing until the mask size changes or the cache is cleared.
    let what = || format!("cleaning: the text mask overlay of page {page_idx}");
    if page_tex.image.sync_with_logged(ctx, size, &mut source, &mut UploadBudget::unlimited(), what).is_none() {
        return;
    }
    // Viewport cull: the painter is already clipped to the visible page region, so tiles whose
    // destination rect misses it are skipped (partially visible edge tiles are kept).
    page_tex.image.paint_fitted_clipped(painter, page_rect, Color32::WHITE);
}

/// GPU bytes of `page_tex`'s resident tiles (RGBA, 4 bytes per pixel).
fn text_mask_texture_page_estimated_bytes(page_tex: &TextMaskTexturePage) -> u64 {
    u64::try_from(page_tex.image.resident_bytes()).unwrap_or(u64::MAX)
}

fn build_text_mask_tile_image(
    size: [usize; 2],
    alpha: &[u8],
    origin_x: usize,
    origin_y: usize,
    tile_w: usize,
    tile_h: usize,
) -> egui::ColorImage {
    let full_w = size[0];
    let mut raw = vec![0u8; tile_w.saturating_mul(tile_h).saturating_mul(4)];
    for ty in 0..tile_h {
        let sy = origin_y + ty;
        let row_off = sy.saturating_mul(full_w);
        for tx in 0..tile_w {
            let sx = origin_x + tx;
            let src_idx = row_off.saturating_add(sx);
            let dst_idx = ty
                .saturating_mul(tile_w)
                .saturating_add(tx)
                .saturating_mul(4);
            let src_alpha = alpha.get(src_idx).copied().unwrap_or(0);
            let a = ((src_alpha as u16 * TEXT_MASK_VISUAL_ALPHA_MAX as u16) / 255) as u8;
            raw[dst_idx] = a;
            raw[dst_idx + 1] = 0;
            raw[dst_idx + 2] = 0;
            raw[dst_idx + 3] = a;
        }
    }
    egui::ColorImage::from_rgba_premultiplied([tile_w, tile_h], &raw)
}

#[cfg(test)]
mod tests {
    use super::{
        AREA_EDIT_TOOL_INDICES, BRUSH_TOOL_INDICES, CLEANING_ACTIVE_TOOL_TAB,
        CLEANING_AREA_EDITOR_TAB, CLEANING_CLEAN_TAB, CLEANING_PANEL_CHROME_WIDTH_PX,
        CLEANING_QUICK_CLEAN_TAB, CLEANING_TOOLS_TAB, CLEANING_WATERMARK_LIBRARY_TAB,
        CleaningTabState, MASK_REMOVAL_TOOL_INDICES, cleaning_default_dock_layout,
        active_tool_scrollbar_marks, cleaning_row_width, cleaning_tab_outer_width, cursor_anchor_pos, draw_active_tool_page_marks,
        drawn_tool_indices, scale_blocks_source_to_page, scale_edge_to_i32,
    };
    use crate::tools::{CleaningTool, ToolScrollMark};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use crate::input::StrokeModes;
    use crate::tools::StrokePoint;
    use ms_canvas::CANVAS_RIBBON_TAB;
    use ms_widgets::panel_dock::{DockEdge, PanelAnchor, PanelId};
    use egui::{Pos2, Rect, Vec2};
    use std::collections::BTreeSet;

    /// A tool stub that counts its `draw_page_marks` calls and remembers the last page.
    struct MarkCountingTool {
        calls: Arc<AtomicUsize>,
        last_page: Arc<AtomicUsize>,
    }

    impl CleaningTool for MarkCountingTool {
        fn title(&self) -> &'static str {
            "mark-counting stub"
        }

        fn draw_page_marks(&mut self, _ui: &mut egui::Ui, page_idx: usize, _image_rect: Rect) {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.last_page.store(page_idx, Ordering::Relaxed);
        }
    }

    /// The per-page paint hook reaches the ACTIVE tool and no other; an index past the tool
    /// list paints nothing.
    #[test]
    fn the_page_marks_hook_reaches_only_the_active_tool() {
        let counters: Vec<(Arc<AtomicUsize>, Arc<AtomicUsize>)> = (0..3).map(|_| (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(usize::MAX)))).collect();
        let mut tools: Vec<Box<dyn CleaningTool>> = counters
            .iter()
            .map(|(calls, last_page)| Box::new(MarkCountingTool { calls: Arc::clone(calls), last_page: Arc::clone(last_page) }) as Box<dyn CleaningTool>)
            .collect();
        let ctx = egui::Context::default();
        let image_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 200.0));
        // No painter applies this frame's font-atlas upload here.
        ctx.run_ui(egui::RawInput::default(), |ui| {
            draw_active_tool_page_marks(&mut tools, 1, ui, 4, image_rect);
            draw_active_tool_page_marks(&mut tools, 1, ui, 5, image_rect);
            draw_active_tool_page_marks(&mut tools, 7, ui, 6, image_rect);
        })
        .drop_without_applying_deltas();
        let calls: Vec<usize> = counters.iter().map(|(calls, _)| calls.load(Ordering::Relaxed)).collect();
        assert_eq!(calls, vec![0, 2, 0]);
        assert_eq!(counters[1].1.load(Ordering::Relaxed), 5, "the active tool saw the last drawn page");
    }

    /// A tool stub that asks for one scrollbar mark on its own page.
    struct ScrollMarkTool {
        page_idx: usize,
    }

    impl CleaningTool for ScrollMarkTool {
        fn title(&self) -> &'static str {
            "scroll-mark stub"
        }

        fn scrollbar_marks(&self) -> Vec<ToolScrollMark> {
            vec![ToolScrollMark { page_idx: self.page_idx, v: 0.5, colour: egui::Color32::WHITE }]
        }
    }

    /// The scrollbar-marks hook asks the ACTIVE tool and no other; an index past the tool list
    /// asks nobody.
    #[test]
    fn the_scrollbar_marks_hook_asks_only_the_active_tool() {
        let tools: Vec<Box<dyn CleaningTool>> = (0..3).map(|page_idx| Box::new(ScrollMarkTool { page_idx }) as Box<dyn CleaningTool>).collect();
        let marks = active_tool_scrollbar_marks(&tools, 1);
        assert_eq!(marks, vec![ToolScrollMark { page_idx: 1, v: 0.5, colour: egui::Color32::WHITE }]);
        assert!(active_tool_scrollbar_marks(&tools, 7).is_empty());
    }

    /// A finger long-press drag gives egui no pointer (the router claims the touch), so the
    /// region tools' rubber band is drawn only when the finger point anchors the cursor; it
    /// must win over a stale mouse hover too.
    #[test]
    fn the_finger_selection_point_anchors_the_cursor_first() {
        let point = |x: f32| StrokePoint { page_idx: 0, scene_pos: Pos2::new(x, 1.0), modes: StrokeModes::default() };
        let (finger, interact, hover, stroke) = (point(1.0), Pos2::new(2.0, 1.0), Pos2::new(3.0, 1.0), point(4.0));
        assert_eq!(cursor_anchor_pos(Some(finger), None, None, None), Some(finger.scene_pos));
        assert_eq!(cursor_anchor_pos(Some(finger), Some(interact), Some(hover), Some(stroke)), Some(finger.scene_pos));
        assert_eq!(cursor_anchor_pos(None, Some(interact), Some(hover), Some(stroke)), Some(interact));
        assert_eq!(cursor_anchor_pos(None, None, Some(hover), Some(stroke)), Some(hover));
        assert_eq!(cursor_anchor_pos(None, None, None, Some(stroke)), Some(stroke.scene_pos));
        assert_eq!(cursor_anchor_pos(None, None, None, None), None);
    }

    /// The default arrangement is the one the dock is handed on a first run AND the
    /// dictionary `panel_dock::persist` resolves stored tab keys against, so it has
    /// to be well-formed and to name every tab this program tab can declare.
    #[test]
    fn the_default_dock_layout_places_the_seven_cleaning_panels() {
        let layout = cleaning_default_dock_layout();
        assert_eq!(layout.validate(), Ok(()));
        assert_eq!(layout.panels().len(), 7);

        // «Лента» holds the LEFT viewport edge, and keeps the id every canvas program
        // tab's builder gives it, so a user who already arranged the ribbon under an
        // earlier build finds their panel where they left it.
        let ribbon = layout
            .panel(PanelId::new(0))
            .expect("the ribbon panel exists");
        assert_eq!(ribbon.tabs, vec![CANVAS_RIBBON_TAB]);
        assert_eq!(
            ribbon.anchor,
            PanelAnchor::ViewportEdge {
                edge: DockEdge::Left,
                along: 0.0,
            }
        );

        // «Библиотека знаков» hangs UNDER the ribbon. Anchoring it to the ribbon's
        // `Left` instead would place it outside the dock area and un-flush the whole
        // chain, and giving it the viewport edge would make the ribbon depend on a
        // panel that is hidden for every tool but one.
        let watermark_library = layout
            .panel(PanelId::new(6))
            .expect("the watermark-library panel exists");
        assert_eq!(watermark_library.tabs, vec![CLEANING_WATERMARK_LIBRARY_TAB]);
        assert_eq!(
            watermark_library.anchor,
            PanelAnchor::Panel {
                target: PanelId::new(0),
                edge: DockEdge::Bottom,
                align: 0.0,
            }
        );

        // «Редактор области» continues that column under the library panel rather
        // than taking the ribbon's `Bottom` slot a second time: two panels sharing a
        // target+edge+align solve to the SAME rect and the second one is buried.
        let area_editor = layout
            .panel(PanelId::new(5))
            .expect("the area-editor panel exists");
        assert_eq!(area_editor.tabs, vec![CLEANING_AREA_EDITOR_TAB]);
        assert_eq!(
            area_editor.anchor,
            PanelAnchor::Panel {
                target: PanelId::new(6),
                edge: DockEdge::Bottom,
                align: 0.0,
            }
        );

        // «Клин» reproduces the island, which floated to the RIGHT of the canvas
        // controls the ribbon replaced.
        let clean = layout
            .panel(PanelId::new(1))
            .expect("the clean panel exists");
        assert_eq!(clean.tabs, vec![CLEANING_CLEAN_TAB]);
        assert_eq!(
            clean.anchor,
            PanelAnchor::Panel {
                target: PanelId::new(0),
                edge: DockEdge::Right,
                align: 0.0,
            }
        );

        // The two tool tabs reproduce the tool window at the right edge, one under
        // the other — where the `ui.separator()` used to split it.
        let tools = layout
            .panel(PanelId::new(2))
            .expect("the tools panel exists");
        assert_eq!(tools.tabs, vec![CLEANING_TOOLS_TAB]);
        assert_eq!(
            tools.anchor,
            PanelAnchor::ViewportEdge {
                edge: DockEdge::Right,
                along: 0.0,
            }
        );
        let active_tool = layout
            .panel(PanelId::new(3))
            .expect("the active-tool panel exists");
        assert_eq!(active_tool.tabs, vec![CLEANING_ACTIVE_TOOL_TAB]);
        assert_eq!(
            active_tool.anchor,
            PanelAnchor::Panel {
                target: PanelId::new(2),
                edge: DockEdge::Bottom,
                align: 0.0,
            }
        );

        // The quick-clean panel hangs off «Клин», where the button that opens it
        // lives. It is the only conditional panel here, and it must not share an
        // anchor with the other `Bottom` one: identical target+edge+align would lay
        // the two on exactly the same rect.
        let quick_clean = layout
            .panel(PanelId::new(4))
            .expect("the quick-clean panel exists");
        assert_eq!(quick_clean.tabs, vec![CLEANING_QUICK_CLEAN_TAB]);
        assert_eq!(
            quick_clean.anchor,
            PanelAnchor::Panel {
                target: PanelId::new(1),
                edge: DockEdge::Bottom,
                align: 0.0,
            }
        );
        // The four `Bottom` anchors must name four DIFFERENT targets: an identical
        // target+edge+align lays two panels on exactly the same rect, and the model
        // does not refuse it.
        let bottom_anchors = [
            quick_clean.anchor,
            active_tool.anchor,
            area_editor.anchor,
            watermark_library.anchor,
        ];
        for (i, anchor_a) in bottom_anchors.iter().enumerate() {
            for anchor_b in &bottom_anchors[i + 1..] {
                assert_ne!(
                    anchor_a, anchor_b,
                    "two Bottom anchors share a target+edge+align: {anchor_a:?}"
                );
            }
        }

        // Every panel is content-sized: they take their width from their tabs' own
        // `min_size`, which is measured per frame from the captions.
        for id in [0, 1, 2, 3, 4, 5, 6].map(PanelId::new) {
            let panel = layout.panel(id).expect("a default panel exists");
            assert_eq!(panel.size_override, None, "{id} must stay content-sized");
        }

        // A `TabId` missing here is dropped from the user's stored arrangement on
        // every load (`panel_dock::persist::known_tabs`), so this list is the whole
        // set this program tab can declare.
        for tab in [
            CANVAS_RIBBON_TAB,
            CLEANING_CLEAN_TAB,
            CLEANING_TOOLS_TAB,
            CLEANING_ACTIVE_TOOL_TAB,
            CLEANING_QUICK_CLEAN_TAB,
            CLEANING_AREA_EDITOR_TAB,
            CLEANING_WATERMARK_LIBRARY_TAB,
        ] {
            assert!(layout.panel_of_tab(tab).is_some(), "{tab} has no panel");
        }
    }

    /// «Редактор области» is hidden for every tool but the area editor, so it must be
    /// a LEAF: dropping it may not touch the other six, in the model or on screen.
    ///
    /// `panel_dock::frame_layout` drops a panel with nothing to draw by calling
    /// `DockLayout::remove_panel`, which re-anchors every dependant to the REMOVED
    /// panel's own anchor. Nothing is anchored to this one, so that re-anchoring must
    /// have no dependants to reach — which is exactly what the anchor comparison
    /// below checks, and the solve after it checks that the six surviving panels are
    /// laid out at the very same rects with the tab gone.
    #[test]
    fn hiding_the_area_editor_leaves_every_other_panel_untouched() {
        const SURVIVORS: [PanelId; 6] = [
            PanelId::new(0),
            PanelId::new(1),
            PanelId::new(2),
            PanelId::new(3),
            PanelId::new(4),
            PanelId::new(6),
        ];
        let full = cleaning_default_dock_layout();
        let before: Vec<(PanelId, PanelAnchor)> = SURVIVORS
            .iter()
            .map(|id| {
                let panel = full.panel(*id).expect("a default panel exists");
                (*id, panel.anchor)
            })
            .collect();

        let mut hidden = full.clone();
        hidden
            .remove_panel(PanelId::new(5))
            .expect("the area-editor panel can be dropped for a frame");
        assert_eq!(hidden.validate(), Ok(()));
        assert_eq!(hidden.panels().len(), 6);
        for (id, anchor) in &before {
            let panel = hidden.panel(*id).expect("a survivor keeps its panel");
            assert_eq!(
                panel.anchor, *anchor,
                "{id} inherited an anchor from the dropped area editor"
            );
        }
        assert_eq!(
            hidden
                .panel(PanelId::new(0))
                .expect("the ribbon survives the drop")
                .anchor,
            PanelAnchor::ViewportEdge {
                edge: DockEdge::Left,
                along: 0.0,
            },
            "the ribbon keeps the left viewport edge whether or not the tab is shown"
        );

        // The same six rects with the tab gone: the model being unchanged is only
        // half the property the user sees.
        let area = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1600.0, 1000.0));
        let with = solve_default_layout(&full, area, CLEAN_TAB_WIDEST_LOCALE_WIDTH_PX);
        let without = solve_default_layout(&hidden, area, CLEAN_TAB_WIDEST_LOCALE_WIDTH_PX);
        let survivors: Vec<(PanelId, Rect)> = with
            .into_iter()
            .filter(|(id, _)| *id != PanelId::new(5))
            .collect();
        assert_eq!(
            survivors, without,
            "showing the area editor moved a panel that does not depend on it"
        );
    }

    /// «Библиотека знаков» sits BETWEEN the ribbon and «Редактор области», so hiding it
    /// is the one case in this arrangement where a dependant inherits an anchor — and
    /// what it must inherit is the ribbon's `Bottom` slot, i.e. exactly where the area
    /// editor sat before this tab existed.
    ///
    /// Both panels are conditional and the library one is hidden far more often, so
    /// this is the ORDINARY frame, not an edge case. Everything else must be untouched.
    #[test]
    fn hiding_the_library_panel_re_anchors_the_area_editor_to_the_ribbon() {
        const UNAFFECTED: [PanelId; 5] = [
            PanelId::new(0),
            PanelId::new(1),
            PanelId::new(2),
            PanelId::new(3),
            PanelId::new(4),
        ];
        let full = cleaning_default_dock_layout();
        let before: Vec<(PanelId, PanelAnchor)> = UNAFFECTED
            .iter()
            .map(|id| {
                let panel = full.panel(*id).expect("a default panel exists");
                (*id, panel.anchor)
            })
            .collect();

        let mut hidden = full.clone();
        hidden
            .remove_panel(PanelId::new(6))
            .expect("the library panel can be dropped for a frame");
        assert_eq!(hidden.validate(), Ok(()));
        assert_eq!(hidden.panels().len(), 6);
        assert_eq!(
            hidden
                .panel(PanelId::new(5))
                .expect("the area editor survives the drop")
                .anchor,
            PanelAnchor::Panel {
                target: PanelId::new(0),
                edge: DockEdge::Bottom,
                align: 0.0,
            },
            "the area editor must fall back onto the ribbon's own Bottom slot"
        );
        for (id, anchor) in &before {
            let panel = hidden.panel(*id).expect("a survivor keeps its panel");
            assert_eq!(
                panel.anchor, *anchor,
                "{id} inherited an anchor from the dropped library panel"
            );
        }

        // With BOTH conditional left-column panels gone, the other five must be laid
        // out exactly as they are with only the library one gone — the library panel
        // is a pure insertion into the column, not a reshuffle of it.
        let area = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1600.0, 1000.0));
        let mut neither = hidden.clone();
        neither
            .remove_panel(PanelId::new(5))
            .expect("the area-editor panel can be dropped for a frame");
        let without_library = solve_default_layout(&hidden, area, CLEAN_TAB_WIDEST_LOCALE_WIDTH_PX);
        let without_both = solve_default_layout(&neither, area, CLEAN_TAB_WIDEST_LOCALE_WIDTH_PX);
        let survivors: Vec<(PanelId, Rect)> = without_library
            .into_iter()
            .filter(|(id, _)| *id != PanelId::new(5))
            .collect();
        assert_eq!(
            survivors, without_both,
            "the area editor moved a panel that does not depend on it"
        );
    }

    /// What the user asked for: «Редактор области» opens directly UNDER «Лента», left
    /// edges flush, and never beside it or on top of it.
    #[test]
    fn the_left_column_panels_open_directly_under_the_ribbon() {
        // Two frames, because the left column holds two conditional panels and the
        // claim is about each one's ORDINARY frame: «Библиотека знаков» takes the
        // ribbon's Bottom slot, and «Редактор области» takes it back whenever the
        // library panel is hidden — which is every frame but the one the user opened
        // it on.
        let full = cleaning_default_dock_layout();
        let mut library_hidden = full.clone();
        library_hidden
            .remove_panel(PanelId::new(6))
            .expect("the library panel can be dropped for a frame");
        for (frame, layout, under_ribbon) in [
            ("library panel open", &full, PanelId::new(6)),
            ("library panel hidden", &library_hidden, PanelId::new(5)),
        ] {
            let area = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1600.0, 1000.0));
            let solved = solve_default_layout(layout, area, CLEAN_TAB_WIDEST_LOCALE_WIDTH_PX);
            let rect_of = |id: PanelId| {
                solved
                    .iter()
                    .find(|(other, _)| *other == id)
                    .map(|(_, rect)| *rect)
                    .expect("every default panel is placed")
            };
            let ribbon = rect_of(PanelId::new(0));
            let below = rect_of(under_ribbon);
            assert!(
                (below.left() - ribbon.left()).abs() < 1e-3,
                "{frame}: left edges must line up: ribbon {ribbon:?} vs {under_ribbon} {below:?}"
            );
            assert!(
                below.top() >= ribbon.bottom() - 1e-3,
                "{frame}: {under_ribbon} must start below the ribbon: {below:?} vs {ribbon:?}"
            );
            assert!(
                !below.intersects(ribbon),
                "{frame}: the two must not overlap: {below:?} vs {ribbon:?}"
            );
            // Nothing may be laid out in the gap between them, or "directly under" is
            // a claim about ids rather than about what the user sees.
            // Built through `max` so a sub-tolerance overlap cannot produce an
            // INVERTED rect, whose `intersects` would answer nonsense instead of
            // failing here.
            let between = Rect::from_min_max(
                Pos2::new(ribbon.left(), ribbon.bottom()),
                Pos2::new(ribbon.right(), below.top().max(ribbon.bottom())),
            );
            for (id, rect) in &solved {
                if *id == PanelId::new(0) || *id == under_ribbon {
                    continue;
                }
                assert!(
                    !rect.intersects(between),
                    "{frame}: panel {id} sits between the ribbon and {under_ribbon}: {rect:?}"
                );
            }
        }
    }

    /// Solving matters as much as being well-formed: the default arrangement is what
    /// the user SEES on a first run, and a panel laid out on top of another one is
    /// unreachable — the buried one cannot even be dragged out.
    ///
    /// Every combination of the THREE conditional panels is checked: «Быстрый клин
    /// найденного текста» follows its toggle, «Редактор области» follows the active
    /// tool's `wants_main_panel` and «Библиотека знаков» its `wants_library_panel`.
    /// `panel_dock::frame_layout` — built on `DockLayout::remove_panel` — drops a
    /// hidden panel for the frame, so each combination is a layout the user really
    /// gets, including the one where the library panel is dropped from the MIDDLE of
    /// the left column and the area editor inherits its anchor.
    ///
    /// The two tool panels hang off the RIGHT viewport edge while «Лента», «Клин»,
    /// «Библиотека знаков», «Редактор области» and the quick-clean panel hang off the
    /// LEFT one, so they form two independent chains that the solver clamps
    /// independently and nothing stops from meeting in the middle of a narrow area
    /// (see the threshold assertion below, measured for the ordinary frame in which
    /// both left-column tool panels are hidden).
    #[test]
    fn the_default_dock_layout_solves_into_disjoint_panels() {
        // A maximised 1080p studio window: the canvas area of a 1920-wide window
        // less the page-manager column and the scrollbar reserve. Deliberately not
        // the largest possible area — the arrangement has to fit an ordinary
        // window, not only a wide one.
        let area = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1600.0, 1000.0));
        let all = cleaning_default_dock_layout();
        // The three conditional panels, in the order a frame drops them: the library
        // panel sits between the ribbon and the area editor, so dropping it hands its
        // anchor to the area editor and the combination has to be solved, not assumed.
        const CONDITIONAL: [PanelId; 3] = [PanelId::new(4), PanelId::new(5), PanelId::new(6)];
        // The ordinary frame — no conditional panel shown — is `shown == 0b000`; it is
        // the arrangement the pinned overlap band below was measured on.
        let mut frames: Vec<(String, ms_widgets::panel_dock::DockLayout, usize)> = Vec::new();
        for shown in 0..(1u8 << CONDITIONAL.len()) {
            let mut layout = all.clone();
            let mut names: Vec<String> = Vec::new();
            for (bit, id) in CONDITIONAL.iter().enumerate() {
                if shown & (1 << bit) == 0 {
                    layout
                        .remove_panel(*id)
                        .expect("a conditional panel can be dropped for a frame");
                } else {
                    names.push(id.to_string());
                }
            }
            let expected = 4 + names.len();
            let frame = if names.is_empty() {
                "no conditional panel".to_string()
            } else {
                format!("shown: {}", names.join(", "))
            };
            frames.push((frame, layout, expected));
        }
        // The frame the pinned overlap band below is measured on: the quick-clean
        // panel open, both left-column tool panels hidden — the arrangement a user
        // who is not in the area editor sees.
        let mut open = all.clone();
        for id in [PanelId::new(5), PanelId::new(6)] {
            open.remove_panel(id)
                .expect("a conditional panel can be dropped for a frame");
        }
        for (frame, layout, expected_panels) in &frames {
            let solved = solve_default_layout(layout, area, CLEAN_TAB_WIDEST_LOCALE_WIDTH_PX);
            assert_eq!(solved.len(), *expected_panels, "{frame}: every panel is placed");
            for (id, rect) in &solved {
                assert!(
                    area.contains_rect(*rect),
                    "{frame}: panel {id} is laid out outside the dock area: {rect:?}"
                );
            }
            for (i, (id_a, rect_a)) in solved.iter().enumerate() {
                for (id_b, rect_b) in &solved[i + 1..] {
                    assert!(
                        !rect_a.intersects(*rect_b),
                        "{frame}: panels {id_a} and {id_b} overlap: {rect_a:?} vs {rect_b:?}"
                    );
                }
            }
        }

        // The two chains DO meet once the area is narrow enough — that is a property
        // of two opposite viewport edges, not of this arrangement, and the surfaces
        // this replaced overlapped in exactly the same way (the island and the
        // quick-clean window sat at fixed offsets from the left edge, the tool window
        // at a fixed offset from the right one). It is pinned here so the width it
        // happens at cannot drift silently: measured at 1216 pt for the widest locale
        // (French), i.e. the arrangement holds on any window at least ~1220 pt wide
        // and the chains meet below that, where the solver has already shrunk both to
        // their floors. The quick-clean panel does not move it — it is under «Клин»,
        // not beside it.
        let first_overlap = (400..=1600)
            .rev()
            .map(|width| f32::from(u16::try_from(width).unwrap_or(u16::MAX)))
            .find(|width| {
                let narrow = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(*width, 1000.0));
                let panels = solve_default_layout(&open, narrow, CLEAN_TAB_WIDEST_LOCALE_WIDTH_PX);
                panels.iter().enumerate().any(|(i, (_, rect_a))| {
                    panels[i + 1..]
                        .iter()
                        .any(|(_, rect_b)| rect_a.intersects(*rect_b))
                })
            })
            .expect("the two chains meet at some width");
        assert!(
            (1100.0..1300.0).contains(&first_overlap),
            "the chains first overlap at {first_overlap} pt, outside the pinned band"
        );
    }

    /// Width the «Клин» tab opens at in the widest of the five shipped locales.
    ///
    /// A fixed number here because the real one is measured from font galleys, which
    /// need a live `Context`, and the arrangement has to hold for the WIDEST locale.
    /// Measured with `cleaning_clean_tab_size_bounds` under egui's default font
    /// stack: fr 464, ru 413, pt 408, es 389, en 335 — French is the widest, and the
    /// value here clears it, since the app's own font stack is wider than egui's.
    const CLEAN_TAB_WIDEST_LOCALE_WIDTH_PX: f32 = 500.0;

    /// Solves `layout` inside `area` with the sizes the tabs declare, and returns the
    /// drawn rects in panel order.
    fn solve_default_layout(
        layout: &ms_widgets::panel_dock::DockLayout,
        area: Rect,
        clean_width: f32,
    ) -> Vec<(PanelId, Rect)> {
        use ms_canvas::{CANVAS_RIBBON_TAB_INITIAL_SIZE_PX, CANVAS_RIBBON_TAB_MIN_SIZE_PX};
        use ms_widgets::panel_dock::{HostId, PanelChrome, PanelSizes, solve};

        // What the first frame feeds the solver: each panel's largest tab's
        // `initial_size`, and its `min_size` as the floor. The two measured widths
        // stand in for what the captions produce at runtime.
        let sizes: PanelSizes = [
            (PanelId::new(0), CANVAS_RIBBON_TAB_INITIAL_SIZE_PX),
            (
                PanelId::new(1),
                Vec2::new(clean_width, super::CLEANING_CLEAN_TAB_INITIAL_HEIGHT_PX),
            ),
            (PanelId::new(2), super::CLEANING_TOOLS_TAB_INITIAL_SIZE_PX),
            (
                PanelId::new(3),
                super::CLEANING_ACTIVE_TOOL_TAB_INITIAL_SIZE_PX,
            ),
            (
                PanelId::new(4),
                Vec2::new(
                    clean_width,
                    super::CLEANING_QUICK_CLEAN_TAB_INITIAL_HEIGHT_PX,
                ),
            ),
            (
                PanelId::new(5),
                super::CLEANING_AREA_EDITOR_TAB_INITIAL_SIZE_PX,
            ),
            (
                PanelId::new(6),
                super::CLEANING_WATERMARK_LIBRARY_TAB_INITIAL_SIZE_PX,
            ),
        ]
        .into_iter()
        .collect();
        let mins: PanelSizes = [
            (PanelId::new(0), CANVAS_RIBBON_TAB_MIN_SIZE_PX),
            (
                PanelId::new(1),
                Vec2::new(clean_width, super::CLEANING_CLEAN_TAB_MIN_HEIGHT_PX),
            ),
            (
                PanelId::new(2),
                Vec2::new(200.0, super::CLEANING_TOOLS_TAB_MIN_HEIGHT_PX),
            ),
            (
                PanelId::new(3),
                super::CLEANING_ACTIVE_TOOL_TAB_MIN_SIZE_PX,
            ),
            (
                PanelId::new(4),
                Vec2::new(300.0, super::CLEANING_QUICK_CLEAN_TAB_MIN_HEIGHT_PX),
            ),
            (
                PanelId::new(5),
                super::CLEANING_AREA_EDITOR_TAB_MIN_SIZE_PX,
            ),
            (
                PanelId::new(6),
                super::CLEANING_WATERMARK_LIBRARY_TAB_MIN_SIZE_PX,
            ),
        ]
        .into_iter()
        .collect();
        let solved = solve(
            layout,
            HostId::MainWindow,
            area,
            &sizes,
            &mins,
            PanelChrome::default(),
        );
        let mut placed: Vec<(PanelId, Rect)> =
            solved.iter().map(|(id, panel)| (id, panel.rect)).collect();
        placed.sort_by_key(|(id, _)| *id);
        placed
    }

    /// Every registered tool must appear in exactly one button group, or it is
    /// unreachable: the picker draws the three index groups and nothing else, so a
    /// tool pushed onto `CleaningTabState::default`'s list without touching a group
    /// constant would simply never be shown.
    #[test]
    fn every_registered_tool_is_drawn_by_exactly_one_button_group() {
        let state = CleaningTabState::default();
        let drawn: Vec<usize> = drawn_tool_indices().collect();
        let unique: BTreeSet<usize> = drawn.iter().copied().collect();
        assert_eq!(
            drawn.len(),
            unique.len(),
            "a tool index appears in more than one group: {drawn:?}"
        );
        let expected: BTreeSet<usize> = (0..state.tools.len()).collect();
        assert_eq!(
            unique, expected,
            "the button groups {:?} do not cover the {} registered tools",
            unique,
            state.tools.len()
        );
        // Guards the three constants themselves against a silent re-partition.
        let group_total = BRUSH_TOOL_INDICES.len()
            + MASK_REMOVAL_TOOL_INDICES.len()
            + AREA_EDIT_TOOL_INDICES.len();
        assert_eq!(group_total, state.tools.len());
    }

    /// The width floor is the WIDEST single control plus the panel's chrome and the
    /// scrollbar reserve: the rows wrap, so one control per row is still usable, and
    /// anything narrower clips a caption no row break can rescue.
    #[test]
    fn cleaning_tab_outer_width_takes_the_widest_control_plus_chrome() {
        assert_eq!(
            cleaning_tab_outer_width([80.0, 137.5, 40.0], 10.0),
            137.5 + CLEANING_PANEL_CHROME_WIDTH_PX + 10.0
        );
    }

    /// A `NaN` minimum would poison the whole solve, and a non-positive one is not a
    /// measurement — both are skipped rather than propagated. With nothing usable
    /// left the floor is the chrome and the reserve alone; the solver's own
    /// `PANEL_MIN_WIDTH` still applies underneath it.
    #[test]
    fn cleaning_tab_outer_width_skips_unusable_measurements() {
        assert_eq!(
            cleaning_tab_outer_width([f32::NAN, 60.0, -10.0, f32::INFINITY, 0.0], 0.0),
            60.0 + CLEANING_PANEL_CHROME_WIDTH_PX
        );
        assert_eq!(
            cleaning_tab_outer_width([], 0.0),
            CLEANING_PANEL_CHROME_WIDTH_PX
        );
    }

    /// A row is the sum of its controls plus one gap BETWEEN each pair — the number
    /// the «Клин» tab opens at, so an off-by-one gap here is a permanent scrollbar.
    #[test]
    fn cleaning_row_width_counts_one_gap_between_each_pair() {
        assert_eq!(cleaning_row_width(&[100.0, 50.0, 25.0], 8.0), 191.0);
        assert_eq!(cleaning_row_width(&[100.0], 8.0), 100.0);
        assert_eq!(cleaning_row_width(&[], 8.0), 0.0);
    }

    #[test]
    fn scale_blocks_identity_passthrough_on_exact_size_match() {
        let blocks = [[1, 2, 3, 4], [10, 20, 30, 40]];
        // Nonzero source size equal to the page size returns the blocks unchanged.
        let out = scale_blocks_source_to_page(&blocks, [100, 200], 100, 200);
        assert_eq!(out, blocks.to_vec());
    }

    #[test]
    fn scale_blocks_degenerate_source_drops_blocks() {
        let blocks = [[1, 2, 3, 4]];
        // Finding 5: a zero source dimension yields NO blocks (not the unscaled set), so
        // candidate B falls back to the cluster bbox.
        assert!(scale_blocks_source_to_page(&blocks, [0, 200], 100, 200).is_empty());
        assert!(scale_blocks_source_to_page(&blocks, [100, 0], 100, 200).is_empty());
    }

    #[test]
    fn scale_blocks_scales_and_rounds_outward() {
        let blocks = [[10, 20, 30, 40]];
        // Source 100x200 -> page 200x400 doubles every edge; min floored, max ceiled.
        let out = scale_blocks_source_to_page(&blocks, [100, 200], 200, 400);
        assert_eq!(out, vec![[20, 40, 60, 80]]);
    }

    #[test]
    fn scale_edge_rejects_non_finite_and_out_of_range() {
        assert_eq!(scale_edge_to_i32(f64::NAN, false), None);
        assert_eq!(scale_edge_to_i32(f64::INFINITY, true), None);
        assert_eq!(scale_edge_to_i32(f64::from(i32::MAX) + 1.0, true), None);
        assert_eq!(scale_edge_to_i32(f64::from(i32::MIN) - 1.0, false), None);
        assert_eq!(scale_edge_to_i32(2.3, false), Some(2));
        assert_eq!(scale_edge_to_i32(2.3, true), Some(3));
    }

    /// The background poll applies the quick text clean's events without a draw: it reports the
    /// job as running while its worker is silent and as done once the finish event was applied.
    #[test]
    fn the_background_poll_drains_the_quick_clean_job_without_a_draw() {
        let mut state = CleaningTabState::default();
        assert!(!state.poll_background_jobs(), "no job, nothing to keep polling");
        let (tx, rx) = std::sync::mpsc::channel::<super::QuickTextCleanJobEvent>();
        state.quick_clean_job_rx = Some(rx);
        state.quick_clean_job_in_progress = true;
        assert!(state.poll_background_jobs(), "a silent running job keeps the poll going");
        tx.send(super::QuickTextCleanJobEvent::Started { total_pages: 3 }).expect("the receiver is alive");
        tx.send(super::QuickTextCleanJobEvent::Finished).expect("the receiver is alive");
        assert!(!state.poll_background_jobs(), "the finish event ends the job");
        assert!(state.quick_clean_job_rx.is_none());
        assert_eq!(state.quick_clean_progress.total_pages, 3);
    }
}



/// Characterization of the text-mask overlay's tiled upload and paint, written against the
/// private 1024-px tiler before it moved onto `ms_widgets::tiled_image` and kept unchanged.
/// Uploads are observed as texture deltas, draws as the frame's textured meshes, both on a
/// windowless `egui::Context`.
#[cfg(test)]
mod text_mask_overlay_tests {
    use super::{
        TEXT_MASK_VISUAL_ALPHA_MAX, TextMaskOverlayDrawParams, build_text_mask_tile_image, draw_text_mask_overlay_on_page,
        text_mask_texture_page_estimated_bytes,
    };
    use egui::{Color32, Pos2, Rect};
    use std::collections::HashMap;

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
                    assert!(delta.pos.is_none(), "the mask overlay uploads whole tiles only");
                    let egui::ImageData::Color(image) = &delta.image;
                    (*id, UploadProbe { size: image.size, nearest: delta.options == egui::TextureOptions::NEAREST, pixels: pixels_hash(image) })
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

    /// A deterministic, non-uniform 0..=255 alpha mask.
    fn probe_mask(size: [usize; 2]) -> Vec<u8> {
        (0..size[0] * size[1]).map(|index| u8::try_from((index % size[0] + 3 * (index / size[0])) % 256).unwrap_or(u8::MAX)).collect()
    }

    /// The 1500x1100 mask's four 1024-px tiles, row-major, as `(x, y, w, h)`.
    const PROBE_TILES: [(usize, usize, usize, usize); 4] = [(0, 0, 1024, 1024), (1024, 0, 476, 1024), (0, 1024, 1024, 76), (1024, 1024, 476, 76)];

    fn expected_tile(size: [usize; 2], mask: &[u8], tile: (usize, usize, usize, usize), nearest: bool) -> UploadProbe {
        let image = build_text_mask_tile_image(size, mask, tile.0, tile.1, tile.2, tile.3);
        UploadProbe { size: [tile.2, tile.3], nearest, pixels: pixels_hash(&image) }
    }

    /// Verbatim oracle of the old overlay loop's destination rect of a tile (its `as f32` casts
    /// are exact here: every value is below 2^24).
    fn expected_tile_rect(page_rect: Rect, size: [usize; 2], tile: (usize, usize, usize, usize)) -> [u32; 4] {
        let (src_w, src_h) = (size[0] as f32, size[1] as f32);
        let (ox, oy, tw, th) = (tile.0 as f32, tile.1 as f32, tile.2 as f32, tile.3 as f32);
        rect_bits(Rect::from_min_size(
            egui::pos2(page_rect.left() + page_rect.width() * (ox / src_w), page_rect.top() + page_rect.height() * (oy / src_h)),
            egui::vec2(page_rect.width() * (tw / src_w), page_rect.height() * (th / src_h)),
        ))
    }

    /// Draws page 0's mask overlay once with the painter clipped to `clip`.
    fn draw(
        textures: &mut HashMap<usize, super::TextMaskTexturePage>,
        ui: &mut egui::Ui,
        clip: Rect,
        page_rect: Rect,
        size: [usize; 2],
        mask: &[u8],
        texture_options: egui::TextureOptions,
    ) {
        let ctx = ui.ctx().clone();
        let painter = ui.painter().with_clip_rect(clip);
        let mask_size = size.map(|side| u32::try_from(side).unwrap_or(u32::MAX));
        draw_text_mask_overlay_on_page(TextMaskOverlayDrawParams {
            textures,
            ctx: &ctx,
            painter: &painter,
            page_idx: 0,
            page_rect,
            mask_size,
            mask_alpha: mask,
            current_frame: ctx.cumulative_frame_nr(),
            texture_options,
        });
    }

    /// The first draw uploads every tile once (tinted alpha, premultiplied), paints each one
    /// row-major over its share of the page rect, and reports the page's full RGBA bytes; a
    /// second draw uploads nothing.
    #[test]
    fn the_mask_overlay_uploads_every_tile_once_and_paints_fitted_rects() {
        assert_eq!(TEXT_MASK_VISUAL_ALPHA_MAX, 96, "the oracle tiles are built with the overlay's own tint");
        let ctx = egui::Context::default();
        let mut textures = HashMap::new();
        let size = [1500, 1100];
        let mask = probe_mask(size);
        let page_rect = Rect::from_min_size(Pos2::new(5.0, 7.0), egui::vec2(750.0, 550.0));
        let linear = egui::TextureOptions::LINEAR;
        let (uploads, draws) = probe_frame(&ctx, |ui| draw(&mut textures, ui, PROBE_SCREEN, page_rect, size, &mask, linear));
        let mut contents: Vec<UploadProbe> = uploads.iter().map(|(_, probe)| *probe).collect();
        contents.sort();
        let mut expected: Vec<UploadProbe> = PROBE_TILES.iter().map(|&tile| expected_tile(size, &mask, tile, false)).collect();
        expected.sort();
        assert_eq!(contents, expected, "every tile uploaded once with its own pixels");
        let by_id: HashMap<egui::TextureId, UploadProbe> = uploads.into_iter().collect();
        assert_eq!(draws.len(), 4);
        for (draw, &tile) in draws.iter().zip(&PROBE_TILES) {
            assert_eq!(by_id.get(&draw.texture), Some(&expected_tile(size, &mask, tile, false)), "row-major draw order");
            assert_eq!(draw.rect, expected_tile_rect(page_rect, size, tile));
            assert_eq!(draw.uv, rect_bits(Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0))));
            assert_eq!(draw.tint, Color32::WHITE);
        }
        let page = textures.get(&0).expect("the drawn page is cached");
        assert_eq!(text_mask_texture_page_estimated_bytes(page), 1500 * 1100 * 4);

        let (again, redraws) = probe_frame(&ctx, |ui| draw(&mut textures, ui, PROBE_SCREEN, page_rect, size, &mask, linear));
        assert!(again.is_empty(), "nothing is re-uploaded without a change");
        assert_eq!(redraws, draws);
    }

    /// Tiles outside the painter's clip rect are not drawn; a sampling switch re-uploads every
    /// tile with the new options; a size change rebuilds the page at the new size.
    #[test]
    fn the_mask_overlay_culls_rebuilds_on_sampling_and_size() {
        let ctx = egui::Context::default();
        let mut textures = HashMap::new();
        let size = [1500, 1100];
        let mask = probe_mask(size);
        let page_rect = Rect::from_min_size(Pos2::new(5.0, 7.0), egui::vec2(750.0, 550.0));
        let (_, _) = probe_frame(&ctx, |ui| draw(&mut textures, ui, PROBE_SCREEN, page_rect, size, &mask, egui::TextureOptions::LINEAR));

        let top_left = Rect::from_min_max(Pos2::new(5.0, 7.0), Pos2::new(100.0, 100.0));
        let (none, culled) = probe_frame(&ctx, |ui| draw(&mut textures, ui, top_left, page_rect, size, &mask, egui::TextureOptions::LINEAR));
        assert!(none.is_empty());
        assert_eq!(culled.len(), 1, "only the tile under the clip rect is drawn");
        assert_eq!(culled[0].rect, expected_tile_rect(page_rect, size, PROBE_TILES[0]));

        let (nearest, draws) = probe_frame(&ctx, |ui| draw(&mut textures, ui, PROBE_SCREEN, page_rect, size, &mask, egui::TextureOptions::NEAREST));
        let mut contents: Vec<UploadProbe> = nearest.iter().map(|(_, probe)| *probe).collect();
        contents.sort();
        let mut expected: Vec<UploadProbe> = PROBE_TILES.iter().map(|&tile| expected_tile(size, &mask, tile, true)).collect();
        expected.sort();
        assert_eq!(contents, expected, "a sampling switch re-uploads every tile with the new options");
        let by_id: HashMap<egui::TextureId, UploadProbe> = nearest.into_iter().collect();
        assert!(draws.iter().all(|draw| by_id.contains_key(&draw.texture)), "the draw uses the re-uploaded tiles");

        let small = [800, 600];
        let small_mask = probe_mask(small);
        let (rebuilt, draws) = probe_frame(&ctx, |ui| draw(&mut textures, ui, PROBE_SCREEN, page_rect, small, &small_mask, egui::TextureOptions::LINEAR));
        assert_eq!(rebuilt.iter().map(|(_, probe)| *probe).collect::<Vec<_>>(), vec![expected_tile(small, &small_mask, (0, 0, 800, 600), false)]);
        assert_eq!(draws.len(), 1);
        assert_eq!(draws[0].rect, rect_bits(page_rect));
        let page = textures.get(&0).expect("the drawn page is cached");
        assert_eq!(text_mask_texture_page_estimated_bytes(page), 800 * 600 * 4);
    }
}
