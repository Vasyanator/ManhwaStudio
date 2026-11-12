/*
File: crates/ms-canvas/src/lib.rs

Purpose:
Crate root of `ms-canvas`: the compact canvas facade for page rendering, bubble editing, and
clean-overlay painting. Re-exported by the binary as `crate::canvas`, so every existing
`crate::canvas::...` call site keeps working.

Layer: ABOVE `ms-models` / `ms-project` / `ms-widgets` and BELOW the tabs. The `CanvasHooks`
trait declared here is implemented BY the tabs — the dependency points down only, and this
crate must never name `crate::tabs`, `crate::studio` or `crate::launcher`.

Main types:
- `CanvasUiStatus`: per-frame loading status for canvas overlays/hooks.
- `CanvasHintRow` / `CanvasHintHelp` / `CanvasBottomHint`: per-tab content of the collapsible
  bottom-center keyboard-shortcut hint overlay (label + key rows, each row optionally carrying a
  "?" help icon); `bottom_hint == None` hides it.
- `CanvasViewportSnapshot`: cross-tab viewport transfer (`zoom`, `scroll_x_from_center`,
  `scroll_y`, `laid_out`). The horizontal position is strip-independent (offset from the centered
  offset), because canvases of different tabs lay out strips of different widths;
  `laid_out == false` means the offset came from a canvas that never ran a scene pass and only the
  zoom may be transferred.
- `CanvasFrameParams`: per-frame viewport/interaction flags shared by scene + viewport passes.
- `CanvasScenePageFrame`: geometry snapshot for one page row within the scene pass.
- `CanvasScrollbarContext` / `HookBubblesKey`: what a tab's scrollbar-marks hook reads (bubbles,
  world/content Y) plus the cache keys of the bubble set and the vertical page layout.
- `OverlayUploadBudget`: per-frame clean-overlay upload budget used to keep GUI responsive.
- `BubbleAction`: user actions emitted from bubble UI (`Translate`, `Delete`).
- `BubbleClass`: per-bubble domain class (`Text`, `Image`, `Hint`).
- `BubbleType`: per-text-bubble stored display type (`Default`, `Aside`, `OnTop`); `Default` resolves
  through canvas editable/readonly settings before rendering.
- `BubbleMode`: legacy persisted canvas mode retained for settings migration/compatibility.
- `BubbleCopyPasteTarget`: bubble context-menu paste targets (`Original`, `Translation`, `WholeBubble`).
- `BubbleMenuContext` / `BubbleMenuCommand` / `BubbleMenuOutcome`: input/return contract of
  `show_bubble_context_menu` — identity+live-text input (including the right-clicked field, which
  gates the per-field items) and the single deferred command it emits.
- `RectCoords`: normalized UV rectangle used for bubble placement and resize logic.
- `RuntimeBubble`: mutable runtime bubble state used by canvas editing/render.
- `CopiedBubbleData`: internal clipboard payload for whole-bubble copy/paste (all non-positional data).
- `AsideDragTarget`: source of active aside drag (`BubbleBody` or `RectArea`).
- `AsideDragState`: runtime state of active aside drag (`bid`, source target, last pointer pos, moved flag).
- `OnTopDragState`: runtime state of active on-top move-handle drag (`bid`, last pointer pos, moved flag).
- `BubbleLink`: geometry for anchor line from bubble to image point.
- Source page textures are optional GPU residency: page geometry comes from `PageImageInfo`, while
  source tile LINEAR/NEAREST handles may be dropped and recreated from decoded tile bytes.
- `OverlayTextureTile` / `OverlayTexturePage`: GPU texture storage for tiled overlays.
- `OverlayPrepareRequest` / `OverlayPreparedTile` / `OverlayPrepareResult` / `OverlayPreparedPage`:
  async CPU-side overlay tiling payloads for background preparation + throttled GPU upload.
- `CanvasSettingsSaveRequest`: async write request for persisted canvas settings.
- `OverlayRectPx`: pixel-space overlay rectangle used for region edits and blits.
- `CanvasHooks`: extension points for tabs to customize canvas behavior/UI.
- `CanvasView`: main canvas controller (state, render pass, sync, editing, async workers).
- `CanvasState`: persistent user-tunable canvas settings.

Internal submodules:
- `types`: passive canvas types and DTO/runtime payload structs.
- `helpers`: stateless helpers for geometry, overlay tiling, hashing, and text sizing.
- `scene`: page strip, viewport draw pipeline, page interactions, and floating controls.
- `bubble_runtime`: bubble runtime bucket (state, model sync, clipboard, history, pending writes).
- `bubble_merge`: the bubble menu's "merge with previous / next": neighbour rule, text join, drain.
- `bubble_aside_ui`: aside bubble columns, repack, anchor links, and aside drag interactions.
- `bubble_on_top_ui`: on-top bubble widgets, move/resize handles, and hit-rect tracking.
- `overlay_runtime`: clean-overlay runtime bucket (state, worker, tile upload, draw/edit ops).
- `touch`: finger gestures consumer (`touch_owner_id`, touch surface, navigation, long-press,
  the tap point `touch_tap`, the armed point `touch_long_press_armed_at`, drag regions); a finger
  long-press selection reaches the tabs as the router's claim, not through the canvas.
- `settings`: canvas settings snapshot/publish/persistence logic.
- `workers`: background worker bootstrap for overlay prepare and settings save.
- `input` (public): the canvas' side of `ms-input` — its declarations (bubble history commands,
  clipboard rows, gestures + targets), the contexts it asks its tab to publish
  (`CanvasView::input_contexts`), its view id, the shortcuts-chip label snapshot, the gesture /
  menu helpers the scene and bubble passes use.

Key constants:
- `TEXT_UPSERT_DEBOUNCE_SECS`: debounce for text writes to shared bubbles model.
- `OVERLAY_TILE_SIDE`: tile size for overlay texture partitioning.
- `OVERLAY_UPLOAD_TILE_BUDGET_PER_FRAME` / `OVERLAY_UPLOAD_BYTES_BUDGET_PER_FRAME`:
  per-frame GPU upload budgets to keep UI responsive.
- `OVERLAY_FULL_REBUILD_DIRTY_TILES_THRESHOLD`: threshold to switch partial/full dirty updates.
- `ON_TOP_FOCUS_GAP_PX`: vertical gaps for focused on-top bubble controls.
- `ON_TOP_MOVE_HANDLE_OFFSET_PX` / `ON_TOP_MOVE_HANDLE_RADIUS_PX`: geometry for the focused
  on-top palm move-handle drawn above the bubble rect.
- `DEFAULT_BUBBLE_RECT_SIDE_SRC_PX`: default bubble rectangle side in source pixels.
- `LEGACY_DEFAULT_RECT_DELTA_UV`: fallback UV span for legacy bubbles without rect coords.
- `BUBBLE_HISTORY_LIMIT`: max undo/redo depth of the bubble `ms-actions` history.
- `BUBBLE_ANCHOR_OUTSIDE_RECT_SPAN_MULT`: max anchor overshoot outside rect in multiples of rect span.

Input (see the `input.rs` header and the MODULE_README "Input and touch" section): `CanvasDrawParams` carries the
frame's `InputFrame` and the registry; `draw` holds the frame for the pass, reads the shared
`view.*` set / its commands / its gestures from it (`apply_input_frame`), raises the capture
area while a canvas-wide gesture is armed and `view.pan` is not held (`draw_capture_area`) and
publishes its view surface with the bottom hint, Hangul window and scrollbars as holes
(`publish_view_surface`). While a claim other than `view.zoom_drag` runs on this view the canvas
neither zooms nor wheel-scrolls (`claim_locks_view`). No key, modifier or wheel binding is read
here; the one wheel exception is `scene::forward_wheel_hidden_by_capture_layer`, which applies
egui's leftover (post-router) scroll delta to the canvas `ScrollArea` while the capture layer
hides the pointer from it.

CanvasHooks methods:
- `on_page_click`: a `canvas.page.click` on a page, before the canvas' own handling (also on
  read-only canvases).
- `draw_canvas_mask_overlay_on_page`: tab-owned per-page mask-layer draw pass rendered above clean overlay.
- `draw_canvas_overlay_on_page`: tab-owned per-page additional-elements draw pass rendered above mask.
- `draw_canvas_overlay_top_left`: tab-owned overlay UI drawn above canvas.
- `build_bubble_header`: tab-owned bubble header UI extension.
- `readonly_aside_header_width_hint`: optional width hint for readonly aside header chrome.
- `build_bubble_footer`: tab-owned bubble footer UI extension.
- `on_bubble_action`: callback for bubble actions triggered from canvas.
- `flush_bubble_text_drafts`: the tab hands its still-debounced texts (of the two bubbles of a
  merge, or all of them before an undo / redo) to the canvas right before that operation runs.
- `page_menu_create_bubble_shortcut`: the binding text the page menu shows next to "Create
  bubble" (the tab owns the create-bubble command; `None` = none shown).
- `draw_canvas_page_context_menu`: optional override для ПКМ-меню по странице
  (если вернул `true`, стандартные пункты CanvasView не показываются).

RectCoords helpers:
- `normalized`: keeps p1/p2 ordered by min/max axes.
- `center_uv`: returns center point in UV space.

RuntimeBubble helper:
- `display_text`: returns translated text or fallback to original text.

CanvasView method map:
- Overlay lifecycle/preparation:
  `ensure_overlay_for_page_size`, `page_source_size_from_scene`,
  `poll_overlay_prepare_results`, `sync_overlays_from_model`,
  `has_pending_overlay_work`, `draw_overlay_on_page`,
  `commit_overlay_page_to_model`.
- External wiring/state toggles:
  `set_bubbles_model`, `set_overlays_model`, `set_overlay_render_suppressed_pages`,
  `set_overlay_upload_min_interval_s`, `set_clean_overlays_visible`,
  `set_clean_overlays_visible_for_canvas_only`, `set_scroll_area_id_salt`,
  `viewport_snapshot`, `apply_viewport_snapshot`, `clean_overlays_visible`.
- Navigation/shortcuts/actions:
  `current_page_idx`,
  `delete_selected_bubble_shortcut`, `create_bubble_at_pointer_shortcut`,
  `copy_from_focused_bubble_shortcut`, `cut_focused_bubble_shortcut`,
  `copy_whole_bubble_to_internal_buffer`,
  `paste_into_focused_bubble_or_create_shortcut`,
  `paste_copied_whole_bubble_into_focused_or_create`,
  `duplicate_focused_bubble_shortcut`, `duplicate_bubble_below`,
  `is_bubble_move_mode_active`, `toggle_move_mode_for_bubble`,
  `request_delete_bubble`, `request_translate_bubble`,
  `set_bubble_texts_from_panel`, `copy_bubble_text_to_clipboard`,
  `paste_bubble_text_from_clipboard`,
  `flush_pending_bubble_upserts_now`, `flush_all_bubble_edits_now`, `has_pending_bubble_edits`,
  `apply_machine_translation_result`,
  `patch_bubble_extra_fields`, `capture_bubble_history_before_mutation`,
  `run_bubble_history_step` (tab drafts, then `try_undo_bubbles_history` /
  `try_redo_bubbles_history`), `apply_input_frame` (the frame
  reader, with `draw_capture_area` / `publish_view_surface`).
- Scene and overlay geometry API:
  `page_index_at_scene_pos`, `bubble_original_text`, `page_contains_scene_pos`,
  `visible_scene_rect`, `overlay_image`, `clear_overlay_index`,
  `scene_point_to_overlay_xy`, `scene_rect_to_overlay_rect`,
  `replace_overlay_region`, `replace_overlay_region_px`, `replace_overlay_region_local`,
  `replace_overlay_region_impl`,
  `page_scene_rect`, `overlay_size`,
  `rect_from_coords`, `uv_from_scene`,
  `default_rect_coords_for_page`, `default_rect_coords_for_page_idx`.
- Main render pipeline:
  `draw` stays in the facade, while `begin_canvas_frame`, `draw_canvas_scene`,
  `reserve_canvas_page_frame`, `draw_canvas_page_layers`,
  `handle_canvas_page_interactions`, `draw_canvas_viewport_ui`,
  `draw_ribbon_tab_body` (the «Лента» dock tab, `CANVAS_RIBBON_TAB`), and
  `draw_canvas_settings_section` now live in `scene.rs`.
  Bubble aside/on-top rendering, hit-tests, and drag/resize widgets live in
  `bubble_aside_ui` / `bubble_on_top_ui` and are called from the scene pass.
  Canvas context-menu on page image is shown only when `editable == true`.
  `draw_pixel_grid_overlay` lets tabs redraw the transient inspection grid over
  their own late-painted overlays.
- Runtime/model synchronization and clipboard:
  `is_bubble_locally_locked`, `bubble_extra_from_model_or_project`, `hook_bubble_for_runtime`,
  `build_copied_bubble_data`, `apply_copied_bubble_data_to_bid`,
  `note_focused_bubble_text_input`, `capture_clipboard_events`, `request_paste_from_clipboard`,
  `apply_paste_text`, `open_hangul_keyboard_session`, `apply_hangul_keyboard_insert`,
  `draw_hangul_keyboard_panel`, `sync_runtime_from_model_or_project`, `sync_overlays_from_model`,
  `sync_runtime_from_project_bubbles`, `sync_runtime_from_bubbles`, `apply_deferred_remote_updates`, `upsert_runtime_from_bubble`,
  `apply_bubbles_history_snapshot`.
- Settings persistence and visibility windows:
  `apply_canvas_snapshot`, `publish_canvas_settings`, `canvas_snapshot`,
  `queue_canvas_settings_save`.
- Bubble layout/edit helpers:
  `calc_bubble_width`, `aside_scale_factor`, `page_bubbles_bucketed`,
  `is_runtime_bubble_hidden` (the single hidden-hint gate), `refresh_page_aside_presence`,
  `hook_bubbles_snapshot`, `hook_bubbles_revision`,
  `commit_lingering_drag_gestures_on_pointer_up`, `apply_pending_actions`,
  `schedule_text_upsert`, `commit_text_upsert_now`, `promote_debounced_text_upserts`,
  `flush_bubble_upserts_to_model`, `create_bubble_at`, `place_or_move_bubble`,
  `create_bubble_from_canvas_context_menu`, `move_bubble_anchor`, `move_bubble_anchor_impl`,
  `show_bubble_context_menu`,
  `bubble_min_uv_margin_for_page`,
  `shift_rect_to_include_anchor`, `clamp_anchor_to_rect`, `clamp_anchor_axis_to_rect`, `clamp_rect_shift_axis`,
  `clamp_bubble_shift_axis`.

CanvasView lifecycle impls:
- `Default::default`: initializes state and starts background workers.
- `Drop::drop`: gracefully stops/join worker threads.

CanvasState lifecycle:
- `Default::default`: supplies initial UI/canvas preferences.

Module-level utility functions:
- Overlay/image processing:
  `sanitize_clipboard_text`, `blit_scaled_chunk`,
  `rgba_from_overlay_tile`, `build_overlay_tile_image`, `paint_line_with_brush`, `paint_circle`.
- Bubble metadata and hashing:
  `bubble_side`, `side_to_string`, `bubbles_stamp`, `bubble_fingerprint`,
  `bubble_fingerprint_with_hasher`.
- Rect coords serialization defaults:
  `default_rect_coords`, `default_rect_coords_from_source_px`,
  `rect_coords_from_bubble`, `rect_coords_from_value`, `read_rect_coord_value`,
  `upsert_rect_coords_into_extra`.
- Text/geometry estimation helpers:
  `estimate_bubble_height`, `measure_text_widget_content_height`,
  `draw_anchor_link`, `page_info_content_size`.

Key CanvasView state groups (important fields):
- Bubble runtime/edit state: `runtime_bubbles`, `selected_bubble`, `move_active_bid`,
  `active_rect_handle`, `aside_drag_state`, `bubble_history`, `pending_history_before`,
  `pending_*`, `focused_bubbles`, `deferred_remote_*`, `canvas_context_menu_target`.
- Page/view state: `page_rects`, `scroll_center_idx`, `scroll_offset`, `visible_scene_rect`,
  `scroll_inner_rect`, `pending_zoom_anchor`, `pending_scroll_offset`, `pending_focus`,
  `last_strip_layout`.
- Overlay runtime: `overlays_visible`, `overlay_images`, `overlay_textures`,
  `overlay_dirty_tiles`, `overlay_prepare_*`, `overlay_prepared_pages`,
  `overlay_upload_min_interval_s`, `overlay_last_upload_s`, `drawn_pages` (repaint gate).
- Shared-model bindings: `bubbles_model`, `overlays_model`, `synced_*_revision`.
- Interaction gates: `view_locked_by_claim`, `zoom_drag_active`, `zoom_drag_last_x`,
  `pan_mode_active`, `overlay_render_suppressed_pages` (per-page paint gate, uploads continue).
- Tool preview retirement: `overlay_page_settled`, `overlay_page_generation`.
- Input: `input_frame` (this frame's `InputFrame`, `Some` only during `draw`), `labels`
  (`input::CanvasLabels`).
- Async settings persistence: `last_published_canvas_snapshot`,
  `canvas_settings_save_tx`, `canvas_settings_save_thread`.
- Pixel inspection: `pixel_sampling_nearest` and `pixel_grid_visible` are transient canvas render
  switches for tab-owned inspection modes; they are not persisted in `CanvasState`. Both are driven
  from one DPI-correct magnification notion (`device_pixels_per_source` / `pixel_inspection_recommended`,
  threshold `PIXEL_INSPECTION_MIN_DEVICE_PX`), so NEAREST sampling and the grid switch together. The
  grid is painted in a single late overlay pass (`draw_pixel_grid_overlay`), never in base layers.

Class conversion (`set_bubble_class_for_bid`) owns the whole class-owned normalization (the
bubbles side panel only calls it and mirrors the result): entering `Hint` or `Image` pins
`bubble_type = Aside`; entering `Hint` seeds `hint_show_outside` from
`CanvasState::hint_show_outside_default` and folds the two text fields into the single line (a blank
`text` takes over `original_text`; a non-empty `text` LEAVES the original in place — no hint path
reads it and converting back to `Text` restores it); leaving `Hint` clears the runtime flag (the
flush then removes the `extra` key).

Hangul keyboard panel (`draw_hangul_keyboard_panel`, after the scene pass): an `egui::Window` with a
literal id, closed through `Window::open`; it publishes its rect into
`scene.canvas_hangul_keyboard_rect` (a view-surface hole, else the wheel over it zooms the page) only
on the keep-open path, because the router reads the surface the NEXT frame. Each frame it resolves
the CURRENT valid target: valid = DRAWN this frame (present in `bubble_text_edit_ids`), since an
undrawn field (on-top ORIGINAL after deselect, a bubble scrolled off) would splice at a stale caret.
A truly gone target is evicted; a merely undrawn one stays sticky. The registry's id is the single
source of `text_edit_id`. Without a valid target it draws the red
`canvas.hangul_keyboard.no_target_warning` line and DROPS the insert, keeping the panel open. A
successful Compose insert clears the widget latches (`HangulKeyboardState::clear`; the widget does
not self-clear, so a dropped insert keeps the composition and a Direct-mode insert keeps the
latches). It closes only by the user or on a project switch. The menu item
(`BubbleMenuCommand::OpenHangulKeyboard(BubbleTextField)`, gated by `BubbleMenuContext::field`) is
applied in `apply_bubble_menu_command`. State and insert: `bubble_runtime.rs` header.

Scrollbar marks (`render_scrollbar_marks`, after the scene lays out the strip): marks are painted
onto the native vertical bar with `widgets::paint_marks_on_bar`, then the handle is redrawn on top;
`egui::ScrollArea::both` stays untouched.
*/

#![warn(clippy::all)]

// The `ms-i18n` UI-string macros (`t!` / `tf!` / `tp!`), mounted crate-wide exactly as
// `src/lib.rs` mounts them for the binary: the canvas' localized labels use the bare
// macro names the extraction tool emits and the key-validation test scans for.
#[macro_use]
extern crate ms_i18n;


use self::bubble_runtime::{BubbleHistoryStep, BubbleRuntimeState};
use self::helpers::*;
use self::input::CanvasLabels;
use self::overlay_runtime::OverlayRuntimeState;
use self::scene::CanvasSceneState;
use self::settings::CanvasSettingsRuntime;
use self::types::{
    HangulInsertTarget, OverlayUploadBudget, PendingPageFocus, PendingScrollOffset, RuntimeBubble,
};
use ms_models::page_view::{PageImageInfo, PageTexture};
use ms_widgets::bubble_status::BubbleBorderStyle;
use ms_memory::{CacheEvictionReport, CacheEvictionRequest};
use ms_models::clean_overlays_model::CleanOverlaysModel;
use ms_project::{Bubble, ProjectData};
use ms_input::{ActionId, GesturePhase, InputFrame, InputRegistry, ViewSurface, view};
use ms_log::runtime_log;
use ms_widgets::panel_dock::{PanelDock, PanelDockState, TabId};
use ms_widgets::{
    BarGeometry, HangulKeyboardMode, HangulKeyboardOutcome, ScrollMark, paint_marks_on_bar,
    queue_word_to_global_exceptions, queue_word_to_project_exceptions, show_hangul_keyboard,
};
use eframe::egui;
use egui::{Pos2, Rect, TextureHandle, Vec2};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use web_time::{Duration, Instant};
// UNIX_EPOCH is only used to diff a `std::fs` mtime (std SystemTime), so it stays std.
use std::time::UNIX_EPOCH;

/// Viewport of one canvas in a form another canvas can restore (cross-tab viewport sync).
///
/// The horizontal position is NOT a raw scroll offset: canvases of different tabs lay out strips
/// of different widths (different aside presence, hidden hints), and a page sits at
/// `(strip - page) / 2` inside its strip, so one raw offset puts the page at different screen x in
/// each tab. `scroll_x_from_center` is instead measured from the centered offset, which keeps the
/// page's screen x for any strip width (up to the receiver's scroll-range clamp). The vertical
/// offset stays raw: row heights do not depend on bubbles.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasViewportSnapshot {
    pub zoom: f32,
    /// Horizontal scroll offset minus the centered offset (`max_scroll_x / 2`) of the publishing
    /// canvas' strip, in screen points at `zoom`. `0.0` means "horizontally centered"; positive
    /// values look further right.
    pub scroll_x_from_center: f32,
    /// Raw vertical scroll offset in screen points at `zoom`.
    pub scroll_y: f32,
    /// Whether the scroll position was produced by a canvas that has actually run a scene pass.
    ///
    /// A snapshot of a canvas that never ran a scene pass carries NO usable scroll position — it
    /// is derived from the initial zero offset, not a place the user ever looked at. Appliers
    /// must take the zoom only from such a snapshot and leave the destination canvas free to run
    /// its own initial centering.
    pub laid_out: bool,
}

/// Smallest canvas zoom (screen points per world point); every zoom path clamps to
/// `CANVAS_ZOOM_MIN..=CANVAS_ZOOM_MAX`.
pub(crate) const CANVAS_ZOOM_MIN: f32 = 0.2;
/// Largest canvas zoom; see [`CANVAS_ZOOM_MIN`].
pub(crate) const CANVAS_ZOOM_MAX: f32 = 5.0;

pub(crate) const BUBBLE_ORIGINAL_SPELLCHECK_DISABLED_KEY: &str = "spellcheck_original_disabled";
pub(crate) const BUBBLE_TRANSLATION_SPELLCHECK_DISABLED_KEY: &str =
    "spellcheck_translation_disabled";

mod bubble_action;
mod bubble_aside_ui;
mod bubble_index;
mod bubble_merge;
mod bubble_on_top_ui;
mod bubble_runtime;
mod helpers;
pub mod input;
mod overlay_runtime;
/// Shared per-source-pixel inspection grid. `pub(crate)` because the PS editor
/// (`tabs::ps_editor`) paints the SAME grid from its own viewport under a manual checkbox — see
/// the module header for why the painter carries no magnification gate of its own.
pub mod pixel_grid;
mod scene;
mod settings;
mod touch;
mod types;
mod view_transform;
mod workers;

// Shadow-only world<->screen transform. Computed from the current ScrollArea
// layout each frame but not yet consumed; future increments make it authoritative.
pub use self::view_transform::ViewTransform;

// Pure project `CanvasSettings` -> `SharedCanvasSettings` conversion (the shared model's seed); the
// studio root builds `BubblesModel` from it before any canvas exists.
pub use self::settings::{
    canvas_state_from_project, newest_shared_canvas_settings, save_newest_canvas_settings_to_project_file,
    save_newest_canvas_settings_to_user_file, shared_canvas_settings_from_project, shared_settings_from_state,
};

pub use self::workers::{OverlayAutosaveControl, OverlayAutosavePauseGuard, spawn_overlay_autosave_thread};

// Image-bubble text-area parsing is shared with the typing tab, which seeds created text overlays
// from the per-area text of read-only image bubbles.
pub use self::helpers::parse_image_text_areas;
pub use self::types::ImageTextArea;

pub use self::types::{
    AsideBubbleCompactMode, AsideBubbleSideMode, BubbleAction, BubbleClass, BubbleCopyPasteTarget,
    BubbleDraftScope, BubbleMergeDirection, BubbleMergeRefusal, BubbleMenuCommand, BubbleMenuContext, BubbleMenuOutcome, BubbleMode, BubbleTextField,
    BubbleType, CanvasBottomHint, CanvasHintHelp, CanvasHintRow,
    CanvasState, CanvasUiStatus, OnTopFocusMode, OverlayRectPx, RectCoords,
    SourceTextureUploadBudget, TranslationStatusDisplay,
};

const TEXT_UPSERT_DEBOUNCE_SECS: f64 = 1.0;
const OVERLAY_TILE_SIDE: usize = 1024;
const OVERLAY_UPLOAD_TILE_BUDGET_PER_FRAME: usize = 2;
const OVERLAY_UPLOAD_BYTES_BUDGET_PER_FRAME: usize = 8 * 1024 * 1024;
const OVERLAY_FULL_REBUILD_DIRTY_TILES_THRESHOLD: usize = 12;
const ON_TOP_FOCUS_GAP_PX: f32 = 30.0;
const ON_TOP_MOVE_HANDLE_OFFSET_PX: Vec2 = Vec2::new(16.0, -16.0);
const ON_TOP_MOVE_HANDLE_RADIUS_PX: f32 = 12.0;
const DEFAULT_BUBBLE_RECT_SIDE_SRC_PX: f32 = 100.0;
const LEGACY_DEFAULT_RECT_DELTA_UV: f32 = 0.08;
const BUBBLE_HISTORY_LIMIT: usize = 128;
const BUBBLE_MIN_ANCHOR_MARGIN_PX: f32 = 10.0;
const BUBBLE_ANCHOR_OUTSIDE_RECT_SPAN_MULT: f32 = 0.0;
const DUPLICATE_BUBBLE_OFFSET_PX: f32 = 40.0;
const ON_TOP_FOOTER_RESERVED_HEIGHT_PX: f32 = 220.0;
/// Gap between the canvas edge and the floating Hangul keyboard's default position.
const HANGUL_KEYBOARD_MARGIN_PX: f32 = 16.0;
/// Assumed height of the Hangul keyboard used only to seed its default position near the bottom
/// of the canvas. The window auto-sizes; this never constrains its real height.
const HANGUL_KEYBOARD_DEFAULT_HEIGHT_PX: f32 = 360.0;
/// Floor for the image-bubble preview zoom factor: when zoomed out, the preview
/// image never shrinks below 20% of its fit-to-bubble size.
const IMAGE_BUBBLE_PREVIEW_MIN_ZOOM_SCALE: f32 = 0.2;

/// How long a cached external image-bubble file fingerprint (`len:mtime`) stays valid
/// before the next preview-key check re-stats the file. Bounds external-file `fs::metadata`
/// calls to once per bubble per interval instead of once per frame; an external file edit is
/// still picked up within this window.
const IMAGE_BUBBLE_META_THROTTLE: Duration = Duration::from_secs(1);

/// Minimum device pixels per source pixel at which pixel inspection (NEAREST
/// sampling plus the pixel grid) becomes useful.
///
/// This is resolution-correct: the trigger depends on the physical
/// magnification (`zoom * pixels_per_point`), not raw `zoom`, so the same
/// on-screen pixel size enables inspection on any DPI. ~4 device pixels per
/// source pixel is where a 1-device-pixel grid line stays legible and NEAREST
/// sampling is wanted to read individual source pixels.
pub(crate) const PIXEL_INSPECTION_MIN_DEVICE_PX: f32 = 4.0;

/// Dock tab of the canvas' own controls («Лента»): page counter, zoom, the
/// bubble toggles and the canvas-shortcuts chip. Its body is
/// [`CanvasView::draw_ribbon_tab_body`].
///
/// The tab belongs to `CanvasView`, so this is the ONE definition of its id, and
/// every canvas program tab (translation, cleaning, typing) declares exactly this
/// literal. A stable, non-localised key: it addresses the tab in the persisted
/// layout and derives egui ids, so a localised title must never reach it
/// (`dev-docs/i18n_exclusions.md`, `egui-docs/05-ids-and-i18n.md` §2).
pub const CANVAS_RIBBON_TAB: TabId = TabId::new("canvas.ribbon");

/// Smallest outer size, in points, the dock may shrink the «Лента» panel to.
///
/// Derived from the widest row the body draws — the bubble-opacity
/// `WheelSlider`, whose rail alone is `Spacing::slider_width` (100 pt) plus its
/// value box and label: below this width the label is scrolled away and the
/// panel stops being readable. The height leaves the header plus the four rows
/// at their natural line height.
pub const CANVAS_RIBBON_TAB_MIN_SIZE_PX: Vec2 = Vec2::new(240.0, 120.0);

/// Outer size, in points, the «Лента» panel starts at before its content has
/// been measured once.
///
/// Reconstructed from what the panel measured as an auto-sized `Area` before the
/// migration — its widest row, the bubble-opacity `WheelSlider`, laid out by
/// `egui::Slider` as rail + value + label:
/// `Spacing::slider_width` (100) + `item_spacing.x` (8) + the value `DragValue`
/// (its `min_size` is `interact_size`, so 40) + `item_spacing.x` (8) + the
/// «Прозрачность пузырей» label (~150 pt at the 14 pt body font) ≈ 306 pt of
/// content, plus the panel's own `Frame::popup` margins and border (~14 pt)
/// ≈ 320 pt outer, rounded up for the slack the label estimate carries. The
/// height is the header strip plus the four rows and their spacings.
///
/// The WIDTH matters more than the height and is deliberately not tight: the dock
/// re-measures only a tab's content HEIGHT and reports back the width it was GIVEN
/// (`panel.rs::measured_size`), so this number stays the panel's width until the
/// user resizes it, while the height converges to the content on the second frame.
/// Too narrow would mean permanently scrolling the slider's label out of view.
pub const CANVAS_RIBBON_TAB_INITIAL_SIZE_PX: Vec2 = Vec2::new(340.0, 160.0);

/// Points kept free along the RIGHT edge of the canvas rect for the canvas'
/// vertical scrollbar when a program tab hands the rect to the panel dock.
///
/// The dock lays panels out inside the area it is given and clamps them to it,
/// so reserving the strip here is what keeps a right-anchored panel off the
/// scrollbar. One definition for all three canvas tabs — see [`dock_area_rect`].
pub(crate) const CANVAS_DOCK_AREA_SCROLLBAR_RESERVE_PX: f32 = 24.0;

/// Declares the canvas' «Лента» tab into a program tab's dock frame.
///
/// The ONE declaration of that tab: its title, both size bounds and its body are
/// the canvas' own, and all three canvas program tabs go through here so the
/// three call sites cannot drift apart. `access` is the only thing that differs
/// between them — it picks the canvas and the page count out of the caller's
/// per-frame dock context, which is the caller's own type and therefore cannot
/// be named here.
pub fn declare_ribbon_tab<'frame, C>(
    dock: &mut PanelDock<'_, 'frame, C>,
    access: impl for<'cx> Fn(&'cx mut C) -> (&'cx mut CanvasView, usize) + 'frame,
) {
    dock.tab(CANVAS_RIBBON_TAB)
        .title(CanvasView::ribbon_tab_title)
        .min_size(CANVAS_RIBBON_TAB_MIN_SIZE_PX)
        .initial_size(CANVAS_RIBBON_TAB_INITIAL_SIZE_PX)
        .show(move |ui, cx| {
            let (canvas, total_pages) = access(cx);
            canvas.draw_ribbon_tab_body(ui, total_pages);
        });
}

/// Region a canvas program tab hands to `PanelDock::begin` as its dock area.
///
/// `canvas_rect` minus [`CANVAS_DOCK_AREA_SCROLLBAR_RESERVE_PX`] on the right,
/// never inverted: a canvas narrower than the reserve collapses onto its left
/// edge instead of producing a negative width. All three canvas tabs use this
/// one rule, so a panel docked to the right edge sits identically in each.
#[must_use]
pub fn dock_area_rect(canvas_rect: Rect) -> Rect {
    Rect::from_min_max(
        canvas_rect.min,
        Pos2::new(
            (canvas_rect.right() - CANVAS_DOCK_AREA_SCROLLBAR_RESERVE_PX)
                .max(canvas_rect.left()),
            canvas_rect.bottom(),
        ),
    )
}

/// Device pixels rendered per source pixel for a given canvas zoom and DPI.
///
/// `zoom` is screen points per source pixel; `pixels_per_point` is device
/// pixels per screen point. The product is device pixels per source pixel,
/// clamped to be non-negative. This is the single magnification notion used to
/// gate pixel inspection and the pixel grid.
#[must_use]
pub(crate) fn device_pixels_per_source_for(zoom: f32, pixels_per_point: f32) -> f32 {
    (zoom * pixels_per_point).max(0.0)
}

/// Whether pixel inspection (NEAREST sampling + pixel grid) is recommended at
/// the given magnification. Pure helper so the threshold contract is testable
/// without a live GUI context.
#[must_use]
pub fn pixel_inspection_recommended_for(zoom: f32, pixels_per_point: f32) -> bool {
    device_pixels_per_source_for(zoom, pixels_per_point) >= PIXEL_INSPECTION_MIN_DEVICE_PX
}

/// Additional preview-size multiplier applied to the already fit-to-bubble image
/// size of an `ImageBubble` so the preview shrinks together with the canvas when
/// zoomed out.
///
/// Contract: at `zoom >= 1.0` the factor is `1.0` (the image is never enlarged);
/// at `zoom < 1.0` the factor shrinks proportionally with `zoom`, floored at
/// `IMAGE_BUBBLE_PREVIEW_MIN_ZOOM_SCALE` (0.2) so the preview never drops below
/// 20% of its fit-to-bubble size, including at zero or negative `zoom`.
#[must_use]
fn image_bubble_zoom_preview_scale(zoom: f32) -> f32 {
    zoom.clamp(IMAGE_BUBBLE_PREVIEW_MIN_ZOOM_SCALE, 1.0)
}

/// Computes the on-screen size of an `ImageBubble` preview from its source pixel size.
///
/// Single source of truth shared by aside layout (slot-height reservation) and the draw pass
/// so a card never packs against a size different from the one drawn in the same frame.
///
/// `source_px` is the decoded preview size `[w, h]` (each treated as at least 1 px).
/// `available_width` is the preview content width inside the card frame, `max_h` caps the
/// preview height (bubble max/min width), and `zoom` is the current canvas zoom.
/// The size is `fit_to_bubble * image_bubble_zoom_preview_scale(zoom)`, where `fit_to_bubble`
/// scales the source to fit `available_width` x `max_h` without upscaling (clamped to `[0.01, 1.0]`).
#[must_use]
fn image_bubble_preview_size(
    source_px: [usize; 2],
    available_width: f32,
    max_h: f32,
    zoom: f32,
) -> egui::Vec2 {
    // Image pixel dimensions: real decoded previews fit well within f32's exact-integer
    // range, so the precision loss is harmless for these domain-bounded values.
    #[allow(clippy::cast_precision_loss)]
    let source_w = source_px[0].max(1) as f32;
    #[allow(clippy::cast_precision_loss)]
    let source_h = source_px[1].max(1) as f32;
    let max_h = max_h.max(1.0);
    let scale = (available_width.max(1.0) / source_w)
        .min(max_h / source_h)
        .clamp(0.01, 1.0);
    let zoom_factor = image_bubble_zoom_preview_scale(zoom);
    egui::vec2(
        source_w * scale * zoom_factor,
        source_h * scale * zoom_factor,
    )
}

/// Geometry context passed to `CanvasHooks::canvas_scrollbar_marks` so a tab can
/// place marks on the canvas vertical scrollbar.
///
/// `content_y` maps a page-relative vertical position to the scroll content
/// space (`0.0` at the content top, `content_size_y` at the bottom) — the same
/// space `ScrollSpan::ContentPixels` expects. The mapping is `world_y * zoom`,
/// where `world_y` comes from this frame's per-page world layout.
pub struct CanvasScrollbarContext<'a> {
    canvas: &'a CanvasView,
    project: &'a ProjectData,
    content_size_y: f32,
}

impl CanvasScrollbarContext<'_> {
    /// The canvas bubble set (model + runtime), sorted by id.
    ///
    /// Built on demand so tabs that draw no marks pay nothing: the snapshot is a
    /// per-call allocation, so callers should bind it once.
    #[must_use]
    pub fn bubbles(&self) -> Vec<Bubble> {
        self.canvas.hook_bubbles_snapshot(self.project)
    }

    /// Total scrollable content length along the vertical axis, in content points.
    #[must_use]
    pub fn content_size_y(&self) -> f32 {
        self.content_size_y
    }

    /// The user's chosen mode for showing translation status on the scrollbar.
    #[must_use]
    pub fn translation_status_display(&self) -> TranslationStatusDisplay {
        self.canvas.state.translation_status_display
    }

    /// Content-space Y for vertical fraction `v` (`0.0..=1.0`) of page `img_idx`,
    /// or `None` if that page was not laid out this frame.
    #[must_use]
    pub fn content_y(&self, img_idx: usize, v: f32) -> Option<f32> {
        self.world_y(img_idx, v).map(|world_y| self.content_y_from_world(world_y))
    }

    /// Zoom-independent world-space Y (unscaled page points) for vertical fraction `v`
    /// (`0.0..=1.0`) of page `img_idx`, or `None` if that page was not laid out this frame.
    /// Equal [`Self::page_layout_key`]s give equal results, so a tab may cache it across frames.
    #[must_use]
    pub fn world_y(&self, img_idx: usize, v: f32) -> Option<f32> {
        let world_rect = self.canvas.scene.page_world_rects.get(img_idx)?;
        if world_rect.height() <= 0.0 {
            return None;
        }
        Some(world_rect.top() + v.clamp(0.0, 1.0) * world_rect.height())
    }

    /// Content-space Y of a [`Self::world_y`] value at this frame's zoom.
    #[must_use]
    pub fn content_y_from_world(&self, world_y: f32) -> f32 {
        world_y * self.canvas.state.zoom
    }

    /// Fingerprint of this frame's vertical page layout (every page's world top and height): equal
    /// keys mean [`Self::world_y`] returns the same value for every page and fraction. Zoom is not
    /// part of it. O(pages), no allocation.
    #[must_use]
    pub fn page_layout_key(&self) -> u64 {
        page_vertical_layout_key(&self.canvas.scene.page_world_rects)
    }

    /// Identity of the bubble set [`Self::bubbles`] returns, for caching data derived from it
    /// across frames: see [`HookBubblesKey`]. Cheap (one brief model lock, one `Arc` clone).
    #[must_use]
    pub fn bubbles_key(&self) -> HookBubblesKey {
        self.canvas.hook_bubbles_key(self.project)
    }
}

/// Fingerprint of the vertical extent (top, height) of every page world rect, in order.
fn page_vertical_layout_key(page_world_rects: &[Rect]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    page_world_rects.len().hash(&mut hasher);
    for rect in page_world_rects {
        rect.top().to_bits().hash(&mut hasher);
        rect.height().to_bits().hash(&mut hasher);
    }
    hasher.finish()
}

/// Identity of the bubble set `CanvasView::hook_bubbles_snapshot` returns for a frame's
/// `ProjectData` (see [`CanvasScrollbarContext::bubbles_key`]).
///
/// Two keys are equal when they hold the SAME `ProjectData::bubbles` allocation (`Arc::ptr_eq`)
/// and the same [`CanvasView::hook_bubbles_revision`]. The allocation is held, not just its
/// address, so a freed and reused address can never alias an old key, and an in-place
/// `Arc::make_mut` on a shared allocation always yields a new one. The revision catches the
/// runtime-only bubbles (created, not yet in the model). Residual: an edit to a runtime-only
/// bubble that changes neither the model revision nor the runtime count / next id shows only once
/// it reaches the model (the canvas flushes runtime edits to the model within the same or a
/// debounced later frame).
#[derive(Clone)]
pub struct HookBubblesKey {
    project_bubbles: Arc<Vec<Bubble>>,
    revision: u64,
}

impl PartialEq for HookBubblesKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.project_bubbles, &other.project_bubbles) && self.revision == other.revision
    }
}

impl Eq for HookBubblesKey {}

impl std::fmt::Debug for HookBubblesKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookBubblesKey")
            .field("project_bubbles", &Arc::as_ptr(&self.project_bubbles))
            .field("revision", &self.revision)
            .finish()
    }
}

pub trait CanvasHooks {
    /// A `canvas.page.click` gesture on page `page_idx` at `scene_pos` (screen points). Called for
    /// read-only canvases too, before the canvas' own handling; return `true` to consume the
    /// click (the canvas then neither deselects nor places a bubble in move mode). Default:
    /// `false`.
    fn on_page_click(&mut self, _page_idx: usize, _scene_pos: Pos2) -> bool {
        false
    }

    /// Returns marks to paint on the canvas vertical scrollbar this frame.
    ///
    /// The tab fully owns mark content and geometry; positions are expressed in
    /// content space via [`CanvasScrollbarContext::content_y`]. Default: none.
    fn canvas_scrollbar_marks(&mut self, _ctx: &CanvasScrollbarContext<'_>) -> Vec<ScrollMark> {
        Vec::new()
    }

    fn draw_canvas_mask_overlay_on_page(
        &mut self,
        _ui: &mut egui::Ui,
        _ctx: &egui::Context,
        _page_idx: usize,
        _image_rect: Rect,
        _zoom: f32,
    ) {
    }

    fn draw_canvas_overlay_on_page(
        &mut self,
        _ui: &mut egui::Ui,
        _ctx: &egui::Context,
        _page_idx: usize,
        _image_rect: Rect,
        _zoom: f32,
    ) {
    }

    /// Draws everything the owning program tab floats over the canvas, including
    /// its PANEL DOCK.
    ///
    /// `panel_dock` is the studio window's single dock state
    /// (`StudioApp::panel_dock`), lent through [`CanvasDrawParams::panel_dock`]
    /// for this frame only — the canvas itself never reads or writes it. This is
    /// where all three canvas tabs run `PanelDock::begin` … `end`, and the reason
    /// it is HERE rather than after `CanvasView::draw` returns is one: the
    /// «Лента» tab's edits must reach `publish_canvas_settings` in the same frame
    /// they are made.
    ///
    /// Creation order inside the hook decides nothing about z-order. Within one
    /// `Order`, egui keeps a persistent layer list and re-sorts it STABLY on
    /// every pass (`egui-0.36.2/src/memory/mod.rs:1358-1372`, stable `sort_by_key` in `Areas::end_pass`), so
    /// areas of one order keep whatever relative order they already had; what does
    /// move a layer up is `Area::begin`'s `move_to_top` for an area that was not
    /// visible last frame (`egui-0.36.2/src/containers/area.rs:548-553`), and only
    /// within its own order. The canvas' capture area lives on `Order::Background`
    /// (`input::capture_layer_for`, `CanvasView::draw_capture_area`), always below
    /// the dock's `Order::Foreground` panels, so however often it is raised it never
    /// takes a click meant for a panel.
    fn draw_canvas_overlay_top_left(
        &mut self,
        _ctx: &egui::Context,
        _canvas_rect: egui::Rect,
        _canvas: &mut CanvasView,
        _project: &ProjectData,
        _status: CanvasUiStatus,
        _panel_dock: &mut PanelDockState,
    ) {
    }

    fn has_bubble_header(&mut self, _bubble: &Bubble, _editable: bool) -> bool {
        false
    }

    fn build_bubble_header(&mut self, _ui: &mut egui::Ui, _bubble: &Bubble, _editable: bool) {}

    fn readonly_aside_header_width_hint(
        &mut self,
        _ui: &egui::Ui,
        _bubble: &Bubble,
        _editable: bool,
    ) -> Option<f32> {
        None
    }

    fn build_bubble_footer(
        &mut self,
        _ui: &mut egui::Ui,
        _project: &ProjectData,
        _bubble: &Bubble,
        _editable: bool,
    ) {
    }

    fn bubble_status_style(
        &mut self,
        _bubble: &Bubble,
        _editable: bool,
        _canvas: &CanvasView,
    ) -> Option<BubbleBorderStyle> {
        None
    }

    fn should_hide_on_top_bubble(
        &mut self,
        _page_idx: usize,
        _bubble: &Bubble,
        _bubble_rect: Rect,
    ) -> bool {
        false
    }

    fn should_hide_aside_bubble_line(
        &mut self,
        _page_idx: usize,
        _bubble: &Bubble,
        _line_start: Pos2,
        _line_end: Pos2,
    ) -> bool {
        false
    }

    fn on_bubble_action(&mut self, _action: BubbleAction, _bubble_id: i64) {}

    /// A merge the bubble menu queued was refused at drain time: nothing changed and the request
    /// is not retried, so this is where the user learns why the click did nothing. The canvas has
    /// already logged it. Default: nothing.
    fn on_bubble_merge_refused(&mut self, _ctx: &egui::Context, _refusal: BubbleMergeRefusal) {}

    /// The tab hands every bubble text it still holds back in its OWN debounce (typed outside the
    /// canvas, e.g. in a panel) for the bubbles `scope` names to `canvas` now, through
    /// `CanvasView::set_bubble_texts_from_panel`, and forgets those drafts. Called by the canvas
    /// right before an operation that rewrites bubbles from history or joins them:
    /// - a merge (`BubbleDraftScope::Bubbles([kept, absorbed])`): the drafts are flushed as their own
    ///   undo entry and joined, instead of overwriting the merged bubble once their debounce ends;
    ///   also called when the merge is then refused (the regular flush writes them);
    /// - an undo / redo (`BubbleDraftScope::All`): the drafts become their own history entry, so an
    ///   undo reverts exactly the just-typed draft instead of an older entry.
    ///
    /// Must only touch the named bubbles' runtime texts; it runs inside `CanvasView::draw`.
    /// Default: nothing (a tab without own drafts).
    fn flush_bubble_text_drafts(&mut self, _canvas: &mut CanvasView, _project: &ProjectData, _scope: BubbleDraftScope<'_>, _now_s: f64) {}

    fn draw_canvas_page_context_menu(
        &mut self,
        _ui: &mut egui::Ui,
        _project: &ProjectData,
        _page_idx: usize,
        _page_uv: Pos2,
    ) -> bool {
        false
    }

    fn suppress_canvas_page_context_menu(&self, _page_idx: usize) -> bool {
        false
    }

    /// The binding text the page menu shows next to its "Create bubble" item (the registry label
    /// of the tab's own create-bubble command, read this frame), or `None` when the tab has no
    /// such command or it is unbound. The canvas names no tab action itself. Default: `None`.
    fn page_menu_create_bubble_shortcut(&self) -> Option<String> {
        None
    }
}

pub struct CanvasDrawParams<'a> {
    pub ctx: &'a egui::Context,
    pub ui: &'a mut egui::Ui,
    pub project: &'a ProjectData,
    pub page_infos: &'a HashMap<usize, PageImageInfo>,
    pub texture_cache: &'a mut HashMap<usize, PageTexture>,
    pub status: CanvasUiStatus,
    pub source_upload_budget: &'a mut SourceTextureUploadBudget,
    pub hooks: &'a mut dyn CanvasHooks,
    /// The studio window's panel-dock state, owned by `StudioApp` and lent for
    /// this frame. The canvas only CARRIES it: it hands it to
    /// [`CanvasHooks::draw_canvas_overlay_top_left`], the one place all three
    /// canvas tabs run their dock, and touches nothing in it itself. The borrow
    /// must be disjoint from `hooks` and from the `CanvasView` being drawn,
    /// which it is by construction — all three are separate fields of `StudioApp`
    /// or of the drawing tab.
    pub panel_dock: &'a mut PanelDockState,
    /// This frame's input, decided by the studio's `InputRouter::begin_frame` before any tab drew:
    /// the canvas reads the shared `view.*` set, its own commands and its gestures from it.
    pub input: &'a InputFrame,
    /// The studio's input registry: binding labels of the canvas' own shortcuts chip.
    pub input_registry: &'a InputRegistry,
}

pub struct CanvasView {
    pub state: CanvasState,
    pub editable: bool,
    scroll_area_id_salt: &'static str,
    bubble_runtime: BubbleRuntimeState,
    overlay_runtime: OverlayRuntimeState,
    scene: CanvasSceneState,
    settings_runtime: CanvasSettingsRuntime,
    image_bubble_preview_cache: HashMap<i64, ImageBubblePreviewCacheEntry>,
    // Throttled per-bubble external file fingerprint (`len:mtime`) plus the instant it was
    // last refreshed, so the preview key is not stat-ing the filesystem every frame.
    image_bubble_meta_cache: HashMap<i64, (Instant, String)>,
    pixel_sampling_nearest: bool,
    pixel_grid_visible: bool,
    /// Per-frame content of the collapsible bottom-center keyboard-shortcut hint. Set by the
    /// owning tab each frame via `set_bottom_hint`; `None` hides the hint entirely.
    bottom_hint: Option<CanvasBottomHint>,
    /// Live collapsed state of the bottom hint. Seeded once from `user_config` at tab construction
    /// via `set_bottom_hint_collapsed`, then toggled only by the arrow button. `false` = expanded.
    bottom_hint_collapsed: bool,
    /// This frame's input, held for the duration of `draw` (the scene and bubble passes resolve
    /// their gestures from it); `None` outside `draw`.
    input_frame: Option<InputFrame>,
    /// Binding labels of the shortcuts chip, rebuilt on a registry revision or locale change.
    labels: CanvasLabels,
    /// This frame's `id -> persisted bubble` index for the aside and on-top passes; reset at the
    /// start and end of `draw`, built on first use.
    bubble_index: bubble_index::FrameBubbleIndex,
}

impl Default for CanvasView {
    fn default() -> Self {
        Self {
            state: CanvasState::default(),
            editable: true,
            scroll_area_id_salt: "canvas_scroll",
            bubble_runtime: BubbleRuntimeState::default(),
            overlay_runtime: OverlayRuntimeState::default(),
            scene: CanvasSceneState::default(),
            settings_runtime: CanvasSettingsRuntime::default(),
            image_bubble_preview_cache: HashMap::new(),
            image_bubble_meta_cache: HashMap::new(),
            pixel_sampling_nearest: false,
            pixel_grid_visible: false,
            bottom_hint: None,
            bottom_hint_collapsed: false,
            input_frame: None,
            labels: CanvasLabels::default(),
            bubble_index: bubble_index::FrameBubbleIndex::default(),
        }
    }
}

struct ImageBubblePreviewCacheEntry {
    key: String,
    texture: Option<TextureHandle>,
    size_px: [usize; 2],
    error: Option<String>,
}

impl Drop for CanvasView {
    fn drop(&mut self) {
        self.overlay_runtime.shutdown();
        if self
            .settings_runtime
            .canvas_settings_save_tx
            .send(None)
            .is_err()
        {
            runtime_log::log_warn(
                "[canvas::settings] failed to signal canvas settings saver shutdown",
            );
        }
        if let Some(handle) = self.settings_runtime.canvas_settings_save_thread.take()
            && handle.join().is_err()
        {
            runtime_log::log_warn(
                "[canvas::settings] canvas settings saver thread panicked during shutdown",
            );
        }
    }
}

/// Whether `claim` (this frame's claim on a canvas view) locks the view: any running claim except
/// the zoom drag itself. Strokes, rectangle selections and press actions work in screen positions,
/// so the page must neither zoom nor wheel-scroll under them.
#[must_use]
fn claim_locks_view(claim: Option<&ms_input::ClaimedGesture>) -> bool {
    claim.is_some_and(|claim| claim.action != view::ZOOM_DRAG && !matches!(claim.phase, GesturePhase::Finished(_)))
}

impl CanvasView {
    fn ensure_overlay_for_page_size(&mut self, page_idx: usize, size_px: [usize; 2]) -> bool {
        self.overlay_runtime
            .ensure_overlay_for_page_size(page_idx, size_px)
    }

    fn page_source_size_from_scene(&self, page_idx: usize) -> Option<[usize; 2]> {
        let page_rect = self.page_world_rect(page_idx)?;
        let w = page_rect.width().round().max(1.0) as usize;
        let h = page_rect.height().round().max(1.0) as usize;
        Some([w, h])
    }

    fn poll_overlay_prepare_results(&mut self) {
        self.overlay_runtime.poll_prepare_results();
    }

    fn has_pending_overlay_work(&self) -> bool {
        self.overlay_runtime.has_pending_work()
    }

    pub fn set_overlays_model(&mut self, model: Arc<Mutex<CleanOverlaysModel>>) {
        self.overlay_runtime.set_model(model);
        self.sync_cache_pages_setting_to_model();
    }

    pub fn clean_overlays_model_handle(&self) -> Option<Arc<Mutex<CleanOverlaysModel>>> {
        self.overlay_runtime.model_handle()
    }

    /// The [`HookBubblesKey`] of `hook_bubbles_snapshot(project)` at this moment.
    #[must_use]
    pub fn hook_bubbles_key(&self, project: &ProjectData) -> HookBubblesKey {
        HookBubblesKey {
            project_bubbles: Arc::clone(&project.bubbles),
            revision: self.hook_bubbles_revision(),
        }
    }

    pub fn hook_bubbles_snapshot(&self, project: &ProjectData) -> Vec<Bubble> {
        let mut bubbles = project.bubbles.as_ref().clone();
        let mut known_ids: HashSet<i64> = bubbles.iter().map(|bubble| bubble.id).collect();
        let mut runtime_only = self
            .bubble_runtime
            .runtime_bubbles
            .values()
            .filter(|runtime| known_ids.insert(runtime.id))
            .map(|runtime| self.hook_bubble_for_runtime(project, runtime))
            .collect::<Vec<_>>();
        bubbles.append(&mut runtime_only);
        bubbles.sort_by_key(|bubble| bubble.id);
        bubbles
    }

    /// Paints tab-provided marks on the canvas vertical scrollbar, then re-draws
    /// the handle on top so it stays visible above the marks.
    ///
    /// `output` is the `ScrollArea::both` result from `draw_canvas_scene`. No-op
    /// when there is no vertical overflow (no vertical bar drawn) or the active
    /// tab returns no marks. The bar geometry mirrors egui's solid (non-floating)
    /// vertical bar so the re-drawn handle and marks align with the native bar.
    /// Cache the scrollbar rects for the current frame from the scroll output, so
    /// tabs can occlude tool cursors/input over the bars. `None` on an axis with
    /// no overflow (egui draws no bar there).
    ///
    /// Placement depends on the bar style: **solid** bars sit just *outside*
    /// `inner_rect` (content is shrunk), **floating** (egui's default) bars
    /// overlay the *inside* edge (`auto_shrink(false)` keeps `inner_rect` full).
    /// The strip is widened by both margins so hovering anywhere near the bar
    /// counts. Mirrors egui's bar geometry (see `render_scrollbar_marks` and the
    /// `marked_scroll` widget).
    fn cache_scrollbar_rects(&mut self, ctx: &egui::Context, inner: Rect, content: Vec2) {
        let scroll = ctx.global_style().spacing.scroll;
        let thickness = scroll.bar_width + scroll.bar_inner_margin + scroll.bar_outer_margin;
        // Match egui's own "is the bar drawn" test (see `render_scrollbar_marks`).
        let v_overflow = content.y > inner.height() + 0.5;
        let h_overflow = content.x > inner.width() + 0.5;
        let (v_rect, h_rect) = if scroll.floating {
            (
                Rect::from_min_max(
                    egui::pos2(inner.right() - thickness, inner.top()),
                    egui::pos2(inner.right(), inner.bottom()),
                ),
                Rect::from_min_max(
                    egui::pos2(inner.left(), inner.bottom() - thickness),
                    egui::pos2(inner.right(), inner.bottom()),
                ),
            )
        } else {
            (
                Rect::from_min_max(
                    egui::pos2(inner.right(), inner.top()),
                    egui::pos2(inner.right() + thickness, inner.bottom()),
                ),
                Rect::from_min_max(
                    egui::pos2(inner.left(), inner.bottom()),
                    egui::pos2(inner.right(), inner.bottom() + thickness),
                ),
            )
        };
        self.scene.scroll_vertical_bar_rect = v_overflow.then_some(v_rect);
        self.scene.scroll_horizontal_bar_rect = h_overflow.then_some(h_rect);
    }

    /// True if `pos` is over a canvas scrollbar drawn this frame. Tabs use this to
    /// hide a brush cursor (and gate tool input) over the bars, the same way they
    /// hide it over floating panels.
    #[must_use]
    pub fn pointer_over_scrollbar(&self, pos: Pos2) -> bool {
        self.scene
            .scroll_vertical_bar_rect
            .is_some_and(|rect| rect.contains(pos))
            || self
                .scene
                .scroll_horizontal_bar_rect
                .is_some_and(|rect| rect.contains(pos))
    }

    pub(crate) fn render_scrollbar_marks(
        &self,
        ui: &egui::Ui,
        output: &egui::scroll_area::ScrollAreaOutput<()>,
        project: &ProjectData,
        hooks: &mut dyn CanvasHooks,
    ) {
        let inner = output.inner_rect;
        let content_size_y = output.content_size.y;
        // No vertical overflow -> egui draws no vertical bar, nothing to mark.
        if content_size_y <= inner.height() + 0.5 {
            return;
        }
        let ctx = CanvasScrollbarContext {
            canvas: self,
            project,
            content_size_y,
        };
        let marks = hooks.canvas_scrollbar_marks(&ctx);
        if marks.is_empty() {
            return;
        }

        // Solid (non-floating) vertical bar: a `bar_width` column just right of the
        // content, travelling over the viewport height. Matches egui's cross-axis
        // placement (`inner_rect.right() + bar_inner_margin`).
        let scroll = ui.spacing().scroll;
        let track_rect = Rect::from_min_max(
            egui::pos2(inner.right() + scroll.bar_inner_margin, inner.top()),
            egui::pos2(
                inner.right() + scroll.bar_inner_margin + scroll.bar_width,
                inner.bottom(),
            ),
        );
        let geometry = BarGeometry {
            track_rect,
            content_size: content_size_y,
            viewport: inner.height(),
            offset: output.state.offset.y,
        };

        let painter = ui.painter();
        paint_marks_on_bar(painter, &geometry, marks, 1.0);

        // Re-draw the handle above the marks so it stays visible; use the hovered
        // visual when the pointer is over it, for parity with the native handle.
        let handle_rect = geometry.handle_rect(scroll.handle_min_length);
        let hovered = ui.rect_contains_pointer(handle_rect);
        let (handle_color, corner_radius) = {
            let widgets = &ui.visuals().widgets;
            let visuals = if hovered {
                &widgets.hovered
            } else {
                &widgets.inactive
            };
            let color = if scroll.foreground_color {
                visuals.fg_stroke.color
            } else {
                visuals.bg_fill
            };
            (color, visuals.corner_radius)
        };
        painter.rect_filled(handle_rect, corner_radius, handle_color);
    }

    /// Returns a cheap fingerprint of the bubble set that `hook_bubbles_snapshot(project)` would
    /// produce, for gating expensive per-frame work without rebuilding the snapshot.
    ///
    /// The value combines the persisted [`BubblesModel::revision`] (bumped on every model mutation)
    /// with the canvas runtime-only bubble set: the count of `runtime_bubbles` and `next_bubble_id`.
    /// A bubble that has just been created but lives only in `runtime_bubbles` (not yet flushed to
    /// the model) bumps either the runtime count or `next_bubble_id`, so the returned value changes
    /// even though the model revision has not moved yet. The value is monotonic-ish, not strictly
    /// monotonic: it is a fingerprint meant for equality comparison between frames (changed vs.
    /// unchanged), not for ordering. When no model is bound the model component is treated as 0.
    #[must_use]
    pub fn hook_bubbles_revision(&self) -> u64 {
        let model_revision = self
            .bubble_runtime
            .bubbles_model
            .as_ref()
            .and_then(|model| model.lock().ok().map(|locked| locked.revision()))
            .unwrap_or(0);
        // Fold the two runtime-only signals into the model revision with mixing constants so a
        // change in any single component reliably changes the result (rather than canceling out).
        let runtime_count =
            u64::try_from(self.bubble_runtime.runtime_bubbles.len()).unwrap_or(u64::MAX);
        // `next_bubble_id` is a positive, monotonically increasing counter; reinterpret its bits so
        // any change to it perturbs the fingerprint without a fallible or lossy conversion.
        let next_id_bits = u64::from_ne_bytes(self.bubble_runtime.next_bubble_id.to_ne_bytes());
        model_revision
            .wrapping_mul(0x0000_0100_0000_01b3)
            .wrapping_add(runtime_count.wrapping_mul(0x9E37_79B9_7F4A_7C15))
            .wrapping_add(next_id_bits)
    }

    /// Sets the pages whose clean overlay is NOT painted from the next `draw` on, replacing the
    /// previous set (`&[]` paints every page). Meant for a tool preview that fully replaces a
    /// page's overlay (base + stroke); every other page keeps its overlay. A suppressed page in
    /// view still uploads its pending GPU work, so [`Self::overlay_page_settled`] keeps moving.
    pub fn set_overlay_render_suppressed_pages(&mut self, pages: &[usize]) {
        self.overlay_runtime.set_render_suppressed_pages(pages);
    }

    /// Whether a preview standing in for `page_idx`'s overlay may stop doing so, as of the last
    /// `draw`: the page's GPU textures show exactly its CPU overlay (no prepare in flight, no
    /// prepared or dirty tiles left), or the page was not processed by that draw (out of view,
    /// clean overlays hidden, no model) so its pending work cannot progress and waiting is
    /// pointless. Cheap; meant to be asked at the top of a frame, before the suppression set.
    #[must_use]
    pub fn overlay_page_settled(&self, page_idx: usize) -> bool {
        self.overlay_runtime.page_settled(page_idx)
    }

    /// The change generation of `page_idx`'s CPU clean overlay on this canvas: two equal readings
    /// mean nobody changed the page's pixels in between (an own edit, a model sync such as an
    /// undo or another writer, a lazy load, a drop all move it). `0` for a page that never had
    /// an overlay here.
    #[must_use]
    pub fn overlay_page_generation(&self, page_idx: usize) -> u64 {
        self.overlay_runtime.page_generation(page_idx)
    }

    pub fn set_overlay_upload_min_interval_s(&mut self, seconds: f64) {
        self.overlay_runtime.set_upload_min_interval_s(seconds);
    }

    pub fn set_pixel_sampling_nearest(&mut self, enabled: bool) {
        self.pixel_sampling_nearest = enabled;
    }

    pub fn set_pixel_grid_visible(&mut self, visible: bool) {
        self.pixel_grid_visible = visible;
    }

    pub fn pixel_sampling_nearest(&self) -> bool {
        self.pixel_sampling_nearest
    }

    pub fn source_pixel_inspection_active(&self) -> bool {
        self.pixel_sampling_nearest
    }

    /// Device pixels rendered per source pixel at the current zoom and the
    /// given context DPI. Single source of truth for inspection magnification.
    #[must_use]
    pub fn device_pixels_per_source(&self, ctx: &egui::Context) -> f32 {
        device_pixels_per_source_for(self.state.zoom, ctx.pixels_per_point())
    }

    /// Whether pixel inspection (NEAREST sampling + pixel grid) is recommended
    /// at the current zoom and DPI. Drives both NEAREST sampling and the grid.
    #[must_use]
    pub fn pixel_inspection_recommended(&self, ctx: &egui::Context) -> bool {
        self.device_pixels_per_source(ctx) >= PIXEL_INSPECTION_MIN_DEVICE_PX
    }

    pub fn draw_pixel_grid_overlay(&self, ui: &mut egui::Ui) {
        self.draw_visible_pixel_grid_overlay(ui);
    }

    pub fn active_source_page_window(&self, neighbor_radius: usize) -> HashSet<usize> {
        let mut active = HashSet::new();
        if let Some(visible_scene_rect) = self.scene.visible_scene_rect {
            for (page_idx, rect) in self.scene.page_rects.iter().enumerate() {
                if rect.is_positive() && rect.intersects(visible_scene_rect) {
                    active.insert(page_idx);
                }
            }
        }
        let center = self.scene.scroll_center_idx;
        let first = center.saturating_sub(neighbor_radius);
        let last = center.saturating_add(neighbor_radius);
        active.extend(first..=last);
        active
    }

    pub fn set_clean_overlays_visible(&mut self, visible: bool) {
        self.overlay_runtime.set_clean_overlays_visible(visible);
    }

    pub fn set_clean_overlays_visible_for_canvas_only(&mut self, visible: bool) {
        self.overlay_runtime
            .set_clean_overlays_visible_for_canvas_only(visible);
    }

    pub fn clean_overlays_visible(&self) -> bool {
        self.overlay_runtime.clean_overlays_visible()
    }

    pub fn evict_clean_overlay_gpu_cache(
        &mut self,
        request: &CacheEvictionRequest,
    ) -> CacheEvictionReport {
        self.overlay_runtime.evict_cache(request)
    }

    /// Current page: the laid-out page whose vertical span the viewport center line is over;
    /// in an inter-page gap the page above it, above the first page the first page. Updated on
    /// every scene pass; `0` before any page was laid out.
    #[must_use]
    pub fn current_page_idx(&self) -> usize {
        self.scene.scroll_center_idx
    }

    pub fn set_scroll_area_id_salt(&mut self, id_salt: &'static str) {
        self.scroll_area_id_salt = id_salt;
    }

    /// Current zoom plus strip-independent scroll position of this canvas, for cross-tab
    /// viewport synchronization (see [`CanvasViewportSnapshot`]).
    ///
    /// `laid_out` reports whether the position means anything: `scroll_inner_rect` is `Some` only
    /// after a real scene pass, so a canvas that was never drawn publishes a zoom-only snapshot.
    #[must_use]
    pub fn viewport_snapshot(&self) -> CanvasViewportSnapshot {
        CanvasViewportSnapshot {
            zoom: self.state.zoom,
            scroll_x_from_center: self.scroll_x_from_center(),
            scroll_y: self.scene.scroll_offset.y,
            laid_out: self.scene.scroll_inner_rect.is_some(),
        }
    }

    /// Restores `snapshot` onto this canvas: the zoom applies immediately, the scroll position is
    /// queued for the next draw, which resolves it against the strip it lays out (this canvas'
    /// aside presence is only rebuilt in `draw`).
    ///
    /// A snapshot with `laid_out == false` carries no usable offset (see
    /// [`CanvasViewportSnapshot::laid_out`]): only its zoom is applied, and every pending
    /// navigation request as well as the automatic horizontal centering are left untouched — an
    /// unusable snapshot is not a navigation intent and must not supersede a pending focus.
    pub fn apply_viewport_snapshot(&mut self, snapshot: CanvasViewportSnapshot) {
        self.state.zoom = snapshot.zoom.clamp(CANVAS_ZOOM_MIN, CANVAS_ZOOM_MAX);
        if !snapshot.laid_out {
            return;
        }
        let request = PendingScrollOffset::FromCenter {
            scroll_x_from_center: snapshot.scroll_x_from_center,
            scroll_y: snapshot.scroll_y.max(0.0),
        };
        // Provisional read-back until the next scene pass replaces it: resolved against this
        // canvas' last laid-out strip, so a zoom-anchor capture or a snapshot taken before that
        // pass already reports (approximately) the restored position. A canvas that was never
        // laid out has no strip to resolve against, so its provisional x is the left edge.
        self.scene.scroll_offset = match self.scene.scroll_inner_rect {
            Some(rect) => self.resolve_pending_scroll_offset(request, rect.width()),
            None => egui::vec2(0.0, snapshot.scroll_y.max(0.0)),
        };
        self.scene.pending_scroll_offset = Some(request);
        self.scene.pending_zoom_anchor = None;
        // A snapshot restore is a full explicit viewport and the newest navigation intent: it
        // supersedes any not-yet-applied deferred page focus.
        self.scene.pending_focus = None;
        self.latch_horizontal_centering();
    }

    /// Current page index plus the page-local source-pixel point shown at the center of the
    /// viewport, for handing the view off to tabs that do not share the canvas scroll model
    /// (e.g. the standalone PS editor). `None` until the scene has been laid out at least once.
    ///
    /// The center lies inside the page except when the viewport center line is in the gap below
    /// the current page (or above the first / below the last page); the receiver is expected to
    /// clamp it to its own page bounds.
    pub fn current_page_local_view_center(&self) -> Option<(usize, Vec2)> {
        let page_idx = self.current_page_idx();
        let visible = self.scene.visible_scene_rect?;
        let page_rect = self.page_scene_rect(page_idx)?;
        let zoom = self.state.zoom;
        if zoom <= f32::EPSILON {
            return None;
        }
        let local_px = (visible.center() - page_rect.min) / zoom;
        Some((page_idx, local_px))
    }

    /// Scrolls/zooms so that `center_px` (page-local source pixels) of `page_idx` is centered in
    /// the viewport at `zoom`. Inverse of [`Self::current_page_local_view_center`].
    ///
    /// The zoom applies immediately; the scroll target is recorded as a deferred focus request
    /// (`center_px == None` means "the center of the page", resolved from `PageImageInfo` at
    /// apply time). `try_apply_pending_focus` applies the request from `draw` as soon as the
    /// page's world rect is known, so focusing a canvas that has never been laid out (e.g. a tab
    /// that was never opened) scrolls right after its first frame instead of being lost. A newer
    /// `focus_page` or [`Self::apply_viewport_snapshot`] call replaces the pending request.
    pub fn focus_page(&mut self, page_idx: usize, center_px: Option<Vec2>, zoom: f32) {
        self.state.zoom = zoom.clamp(CANVAS_ZOOM_MIN, CANVAS_ZOOM_MAX);
        // The focus is the newest navigation intent: stale zoom-anchor / raw-offset requests
        // must not override it when the next draw resolves its scroll offset.
        self.scene.pending_zoom_anchor = None;
        self.scene.pending_scroll_offset = None;
        self.scene.pending_focus = Some(PendingPageFocus {
            page_idx,
            center_px,
        });
    }

    /// Applies a pending [`Self::focus_page`] request if it is resolvable: the page's world rect
    /// must be known from a scene layout (the layout is zoom-independent, so a stale-but-present
    /// rect from the last draw is fine) and the focus center must be explicit or derivable from
    /// `page_infos`. Returns `true` when the request was applied (and cleared); an unresolvable
    /// request stays pending for a later call. The resolved offset is expressed in scroll-offset
    /// space and clamped to the current scrollable range, so focusing the center of the widest page
    /// yields exactly the centered offset. Invoked from `draw` twice: before the frame clears
    /// the previous layout (same-frame apply for an already-laid-out canvas) and after the scene
    /// pass (freshly opened canvas whose first layout just happened).
    fn try_apply_pending_focus(&mut self, page_infos: &HashMap<usize, PageImageInfo>) -> bool {
        let Some(request) = self.scene.pending_focus else {
            return false;
        };
        let center = request.center_px.or_else(|| {
            page_infos
                .get(&request.page_idx)
                .and_then(page_info_content_size)
                .map(|size| size * 0.5)
        });
        let (Some(center), Some(world_rect)) = (center, self.page_world_rect(request.page_idx))
        else {
            return false;
        };
        self.scene.pending_focus = None;
        let zoom = self.state.zoom;
        let viewport = self
            .scene
            .scroll_inner_rect
            .map_or(Vec2::ZERO, |rect| rect.size());
        let content_center = (world_rect.min.to_vec2() + center) * zoom;
        // X must be mapped from CONTENT space into SCROLL-OFFSET space, exactly like
        // `scroll_offset_for_zoom_anchor` does: the content row is centered inside the strip, so a
        // content-space abscissa is `viewport_content_inset_x` short of the matching scroll
        // offset. Without the inset the view lands that far to the left (and usually clamps to the
        // left edge outright). Clamping to the real scrollable range keeps the request inside what
        // the `ScrollArea` can honour, so the offset published to the other tabs is the applied one.
        let max_scroll_x = self.max_scroll_offset_x_for_viewport(viewport.x);
        let offset_x = (content_center.x + self.viewport_content_inset_x(viewport.x)
            - viewport.x * 0.5)
            .clamp(0.0, max_scroll_x);
        let offset = egui::vec2(offset_x, (content_center.y - viewport.y * 0.5).max(0.0));
        self.scene.scroll_offset = offset;
        self.scene.pending_scroll_offset = Some(PendingScrollOffset::Absolute(offset));
        self.scene.pending_zoom_anchor = None;
        self.latch_horizontal_centering();
        true
    }

    pub fn zoom(&self) -> f32 {
        self.state.zoom
    }

    pub fn page_index_at_scene_pos(&self, scene_pos: Pos2) -> Option<usize> {
        self.scene
            .page_rects
            .iter()
            .position(|rect| rect.contains(scene_pos))
    }

    pub fn bubble_original_text(&self, bubble_id: i64) -> Option<String> {
        self.bubble_runtime
            .runtime_bubbles
            .get(&bubble_id)
            .map(|bubble| bubble.original_text.clone())
    }

    pub fn page_contains_scene_pos(&self, page_idx: usize, scene_pos: Pos2) -> bool {
        self.scene
            .page_rects
            .get(page_idx)
            .is_some_and(|rect| rect.contains(scene_pos))
    }

    pub fn visible_scene_rect(&self) -> Option<Rect> {
        self.scene.visible_scene_rect
    }

    pub fn overlay_image(&self, page_idx: usize) -> Option<&egui::ColorImage> {
        self.overlay_runtime.overlay_image(page_idx)
    }

    pub fn clear_overlay_index(&mut self, page_idx: usize) {
        let Some(size_px) = self.page_source_size_from_scene(page_idx) else {
            return;
        };
        self.overlay_runtime.clear_overlay_index(page_idx, size_px);
    }

    pub fn scene_point_to_overlay_xy(
        &self,
        page_idx: usize,
        scene_pt: Pos2,
    ) -> Option<(usize, usize)> {
        let page_rect = self.page_scene_rect(page_idx)?;
        self.overlay_runtime
            .scene_point_to_overlay_xy(page_idx, scene_pt, page_rect)
    }

    pub fn scene_rect_to_overlay_rect(
        &self,
        page_idx: usize,
        scene_rect: Rect,
    ) -> Option<OverlayRectPx> {
        let page_rect = self.page_scene_rect(page_idx)?;
        self.overlay_runtime
            .scene_rect_to_overlay_rect(page_idx, scene_rect, page_rect)
    }

    pub fn replace_overlay_region(
        &mut self,
        page_idx: usize,
        scene_rect: Rect,
        chunk: &egui::ColorImage,
    ) -> bool {
        self.replace_overlay_region_impl(page_idx, scene_rect, chunk, true)
    }

    pub fn replace_overlay_region_px(
        &mut self,
        page_idx: usize,
        target: OverlayRectPx,
        chunk: &egui::ColorImage,
    ) -> bool {
        let Some(size_px) = self
            .overlay_size(page_idx)
            .or_else(|| self.page_source_size_from_scene(page_idx))
        else {
            return false;
        };
        self.overlay_runtime
            .replace_overlay_region_px(page_idx, size_px, target, chunk, true)
    }

    pub fn replace_overlay_region_local(
        &mut self,
        page_idx: usize,
        scene_rect: Rect,
        chunk: &egui::ColorImage,
    ) -> bool {
        self.replace_overlay_region_impl(page_idx, scene_rect, chunk, false)
    }

    fn replace_overlay_region_impl(
        &mut self,
        page_idx: usize,
        scene_rect: Rect,
        chunk: &egui::ColorImage,
        sync_model: bool,
    ) -> bool {
        let Some(size_px) = self.page_source_size_from_scene(page_idx) else {
            return false;
        };
        let Some(page_rect) = self.page_scene_rect(page_idx) else {
            return false;
        };
        self.overlay_runtime
            .replace_overlay_region(page_idx, size_px, scene_rect, page_rect, chunk, sync_model)
    }

    pub fn commit_overlay_page_to_model(&mut self, page_idx: usize) -> bool {
        self.overlay_runtime.commit_overlay_page_to_model(page_idx)
    }

    /// Rebuilds `scene.page_aside_presence`: per page, whether its left/right side holds at least
    /// one aside bubble that this canvas will actually draw.
    ///
    /// Read by `scene::canvas_row_width_for_page`, which widens the page row by one aside gutter
    /// per marked side. It therefore MUST apply the same per-bubble visibility gate as
    /// `page_bubbles_bucketed` (`is_runtime_bubble_hidden`): a hidden hint that still marked its
    /// side would reserve an empty gutter and make the page layout differ from a project without
    /// hints — the bubble betraying itself without being drawn.
    ///
    /// Cleared and left empty when bubbles are hidden globally (`state.show_bubbles == false`).
    fn refresh_page_aside_presence(&mut self) {
        self.scene.page_aside_presence.clear();
        if !self.state.show_bubbles {
            return;
        }
        for bubble in self.bubble_runtime.runtime_bubbles.values() {
            if self.is_runtime_bubble_hidden(bubble)
                || self.displayed_bubble_type_for_runtime(bubble) != BubbleType::Aside
            {
                continue;
            }
            let presence = self
                .scene
                .page_aside_presence
                .entry(bubble.img_idx)
                .or_insert([false, false]);
            match bubble.side {
                ms_project::Side::Left => presence[0] = true,
                ms_project::Side::Right => presence[1] = true,
            }
        }
    }

    pub fn draw(&mut self, params: CanvasDrawParams<'_>) {
        let CanvasDrawParams {
            ctx,
            ui,
            project,
            page_infos,
            texture_cache,
            status,
            source_upload_budget,
            hooks,
            panel_dock,
            input,
            input_registry,
        } = params;
        // Held for the whole draw: the scene and bubble passes resolve their gestures from it.
        self.input_frame = Some(input.clone());
        self.bubble_index.reset();
        self.labels.refresh(input_registry);
        self.poll_overlay_prepare_results();
        self.sync_overlays_from_model();
        self.sync_runtime_from_model_or_project(project);
        self.bubble_runtime.focused_bubbles.clear();
        self.bubble_runtime.focused_text_input = None;
        // Per-frame registry: rebuilt by `note_focused_bubble_text_input` during the scene pass.
        self.bubble_runtime.bubble_text_edit_ids.clear();
        self.scene.on_top_hit_rects.clear();
        // Rebuilt by the aside pass below, next to each card's hit response (touch holes).
        self.scene.aside_card_hit_rects.clear();
        // Rebuilt next to each small handle's `ui.interact` during the scene pass (touch holes).
        self.scene.handle_hit_rects.clear();
        self.refresh_page_aside_presence();
        let canvas_rect = ui.max_rect();
        let (suppress_wheel_scroll, zoom_drag_active) =
            self.apply_input_frame(ctx, project, &mut *hooks, canvas_rect);
        self.draw_capture_area(ctx, canvas_rect);
        // Deferred focus, pass 1: an already-laid-out canvas still holds last frame's world rects
        // here, so a between-frames `focus_page` (tab switch, PS-editor return) resolves into
        // `pending_scroll_offset` before the scene pass below consumes it — a same-frame apply.
        self.try_apply_pending_focus(page_infos);
        self.scene.page_rects.clear();
        self.scene.page_world_rects.clear();
        self.scene.page_aside_widths.clear();
        self.scene.visible_scene_rect = None;
        // Cleared here and re-set by `draw_canvas_bottom_hint` (stays `None` when the tab supplies
        // no hint); published as a view-surface hole at the end of this draw.
        self.scene.canvas_bottom_hint_rect = None;
        // Same lifecycle as the bottom hint: re-set by `draw_hangul_keyboard_panel` while the
        // panel is open.
        self.scene.canvas_hangul_keyboard_rect = None;
        self.overlay_runtime
            .overlay_textures
            .retain(|idx, _| self.overlay_runtime.overlay_images.contains_key(idx));
        self.overlay_runtime
            .overlay_texture_last_used_frame
            .retain(|idx, _| self.overlay_runtime.overlay_images.contains_key(idx));
        self.overlay_runtime
            .overlay_dirty_tiles
            .retain(|idx, _| self.overlay_runtime.overlay_images.contains_key(idx));
        self.overlay_runtime
            .overlay_last_upload_s
            .retain(|idx, _| self.overlay_runtime.overlay_images.contains_key(idx));
        self.overlay_runtime
            .overlay_prepare_inflight
            .retain(|idx, _| self.overlay_runtime.overlay_images.contains_key(idx));
        self.overlay_runtime
            .overlay_prepared_pages
            .retain(|idx, _| self.overlay_runtime.overlay_images.contains_key(idx));
        self.overlay_runtime
            .overlay_prepare_superseded
            .retain(|idx, _| self.overlay_runtime.overlay_images.contains_key(idx));
        if !self.editable {
            self.bubble_runtime.canvas_context_menu_target = None;
        }
        let frame = self.begin_canvas_frame(canvas_rect, suppress_wheel_scroll, zoom_drag_active);
        let mut overlay_budget = OverlayUploadBudget {
            tile_budget: OVERLAY_UPLOAD_TILE_BUDGET_PER_FRAME,
            bytes_budget: OVERLAY_UPLOAD_BYTES_BUDGET_PER_FRAME,
        };
        self.overlay_runtime.begin_draw_tracking();
        let scroll_output = self.draw_canvas_scene(scene::CanvasSceneDrawParams {
            ctx,
            ui,
            project,
            page_infos,
            texture_cache,
            hooks,
            frame,
            overlay_budget: &mut overlay_budget,
            source_upload_budget,
        });
        self.scene.scroll_offset = egui::vec2(
            scroll_output.state.offset.x.max(0.0),
            scroll_output.state.offset.y.max(0.0),
        );
        self.scene.scroll_inner_rect = Some(scroll_output.inner_rect);
        self.scene.scroll_content_size = scroll_output.content_size;
        self.cache_scrollbar_rects(ctx, scroll_output.inner_rect, scroll_output.content_size);
        self.scene.pending_zoom_anchor = None;
        self.draw_touch_long_press_feedback(ui);
        // Deferred focus, pass 2: a canvas drawn for the first time (or whose page metadata only
        // just loaded) gained its world rects in the scene pass above. The resolved offset lands
        // in `pending_scroll_offset` for the next frame, so request that frame explicitly. This
        // also overrides the `scroll_offset` read-back so `viewport_snapshot()` already reports
        // the focus target. An unresolvable request (page metadata still loading) stays pending
        // without repaint-spinning: the metadata arrival triggers the next repaint.
        if self.try_apply_pending_focus(page_infos) {
            ctx.request_repaint();
        }
        // Pointer-up fallback for positional drags whose widget never delivered `drag_stopped()`
        // (e.g. the dragged page scrolled fully off-screen mid-drag, so its widget stopped being
        // rendered). This runs AFTER the scene draw pass, so a normally-finishing gesture has
        // already run its `finish_*` / `drag_stopped` path and cleared its state; only a lingering
        // gesture is committed here. See `commit_lingering_drag_gestures_on_pointer_up`.
        let pointer_up = !ctx.input(|i| i.pointer.primary_down());
        if pointer_up {
            self.commit_lingering_drag_gestures_on_pointer_up();
        }
        // Drawn after the scene pass (the canvas owns this panel, so no hook is involved) and
        // before `flush_bubble_upserts_to_model` below, so an insert made this frame reaches the
        // shared model in the same frame, exactly like the clipboard path.
        self.draw_hangul_keyboard_panel(ctx, canvas_rect);

        self.capture_clipboard_events(project, ctx);
        self.apply_pending_actions(ctx, project, hooks);
        let now_s = ctx.input(|i| i.time);
        self.promote_debounced_text_upserts(now_s);
        self.apply_deferred_remote_updates();
        self.flush_bubble_upserts_to_model(project);
        self.draw_canvas_viewport_ui(ctx, project, status, frame, hooks, panel_dock);
        // Last: the surfaces need this frame's viewport, hit rects, scrollbars and bottom hint.
        self.publish_touch_surface(ctx);
        self.publish_view_surface(ctx, canvas_rect);
        self.publish_canvas_settings(project);
        // Only overlay work of pages drawn this frame can progress on the next frame; pending work
        // of off-screen or hidden pages must not keep the GUI repainting.
        if self.has_pending_overlay_work() {
            ctx.request_repaint();
        }
        self.input_frame = None;
        self.bubble_index.reset();
    }

    /// Draws the floating Hangul jamo keyboard and applies its insert into the sticky target.
    ///
    /// Owned by the canvas (the first and only consumer), drawn after the scene pass as an
    /// `egui::Window` with a LITERAL id — the localized title must never reach the id, or the
    /// window would lose its position on a language switch. Closing is owned here through
    /// `Window::open`; the widget itself has no close button.
    ///
    /// The panel is UNBOUND from any field: it inserts into `hangul_target`, the last bubble text
    /// field that held focus, resolved fresh every frame. A target is VALID only if its field was
    /// DRAWN this frame (present in `bubble_text_edit_ids`) — mere existence is not enough, or an
    /// insert would splice off-screen into a field the user cannot see. A truly-gone target (bubble
    /// or field no longer exists) is evicted; a target that was only not drawn this frame stays
    /// sticky and can become valid again when the field scrolls back. When there is no valid target,
    /// a red warning line is drawn above the keyboard and any insert is DROPPED — the panel stays
    /// open, because losing a target is not a reason to close (that is the whole point of
    /// unbinding). On a successful Compose insert the consumer clears the widget latches here (the
    /// widget no longer self-clears), so a dropped insert keeps the composition. The only close paths
    /// are the user closing the window and a project switch (`close_hangul_session_on_project_change`).
    ///
    /// The widget state is taken out of the runtime for the duration so it can be borrowed mutably
    /// while `self` stays free for the text mutation, then put back (the panel stays open in every
    /// non-user-close path). Publishes the window rect into `scene.canvas_hangul_keyboard_rect`, a
    /// hole of the view surface.
    fn draw_hangul_keyboard_panel(&mut self, ctx: &egui::Context, canvas_rect: Rect) {
        let Some(mut state) = self.bubble_runtime.hangul_keyboard.take() else {
            return;
        };
        // Evict a TRULY-gone target (its bubble/field no longer exists at all): that is permanent,
        // so the sticky pointer is dropped. A target that merely was not DRAWN this frame is kept
        // sticky — the field may scroll back into view and become valid again.
        if let Some(target) = self.bubble_runtime.hangul_target
            && self
                .runtime_bubble_field_text(target.bid, target.field)
                .is_none()
        {
            self.bubble_runtime.hangul_target = None;
        }
        // A target is USABLE this frame only if its field was DRAWN this frame, which the per-frame
        // `bubble_text_edit_ids` registry records (rebuilt during the scene pass, before this panel
        // draws). Existence alone is not enough: an on-top ORIGINAL field after deselect, or any
        // bubble scrolled off-screen, still has runtime text but no live widget, so an insert would
        // splice off-screen at a stale caret whose focus restore no-ops. Registry-presence is the
        // primary gate; the registry also holds the field's CURRENT id, so use it as the single
        // source of truth for `text_edit_id` (it cannot drift from the live widget).
        let valid_target = self.bubble_runtime.hangul_target.and_then(|target| {
            self.bubble_runtime
                .bubble_text_edit_ids
                .get(&(target.bid, target.field))
                .map(|&text_edit_id| HangulInsertTarget {
                    text_edit_id,
                    ..target
                })
        });
        let has_target = valid_target.is_some();
        let default_pos = egui::pos2(
            canvas_rect.left() + HANGUL_KEYBOARD_MARGIN_PX,
            (canvas_rect.bottom() - HANGUL_KEYBOARD_DEFAULT_HEIGHT_PX)
                .max(canvas_rect.top() + HANGUL_KEYBOARD_MARGIN_PX),
        );
        let mut keep_open = true;
        let mut outcome: Option<HangulKeyboardOutcome> = None;
        let window_response = egui::Window::new(t!("canvas.hangul_keyboard.window_title"))
            .id(egui::Id::new("canvas_hangul_keyboard"))
            .default_pos(default_pos)
            .resizable(false)
            .collapsible(true)
            .open(&mut keep_open)
            .show(ctx, |ui| {
                // No caret to insert into: warn (in the repo's error-label red) before the keyboard
                // so the user knows why pressing Insert does nothing.
                if !has_target {
                    ui.colored_label(
                        ms_theme::status::ERROR,
                        t!("canvas.hangul_keyboard.no_target_warning"),
                    );
                    ui.separator();
                }
                outcome = Some(show_hangul_keyboard(ui, &mut state));
            });
        if !keep_open {
            // The user closed the window; dropping `state` here is the close. The rect is
            // deliberately NOT published on this path: it becomes a hole of the view surface the
            // router reads next frame, so a rect for a panel that is already gone would swallow
            // one frame of Ctrl+wheel zoom over the area the panel used to occupy.
            return;
        }
        if let Some(window_response) = window_response {
            self.scene.canvas_hangul_keyboard_rect = Some(window_response.response.rect);
        }
        if let Some(insert) = outcome
            .as_ref()
            .and_then(|outcome| outcome.insert.as_deref())
            .filter(|insert| !insert.is_empty())
        {
            // With no valid target the insert is DROPPED (the red warning already explained why)
            // and nothing is mutated; the panel stays open in both cases.
            if let Some(target) = valid_target {
                let replace_previous = outcome
                    .as_ref()
                    .is_some_and(|outcome| outcome.replace_previous);
                let now_s = ctx.input(|i| i.time);
                if self.apply_hangul_keyboard_insert(ctx, target, insert, replace_previous, now_s) {
                    // The text was applied, so it is now safe to reset the composition — the widget
                    // no longer self-clears, so a dropped insert keeps it. Only Compose mode clears:
                    // in Direct mode the latches are the user's surviving compose state and must NOT
                    // be wiped by a jamo insert.
                    if state.mode() == HangulKeyboardMode::Compose {
                        state.clear();
                    }
                } else {
                    // The failure is already logged with its cause; drop the now-stale target but
                    // keep the panel open (a new focus can re-target it).
                    self.bubble_runtime.hangul_target = None;
                }
            }
        }
        self.bubble_runtime.hangul_keyboard = Some(state);
    }

    /// Commits and clears any positional drag/resize gesture whose state is still set after the
    /// scene draw pass while the primary pointer button is up.
    ///
    /// DATA-LOSS GUARD: positional drags debounce their model write until release; the runtime
    /// bubble follows the pointer each frame but the model is committed only when the widget's
    /// gesture-end path runs (`finish_aside_drag` / `finish_on_top_drag`, or the rect/area handle
    /// `drag_stopped` paths). If the dragged widget stops being rendered mid-drag (its page scrolls
    /// fully off-screen), egui never delivers `drag_stopped()`, so that path never runs: the dragged
    /// id is never re-queued into `pending_upsert`, the final position is lost on reload, and the
    /// drag-state lingers forever. This is the single source of truth for that commit run, called
    /// from the per-frame `draw` only when the pointer is up.
    ///
    /// DOUBLE-COMMIT GUARD: each `finish_*` handler clears its own drag-state, and the rect/area
    /// handle paths clear `active_*_handle` on `drag_stopped`. Because this fallback runs after the
    /// draw pass, a normally-finishing gesture has already cleared its state, so the matching branch
    /// here is skipped and the gesture commits exactly once. Only a *lingering* gesture (state still
    /// set) is committed here.
    pub(crate) fn commit_lingering_drag_gestures_on_pointer_up(&mut self) {
        // Aside drag: reuse the widget's gesture-end handler so the commit logic stays identical.
        if let Some(bid) = self.bubble_runtime.aside_drag_state.map(|state| state.bid) {
            bubble_aside_ui::finish_aside_drag(self, bid);
        }
        // On-top drag: same single-source-of-truth handler as the widget path.
        if let Some(bid) = self.bubble_runtime.on_top_drag_state.map(|state| state.bid) {
            bubble_on_top_ui::finish_on_top_drag(self, bid);
        }
        // Rect resize handle: mirror the `drag_stopped` path (queue the upsert, clear the handle).
        // The resize itself already wrote the final geometry into the runtime bubble and queued the
        // id during the drag, but the handle state would otherwise linger and the release-time
        // commit could be skipped while the gesture is still considered active.
        if let Some((bid, _)) = self.bubble_runtime.active_rect_handle {
            self.bubble_runtime.pending_upsert.insert(bid);
            self.bubble_runtime.active_rect_handle = None;
        }
        // Image text-area resize handle: same mirror of its `drag_stopped` path.
        if let Some((bid, _, _)) = self.bubble_runtime.active_area_handle {
            self.bubble_runtime.pending_upsert.insert(bid);
            self.bubble_runtime.active_area_handle = None;
        }
    }

    /// Renders the right-click context menu for a bubble and returns the deferred outcome.
    ///
    /// `ui` is the menu's own `Ui` (from `Response::context_menu`); `ctx` carries the bubble
    /// identity and live text buffers. Borrow-free actions (clipboard copies, spellcheck toggles,
    /// exclusion-word queuing) run inline; every state-mutating action is returned via
    /// `BubbleMenuOutcome::command` so the caller can apply it after the menu closure releases its
    /// borrows. `interacted` is set for any menu interaction, mirroring the old out-flag.
    fn show_bubble_context_menu(
        &mut self,
        ui: &mut egui::Ui,
        ctx: BubbleMenuContext<'_>,
    ) -> BubbleMenuOutcome {
        let BubbleMenuContext {
            project,
            bubble_id: bid,
            bubble_type,
            original_text,
            translated_text,
            field,
        } = ctx;
        let mut outcome = BubbleMenuOutcome::default();
        if ui.button(t!("canvas.bubble_menu.copy_bubble")).clicked() {
            outcome.command = Some(BubbleMenuCommand::CopyWhole);
            outcome.interacted = true;
            ui.close();
        }
        if ui
            .add_enabled(self.editable, egui::Button::new(t!("canvas.bubble_menu.duplicate_bubble")))
            .clicked()
        {
            outcome.command = Some(BubbleMenuCommand::Duplicate);
            outcome.interacted = true;
            ui.close();
        }
        if ui
            .add_enabled(
                self.editable && self.bubble_runtime.copied_bubble_data.is_some(),
                egui::Button::new(t!("canvas.bubble_menu.paste_bubble")),
            )
            .clicked()
        {
            outcome.command = Some(BubbleMenuCommand::PasteWhole);
            outcome.interacted = true;
            ui.close();
        }
        ui.separator();
        if ui.button(t!("canvas.bubble_menu.copy_original")).clicked() {
            ui.ctx().copy_text(original_text.to_owned());
            outcome.interacted = true;
            ui.close();
        }
        if ui.button(t!("canvas.bubble_menu.copy_translation")).clicked() {
            ui.ctx().copy_text(translated_text.to_owned());
            outcome.interacted = true;
            ui.close();
        }
        ui.separator();
        if ui
            .add_enabled(
                self.editable && bubble_type != BubbleType::Default,
                egui::Button::new(t!("canvas.bubble_menu.make_default")),
            )
            .clicked()
        {
            outcome.command = Some(BubbleMenuCommand::SwitchType(BubbleType::Default));
            outcome.interacted = true;
            ui.close();
        }
        if ui
            .add_enabled(
                self.editable && bubble_type != BubbleType::Aside,
                egui::Button::new(t!("canvas.bubble_menu.make_aside")),
            )
            .clicked()
        {
            outcome.command = Some(BubbleMenuCommand::SwitchType(BubbleType::Aside));
            outcome.interacted = true;
            ui.close();
        }
        if ui
            .add_enabled(
                self.editable && bubble_type != BubbleType::OnTop,
                egui::Button::new(t!("canvas.bubble_menu.make_on_top")),
            )
            .clicked()
        {
            outcome.command = Some(BubbleMenuCommand::SwitchType(BubbleType::OnTop));
            outcome.interacted = true;
            ui.close();
        }
        ui.separator();
        if ui
            .add_enabled(self.editable, egui::Button::new(t!("canvas.bubble_menu.paste_into_original")))
            .clicked()
        {
            outcome.command = Some(BubbleMenuCommand::PasteText(BubbleTextField::Original));
            outcome.interacted = true;
            ui.close();
        }
        if ui
            .add_enabled(self.editable, egui::Button::new(t!("canvas.bubble_menu.paste_into_translation")))
            .clicked()
        {
            outcome.command = Some(BubbleMenuCommand::PasteText(BubbleTextField::Translation));
            outcome.interacted = true;
            ui.close();
        }
        // Per-field item: meaningless on the bubble-body menu, which carries no target field and
        // therefore no caret to insert at.
        if let Some(field) = field {
            ui.separator();
            if ui
                .add_enabled(
                    self.editable,
                    egui::Button::new(t!("canvas.bubble_menu.open_hangul_keyboard")),
                )
                .clicked()
            {
                outcome.command = Some(BubbleMenuCommand::OpenHangulKeyboard(field));
                outcome.interacted = true;
                ui.close();
            }
        }
        self.show_bubble_merge_section(ui, bid, &mut outcome);
        if self.editable {
            ui.separator();
            let mut original_spellcheck_enabled =
                !self.bubble_spellcheck_disabled(project, bid, BubbleTextField::Original);
            if ui
                .checkbox(
                    &mut original_spellcheck_enabled,
                    t!("canvas.bubble_menu.spellcheck_original"),
                )
                .changed()
            {
                let disabled = !original_spellcheck_enabled;
                if self.set_bubble_spellcheck_disabled(
                    project,
                    bid,
                    BubbleTextField::Original,
                    disabled,
                ) {
                    outcome.interacted = true;
                }
            }
            let mut translation_spellcheck_enabled =
                !self.bubble_spellcheck_disabled(project, bid, BubbleTextField::Translation);
            if ui
                .checkbox(
                    &mut translation_spellcheck_enabled,
                    t!("canvas.bubble_menu.spellcheck_translation"),
                )
                .changed()
            {
                let disabled = !translation_spellcheck_enabled;
                if self.set_bubble_spellcheck_disabled(
                    project,
                    bid,
                    BubbleTextField::Translation,
                    disabled,
                ) {
                    outcome.interacted = true;
                }
            }
        }
        if let Some(word) = self
            .bubble_runtime
            .bubble_context_menu_misspelled_word
            .as_deref()
        {
            ui.separator();
            ui.label(tf!("canvas.bubble_menu.spellcheck_word", word = word));
            if ui.button(t!("canvas.bubble_menu.add_shared_exclusion")).clicked() {
                queue_word_to_global_exceptions(word);
                outcome.interacted = true;
                ui.close();
            }
            if ui.button(t!("canvas.bubble_menu.add_project_exclusion")).clicked() {
                queue_word_to_project_exceptions(word);
                outcome.interacted = true;
                ui.close();
            }
        }
        outcome
    }

    /// Applies a deferred `BubbleMenuCommand` after its menu closure has released its borrows.
    ///
    /// `log_module` is the caller's module tag used in failure warnings so log lines stay
    /// attributable to the originating UI layer. No-op when `command` is `None`.
    fn apply_bubble_menu_command(
        &mut self,
        project: &ProjectData,
        ctx: &egui::Context,
        bid: i64,
        command: Option<BubbleMenuCommand>,
        log_module: &str,
    ) {
        let Some(command) = command else {
            return;
        };
        match command {
            BubbleMenuCommand::PasteText(field) => {
                self.request_paste_from_clipboard(ctx, bid, field);
            }
            BubbleMenuCommand::CopyWhole => {
                if !self.copy_whole_bubble_to_internal_buffer(project, bid) {
                    runtime_log::log_warn(format!(
                        "[{log_module}] failed to copy bubble payload; bubble_id={bid}"
                    ));
                }
            }
            BubbleMenuCommand::Duplicate => {
                if !self.duplicate_bubble_below(project, bid, ctx.input(|i| i.time)) {
                    runtime_log::log_warn(format!(
                        "[{log_module}] failed to duplicate bubble; bubble_id={bid}"
                    ));
                }
            }
            BubbleMenuCommand::PasteWhole => {
                if !self.paste_copied_whole_bubble_into_bid(project, bid, ctx.input(|i| i.time)) {
                    runtime_log::log_warn(format!(
                        "[{log_module}] failed to paste copied bubble payload; bubble_id={bid}"
                    ));
                }
            }
            BubbleMenuCommand::SwitchType(next_type) => {
                if !self.set_bubble_type_for_bid(bid, next_type) {
                    runtime_log::log_warn(format!(
                        "[{log_module}] failed to switch bubble type; bubble_id={bid}; next_type={}",
                        next_type.as_str()
                    ));
                }
            }
            BubbleMenuCommand::OpenHangulKeyboard(field) => {
                self.open_hangul_keyboard_session(ctx, bid, field);
            }
            BubbleMenuCommand::MergeWith { neighbour, direction } => {
                self.request_bubble_merge(bid, neighbour, direction);
            }
        }
    }

    /// Applies this frame's input (`self.input_frame`, set by `draw`) to the canvas, before the
    /// scene pass: the bubble history commands, the shared `view.*` zoom commands / axis / drag,
    /// and the finger navigation. Returns `(suppress_wheel_scroll, zoom_drag_active)` for the
    /// scene's `ScrollArea` and widget senses.
    ///
    /// Nothing here reads a key, a modifier or the wheel: the router decided all of it.
    /// - `canvas.bubble.undo` / `redo` / `duplicate` act only on an editable canvas (the router
    ///   fires them only while the tab publishes `input::EDITABLE`).
    /// - `view.zoom_in` / `zoom_out` / `zoom_reset` act when their focus is this view (the pointer
    ///   on it, else this primary view's centre), anchored at the focus point; the `view.zoom`
    ///   axis acts when the pointer is on this view, per sample source (`input::zoom_axis_factor`).
    /// - `view.zoom_drag` is the router's claim on this view (`input::ZoomDrag`): horizontal
    ///   pointer movement zooms about the pointer until the button or the zoom modifier is released.
    /// - While another claim runs on this view (a tool stroke, a rectangle selection, a press
    ///   action: they work in screen positions) the view is LOCKED: no zoom by keys, axis or pinch
    ///   and no wheel scrolling, so the page never moves under the running gesture.
    /// - Wheel scrolling is also suppressed while the zoom modifier is held over this view or a
    ///   zoom drag runs (the zoom modifier's wheel belongs to the zoom axis).
    fn apply_input_frame(&mut self, ctx: &egui::Context, project: &ProjectData, hooks: &mut dyn CanvasHooks, canvas_rect: Rect) -> (bool, bool) {
        let view_id = self.view_id();
        let Some(frame) = self.input_frame.as_ref() else {
            self.scene.zoom_drag = input::ZoomDrag::default();
            self.scene.view_locked_by_claim = false;
            self.take_touch_output_for_frame(ctx, canvas_rect);
            return (false, false);
        };
        let undo = frame.fired(input::BUBBLE_UNDO).is_some();
        let redo = frame.fired(input::BUBBLE_REDO).is_some();
        let duplicate = frame.fired(input::BUBBLE_DUPLICATE).is_some();
        // At most one press fires per event, but several presses may land in one frame: keep the
        // firing order (zoom in then out is a no-op, as typed).
        let zoom_commands: Vec<(ActionId, Pos2)> = [view::ZOOM_IN, view::ZOOM_OUT, view::ZOOM_RESET]
            .into_iter()
            .filter_map(|id| frame.fired(id).and_then(|fired| fired.focus).filter(|focus| focus.view == view_id).map(|focus| (id, focus.pos)))
            .collect();
        let zoom_axis: Vec<(f32, Pos2)> =
            frame.axis_samples_for_view(view::ZOOM, view_id).filter_map(|sample| sample.focus.map(|focus| (input::zoom_axis_factor(sample), focus.pos))).collect();
        let claim = frame.claimed(view_id).cloned();
        let view_locked = claim_locks_view(claim.as_ref());
        let zoom_modifier_on_view = frame.mode_active(view::ZOOM_MODIFIER) && frame.view_under_pointer() == Some(view_id);
        self.scene.view_locked_by_claim = view_locked;

        if self.editable && (undo || redo) {
            // Redo first, as the old consume order did; one press fires only one of them.
            let now_s = ctx.input(|i| i.time);
            let step = if redo { BubbleHistoryStep::Redo } else { BubbleHistoryStep::Undo };
            if self.run_bubble_history_step(project, hooks, step, now_s) {
                ctx.request_repaint();
            }
        }
        let has_selected_bubble = self.bubble_runtime.selected_bubble.is_some_and(|bid| self.bubble_runtime.runtime_bubbles.contains_key(&bid));
        if duplicate && self.editable && has_selected_bubble {
            self.duplicate_focused_bubble_shortcut(project, ctx.input(|i| i.time));
        }

        if !view_locked {
            for (id, anchor) in zoom_commands {
                if id == view::ZOOM_RESET {
                    self.apply_zoom_value(1.0, Some(anchor), Some(canvas_rect));
                } else {
                    let factor = if id == view::ZOOM_IN { input::wheel_zoom_factor(1) } else { input::wheel_zoom_factor(-1) };
                    self.apply_zoom_with_anchor(factor, Some(anchor), canvas_rect);
                }
            }
            for (factor, anchor) in zoom_axis {
                if (factor - 1.0).abs() > f32::EPSILON {
                    self.apply_zoom_with_anchor(factor, Some(anchor), canvas_rect);
                }
            }
        }

        let dx = self.scene.zoom_drag.step(claim.as_ref());
        if let Some(claim) = claim.as_ref().filter(|_| self.scene.zoom_drag.active()) {
            if dx.abs() > f32::EPSILON {
                self.apply_zoom_with_anchor(input::zoom_drag_factor(dx), Some(claim.current), canvas_rect);
            }
            ctx.request_repaint();
        }
        // Finger pan / pinch, after the zoom paths: a zoom anchor they recorded this frame wins
        // (see `apply_touch_navigation`). Taken every frame, even while nothing touches, because
        // the take also schedules the router's long-press repaint.
        self.take_touch_output_for_frame(ctx, canvas_rect);
        let zoom_drag_active = self.scene.zoom_drag.active();
        let suppress_wheel_scroll = zoom_modifier_on_view || zoom_drag_active || view_locked;
        (suppress_wheel_scroll, zoom_drag_active)
    }

    /// Raises the canvas' full-surface capture `Area` while a canvas-wide gesture is armed on this
    /// view (`InputFrame::canvas_wide_armed`: the pointer is on the view and a press would be
    /// claimed, or a claimed mouse gesture still runs) and `view.pan` is not held.
    ///
    /// The area takes egui's press, so no bubble, field or row under it reacts to the press the
    /// router claims (P2). While `view.pan` is held it stays down, so a Space+drag press reaches
    /// the `ScrollArea` and pans (a tool's own stroke ignores claims while the pan mode is held).
    /// It lives on `Order::Background`: above the central panel's root layer (a layer with no
    /// area state sorts below every area of its order), below dock panels, popups and windows, so
    /// those keep their clicks; and tab code that treats a non-background layer under the pointer
    /// as "occluded" still sees bare canvas. The layer is published as the surface's
    /// `capture_layer` and as a touch capture layer, so it occludes neither the router's view
    /// lookup nor a finger. It DOES hide the pointer from egui's `ScrollArea` hover test (raised
    /// this frame or the previous one), which would drop the wheel; the scene pass compensates
    /// with `scene::forward_wheel_hidden_by_capture_layer`. The scrollbars are view-surface holes,
    /// so the area is not armed over them and they stay draggable.
    fn draw_capture_area(&self, ctx: &egui::Context, canvas_rect: Rect) {
        let raise = self.input_frame.as_ref().is_some_and(|frame| frame.canvas_wide_armed(self.view_id()) && !frame.mode_active(view::PAN));
        if !raise || !canvas_rect.is_positive() {
            return;
        }
        let layer = input::capture_layer_for(self.scroll_area_id_salt);
        ms_input::touch::publish_capture_layer(ctx, self.touch_owner_id(), layer);
        egui::Area::new(layer.id)
            .order(layer.order)
            .fixed_pos(canvas_rect.min)
            .constrain(false)
            .movable(false)
            .interactable(true)
            .show(ctx, |ui| {
                ui.set_min_size(canvas_rect.size());
                ui.interact(canvas_rect, layer.id.with("sense"), egui::Sense::click_and_drag());
            });
    }

    /// Publishes this frame's view surface for the router's next frame (`ms_input`): the canvas
    /// rect, with the bottom hint, the Hangul keyboard window and the scrollbars as holes (the
    /// pointer there is not "on the view", so no canvas-wide gesture arms or claims over them), the
    /// capture layer, and the touch owner. Called at the end of `draw`, once those rects are final.
    fn publish_view_surface(&self, ctx: &egui::Context, canvas_rect: Rect) {
        ms_input::publish_view_surface(
            ctx,
            ViewSurface {
                id: self.view_id(),
                rect: canvas_rect,
                holes: self.view_surface_holes(),
                capture_layer: Some(input::capture_layer_for(self.scroll_area_id_salt)),
                primary: true,
                touch_owner: Some(self.touch_owner_id()),
            },
        );
    }

    /// The holes of the published view surface: the bottom hint, the Hangul keyboard window and
    /// the scrollbars of this frame.
    fn view_surface_holes(&self) -> Vec<Rect> {
        self.scene
            .canvas_bottom_hint_rect
            .into_iter()
            .chain(self.scene.canvas_hangul_keyboard_rect)
            .chain(self.scene.scroll_vertical_bar_rect)
            .chain(self.scene.scroll_horizontal_bar_rect)
            .collect()
    }

    fn apply_zoom_with_anchor(
        &mut self,
        factor: f32,
        pointer_pos: Option<Pos2>,
        canvas_rect: Rect,
    ) -> bool {
        if factor <= 0.0 {
            return false;
        }
        self.apply_zoom_value(self.state.zoom * factor, pointer_pos, Some(canvas_rect))
    }

    fn apply_zoom_value(
        &mut self,
        zoom: f32,
        pointer_pos: Option<Pos2>,
        fallback_rect: Option<Rect>,
    ) -> bool {
        let old_zoom = self.state.zoom;
        let new_zoom = zoom.clamp(CANVAS_ZOOM_MIN, CANVAS_ZOOM_MAX);
        if (new_zoom - old_zoom).abs() <= f32::EPSILON {
            return false;
        }
        if let Some(fallback_rect) = fallback_rect.or(self.scene.scroll_inner_rect) {
            self.capture_pending_zoom_anchor(pointer_pos, fallback_rect);
        }
        self.state.zoom = new_zoom;
        true
    }

    fn is_bubble_locally_locked(&self, bid: i64) -> bool {
        self.bubble_runtime.focused_bubbles.contains(&bid)
            || self.bubble_runtime.pending_text_upsert.contains_key(&bid)
            || self
                .bubble_runtime
                .pending_bubble_paste
                .is_some_and(|pending| pending.bid == bid)
    }

    fn bubble_extra_from_model_or_project(
        &self,
        project: &ProjectData,
        bid: i64,
    ) -> Map<String, Value> {
        // Read only the requested bubble's `extra` from the model (O(1) by id, no full
        // snapshot clone); fall back to the loaded project when the model lacks this id.
        if let Some(model) = self.bubble_runtime.bubbles_model.as_ref().map(Arc::clone)
            && let Ok(locked) = model.lock()
            && let Some(extra) = locked.extra_of(bid).cloned()
        {
            return extra;
        }
        project
            .bubbles
            .iter()
            .find(|bubble| bubble.id == bid)
            .map(|bubble| bubble.extra.clone())
            .unwrap_or_default()
    }

    fn bubble_extra_without_rect_coords(
        &self,
        project: &ProjectData,
        bid: i64,
    ) -> Map<String, Value> {
        let mut extra = self.bubble_extra_from_model_or_project(project, bid);
        for key in ["rect_coords", "img_idx", "img_u", "img_v", "side"] {
            extra.remove(key);
        }
        extra
    }

    fn bubble_spellcheck_disabled(
        &self,
        project: &ProjectData,
        bid: i64,
        field: BubbleTextField,
    ) -> bool {
        self.bubble_extra_from_model_or_project(project, bid)
            .get(bubble_spellcheck_disabled_key(field))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    fn set_bubble_spellcheck_disabled(
        &mut self,
        project: &ProjectData,
        bid: i64,
        field: BubbleTextField,
        disabled: bool,
    ) -> bool {
        let Some(runtime) = self.bubble_runtime.runtime_bubbles.get(&bid).cloned() else {
            return false;
        };
        let mut extra = self.bubble_extra_without_rect_coords(project, bid);
        let key = bubble_spellcheck_disabled_key(field);
        let was_disabled = extra.get(key).and_then(Value::as_bool).unwrap_or(false);
        if was_disabled == disabled {
            return false;
        }
        if disabled {
            extra.insert(key.to_string(), Value::Bool(true));
        } else {
            extra.remove(key);
        }
        upsert_rect_coords_into_extra(&mut extra, runtime.rect_coords);

        let rec = Bubble {
            id: runtime.id,
            img_idx: runtime.img_idx,
            img_u: runtime.img_u,
            img_v: runtime.img_v,
            side: Some(side_to_string(runtime.side)),
            bubble_class: Some(runtime.bubble_class.as_str().to_string()),
            bubble_type: Some(runtime.bubble_type.as_str().to_string()),
            text: runtime.text,
            original_text: runtime.original_text,
            extra,
        };

        let Some(model) = self.bubble_runtime.bubbles_model.as_ref().map(Arc::clone) else {
            runtime_log::log_warn(format!(
                "[canvas] failed to persist spellcheck flag without BubblesModel; bubble_id={bid}"
            ));
            return false;
        };

        self.capture_bubble_history_before_mutation();
        let fingerprint = bubble_fingerprint(&rec);
        match model.lock() {
            Ok(mut locked) => match locked.create_or_replace(rec) {
                Ok(()) => {
                    self.bubble_runtime.synced_bubbles_revision = locked.revision();
                    self.bubble_runtime.note_model_write(bid, fingerprint);
                    true
                }
                Err(err) => {
                    runtime_log::log_error(format!(
                        "[canvas] failed to persist spellcheck flag; bubble_id={bid}; error={err:#}"
                    ));
                    false
                }
            },
            Err(_) => {
                runtime_log::log_warn(format!(
                    "[canvas] failed to lock BubblesModel while persisting spellcheck flag; bubble_id={bid}"
                ));
                false
            }
        }
    }

    fn editable_bubble_type_default(&self) -> BubbleType {
        self.state
            .hybrid_editable_bubble_type
            .resolved(BubbleType::OnTop)
    }

    fn readonly_bubble_display_type(&self) -> BubbleType {
        self.state
            .hybrid_readonly_bubble_type
            .resolved(BubbleType::Aside)
    }

    fn displayed_bubble_type_for_runtime(&self, bubble: &RuntimeBubble) -> BubbleType {
        // Neither image bubbles nor hint bubbles are display types: both always use the aside
        // layout path and must not resolve through the on-top display settings.
        if bubble.bubble_class == BubbleClass::Image || bubble.bubble_class == BubbleClass::Hint {
            return BubbleType::Aside;
        }
        let display_type = if self.editable {
            bubble
                .bubble_type
                .resolved(self.editable_bubble_type_default())
        } else {
            bubble
                .bubble_type
                .resolved(self.readonly_bubble_display_type())
        };
        if self.editable
            && display_type == BubbleType::OnTop
            && self.state.on_top_focus_mode == OnTopFocusMode::Aside
            && self.bubble_runtime.selected_bubble == Some(bubble.id)
        {
            BubbleType::Aside
        } else {
            display_type
        }
    }

    fn effective_bubble_type_for_record(&self, bubble: &Bubble) -> BubbleType {
        bubble
            .bubble_type
            .as_deref()
            .map(BubbleType::from_str)
            .unwrap_or(BubbleType::Default)
    }

    fn effective_bubble_class_for_record(&self, bubble: &Bubble) -> BubbleClass {
        bubble
            .bubble_class
            .as_deref()
            .map(BubbleClass::from_str)
            .unwrap_or(BubbleClass::Text)
    }

    fn set_bubble_type_for_bid(&mut self, bid: i64, bubble_type: BubbleType) -> bool {
        let Some(rt) = self.bubble_runtime.runtime_bubbles.get_mut(&bid) else {
            return false;
        };
        if rt.bubble_type == bubble_type {
            return false;
        }
        rt.bubble_type = bubble_type;
        rt.mounted = false;
        self.bubble_runtime.pending_upsert.insert(bid);
        true
    }

    /// Converts the runtime bubble `bid` to `bubble_class`, normalizing the class-owned state.
    ///
    /// Returns `false` when the bubble is unknown or already has that class (no mutation, no
    /// pending write). On a real change it queues a model upsert, so the class-owned parts of the
    /// record — including the removal of `extra["hint_show_outside_translation"]` when the bubble
    /// stops being a hint — are persisted by `flush_bubble_upserts_to_model`.
    ///
    /// Class-owned normalization:
    /// - `Image`/`Hint` pin `bubble_type` to [`BubbleType::Aside`] (neither is a display type), so
    ///   a previously chosen on-top/default type is dropped.
    /// - Entering `Hint` seeds `hint_show_outside` from `CanvasState::hint_show_outside_default`,
    ///   exactly like the `H` creation path (`promote_bubble_to_hint`), and folds the two text
    ///   fields into the hint's single canonical line (see below).
    /// - Leaving `Hint` clears the runtime `hint_show_outside` mirror; it is meaningless for the
    ///   other classes and the key is dropped from `extra` on the next flush.
    pub fn set_bubble_class_for_bid(&mut self, bid: i64, bubble_class: BubbleClass) -> bool {
        let hint_show_outside_default = self.state.hint_show_outside_default;
        let Some(rt) = self.bubble_runtime.runtime_bubbles.get_mut(&bid) else {
            return false;
        };
        if rt.bubble_class == bubble_class {
            return false;
        }
        rt.bubble_class = bubble_class;
        match bubble_class {
            BubbleClass::Text => {
                rt.hint_show_outside = false;
            }
            BubbleClass::Image => {
                rt.bubble_type = BubbleType::Aside;
                rt.hint_show_outside = false;
            }
            BubbleClass::Hint => {
                rt.bubble_type = BubbleType::Aside;
                rt.hint_show_outside = hint_show_outside_default;
                // A hint owns exactly ONE line and it lives in `text`. When `text` is blank the
                // ORIGINAL is moved into it, so converting a bubble that only carried an original
                // (e.g. an OCR'd, untranslated replica) does not silently produce an empty hint.
                // When `text` already holds something the original is deliberately LEFT IN PLACE
                // rather than destroyed: no hint code path reads or renders it, and converting the
                // bubble back to a text bubble restores it. Dropping user-typed text to satisfy
                // the "original stays empty" convention would be the worse trade.
                if rt.text.trim().is_empty() {
                    rt.text = std::mem::take(&mut rt.original_text);
                }
            }
        }
        rt.mounted = false;
        self.bubble_runtime.pending_upsert.insert(bid);
        true
    }

    pub fn selected_bubble_id(&self) -> Option<i64> {
        self.bubble_runtime.selected_bubble
    }

    /// Ensures the cached preview texture for `bubble` matches its current crop/source key.
    ///
    /// Idempotent: a no-op when the cached entry already matches the key, and skipped entirely
    /// while the image-area rect/area/anchor is being dragged so the crop refreshes once on
    /// release instead of re-decoding every frame. Must be called before reading
    /// `image_bubble_preview_height` so layout packing and the draw pass see the same `size_px`
    /// within one frame. The only heavy work (decode + GPU upload) runs solely on a key change.
    /// Returns the throttled `len:mtime` fingerprint of an external image-bubble file.
    ///
    /// Page-crop bubbles do not read an external file, so this returns an empty string for
    /// them without touching the filesystem. For external bubbles the file is stat-ed at most
    /// once per `IMAGE_BUBBLE_META_THROTTLE`; in between, the last fingerprint is reused so the
    /// per-frame preview-key check does no I/O. A file edit is still detected on the next
    /// refresh after the throttle window elapses.
    fn image_bubble_external_fingerprint(
        &mut self,
        project: &ProjectData,
        bubble: &Bubble,
    ) -> String {
        let source_type = bubble
            .extra
            .get("image_source_type")
            .and_then(Value::as_str)
            .unwrap_or("external");
        if source_type == "page_crop" {
            return String::new();
        }
        let now = Instant::now();
        if let Some((checked_at, fingerprint)) = self.image_bubble_meta_cache.get(&bubble.id)
            && now.duration_since(*checked_at) < IMAGE_BUBBLE_META_THROTTLE
        {
            return fingerprint.clone();
        }
        let path = bubble
            .extra
            .get("image_path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let resolved_path = resolve_image_bubble_path(project, path);
        let fingerprint = image_bubble_file_fingerprint(&resolved_path);
        self.image_bubble_meta_cache
            .insert(bubble.id, (now, fingerprint.clone()));
        fingerprint
    }

    pub(crate) fn ensure_image_bubble_preview_loaded(
        &mut self,
        ctx: &egui::Context,
        project: &ProjectData,
        bubble: &Bubble,
    ) {
        // Use the live runtime image-area rect as the crop so the preview tracks rect edits. The
        // reload is gated while the rect is being dragged/resized, so the crop refreshes once on
        // release (cheap) rather than re-decoding every frame during the drag.
        let crop_override = self.image_bubble_runtime_crop(bubble);
        let external_fingerprint = self.image_bubble_external_fingerprint(project, bubble);
        let key = image_bubble_preview_key(project, bubble, crop_override, &external_fingerprint);
        let manipulating = self.is_image_rect_manipulated(bubble.id);
        let needs_load = !manipulating
            && self
                .image_bubble_preview_cache
                .get(&bubble.id)
                .is_none_or(|entry| entry.key != key);
        if needs_load {
            let entry = load_image_bubble_preview(ctx, project, bubble, &key, crop_override);
            self.image_bubble_preview_cache.insert(bubble.id, entry);
        }
    }

    pub(crate) fn draw_image_bubble_preview(
        &mut self,
        ui: &mut egui::Ui,
        project: &ProjectData,
        bubble: &Bubble,
        available_width: f32,
        side: ms_project::Side,
    ) {
        // The preview is pre-loaded at the start of the aside layout pass so layout and draw agree
        // on `size_px`; ensure here too in case this path is reached without that pre-load.
        self.ensure_image_bubble_preview_loaded(ui.ctx(), project, bubble);
        let Some(entry) = self.image_bubble_preview_cache.get(&bubble.id) else {
            return;
        };
        if let Some(texture) = entry.texture.as_ref() {
            let max_h = self.state.bubble_max_width.max(self.state.bubble_min_width);
            // Shared size helper keeps the drawn size identical to the reserved layout height.
            let size =
                image_bubble_preview_size(entry.size_px, available_width, max_h, self.state.zoom);
            // Keep the preview closest to the page strip: left-side bubbles sit to the left of the
            // page, so right-align their preview; right-side bubbles keep the default left-align.
            match side {
                ms_project::Side::Left => {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        ui.add(egui::Image::new((texture.id(), size)));
                    });
                }
                ms_project::Side::Right => {
                    ui.add(egui::Image::new((texture.id(), size)));
                }
            }
        } else if let Some(error) = entry.error.as_ref() {
            ui.colored_label(ms_theme::status::ERROR, error);
        }
    }

    /// Returns the live page-crop rect (`[x1,y1,x2,y2]`) from the runtime image-area rect, or
    /// `None` for non-page-crop bubbles. Lets the preview crop track edits before they are flushed.
    fn image_bubble_runtime_crop(&self, bubble: &Bubble) -> Option<[f32; 4]> {
        let source_type = bubble
            .extra
            .get("image_source_type")
            .and_then(Value::as_str)
            .unwrap_or("external");
        if source_type != "page_crop" {
            return None;
        }
        let rect = self
            .bubble_runtime
            .runtime_bubbles
            .get(&bubble.id)?
            .rect_coords
            .normalized();
        Some([rect.p1.x, rect.p1.y, rect.p2.x, rect.p2.y])
    }

    /// True while the bubble's image-area rect, a text area, or an anchor is being dragged/resized.
    /// Used to defer the page-crop preview reload until the interaction settles.
    fn is_image_rect_manipulated(&self, bid: i64) -> bool {
        self.bubble_runtime
            .aside_drag_state
            .is_some_and(|state| state.bid == bid)
            || self
                .bubble_runtime
                .active_area_handle
                .is_some_and(|(active_bid, _, _)| active_bid == bid)
            || self
                .bubble_runtime
                .active_rect_handle
                .is_some_and(|(active_bid, _)| active_bid == bid)
    }

    // Predict the on-screen height of an editable image bubble preview for aside layout.
    // Uses `image_bubble_preview_size` (the same helper as `draw_image_bubble_preview`) so the
    // reserved slot height matches the rendered preview exactly. Returns `None` until the preview
    // texture is available; call `ensure_image_bubble_preview_loaded` earlier in the same frame so
    // the cache is populated before packing.
    fn image_bubble_preview_height(&self, bid: i64, available_width: f32) -> Option<f32> {
        let entry = self.image_bubble_preview_cache.get(&bid)?;
        entry.texture.as_ref()?;
        let max_h = self.state.bubble_max_width.max(self.state.bubble_min_width);
        // Same helper as the draw pass, so the reserved slot height equals the drawn preview height.
        Some(image_bubble_preview_size(entry.size_px, available_width, max_h, self.state.zoom).y)
    }

    fn hook_bubble_for_runtime(&self, project: &ProjectData, runtime: &RuntimeBubble) -> Bubble {
        let mut extra = self.bubble_extra_from_model_or_project(project, runtime.id);
        upsert_rect_coords_into_extra(&mut extra, runtime.rect_coords);
        Bubble {
            id: runtime.id,
            img_idx: runtime.img_idx,
            img_u: runtime.img_u,
            img_v: runtime.img_v,
            side: Some(side_to_string(runtime.side)),
            bubble_class: Some(runtime.bubble_class.as_str().to_string()),
            bubble_type: Some(runtime.bubble_type.as_str().to_string()),
            text: runtime.text.clone(),
            original_text: runtime.original_text.clone(),
            extra,
        }
    }

    /// Pulls clean-overlay changes from the shared model; see `OverlayRuntimeState::sync_from_model`.
    fn sync_overlays_from_model(&mut self) {
        self.overlay_runtime.sync_from_model();
    }

    fn calc_bubble_width(&self, span: f32) -> f32 {
        let min_width = self.state.bubble_min_width.max(1.0);
        if self.state.scale_bubbles {
            span.clamp(min_width, self.state.bubble_max_width.max(min_width))
        } else {
            min_width
        }
    }

    fn aside_scale_factor(&self) -> f32 {
        (self.state.aside_scale_pct as f32 / 100.0).clamp(0.25, 3.0)
    }

    fn move_bubble_anchor(&mut self, bid: i64, u: f32, v: f32, move_rect: bool) {
        self.move_bubble_anchor_impl(bid, u, v, move_rect, true);
    }

    fn move_bubble_anchor_impl(
        &mut self,
        bid: i64,
        u: f32,
        v: f32,
        move_rect: bool,
        mark_upsert: bool,
    ) {
        let Some(page_idx) = self
            .bubble_runtime
            .runtime_bubbles
            .get(&bid)
            .map(|bubble| bubble.img_idx)
        else {
            return;
        };
        let (min_margin_u, min_margin_v) = self.bubble_min_uv_margin_for_page(page_idx);

        let Some(b) = self.bubble_runtime.runtime_bubbles.get_mut(&bid) else {
            return;
        };

        let min_margin_u = min_margin_u.clamp(0.0, 0.49);
        let min_margin_v = min_margin_v.clamp(0.0, 0.49);
        let desired_u = u.clamp(min_margin_u, 1.0 - min_margin_u);
        let desired_v = v.clamp(min_margin_v, 1.0 - min_margin_v);
        let mut rect = b.rect_coords.normalized();

        if move_rect {
            // Anchor can move with configurable overshoot outside rect; rect starts moving
            // only when anchor exceeds that allowance.
            rect = Self::shift_rect_to_include_anchor(rect, desired_u, desired_v);
        }
        let anchor =
            Self::clamp_anchor_to_rect(desired_u, desired_v, rect, min_margin_u, min_margin_v);
        b.rect_coords = rect;
        b.img_u = anchor.x;
        b.img_v = anchor.y;
        if mark_upsert {
            self.bubble_runtime.pending_upsert.insert(bid);
        }
    }

    fn bubble_min_uv_margin_for_page(&self, page_idx: usize) -> (f32, f32) {
        let margin_from_span = |span: f32| -> f32 {
            if span <= f32::EPSILON {
                0.0
            } else {
                (BUBBLE_MIN_ANCHOR_MARGIN_PX / span).clamp(0.0, 0.49)
            }
        };
        if let Some(page_rect) = self.page_scene_rect(page_idx) {
            return (
                margin_from_span(page_rect.width()),
                margin_from_span(page_rect.height()),
            );
        }
        if let Some([w, h]) = self.overlay_size(page_idx) {
            return (margin_from_span(w as f32), margin_from_span(h as f32));
        }
        (0.0, 0.0)
    }

    fn shift_rect_to_include_anchor(rect: RectCoords, anchor_u: f32, anchor_v: f32) -> RectCoords {
        let mut rect = rect.normalized();
        rect.p1.x = rect.p1.x.clamp(0.0, 1.0);
        rect.p1.y = rect.p1.y.clamp(0.0, 1.0);
        rect.p2.x = rect.p2.x.clamp(0.0, 1.0);
        rect.p2.y = rect.p2.y.clamp(0.0, 1.0);
        rect = rect.normalized();

        let span_x = (rect.p2.x - rect.p1.x).max(0.0);
        let extra_x = span_x * BUBBLE_ANCHOR_OUTSIDE_RECT_SPAN_MULT.max(0.0);
        let min_allowed_x = rect.p1.x - extra_x;
        let max_allowed_x = rect.p2.x + extra_x;
        let desired_shift_x = if anchor_u < min_allowed_x {
            anchor_u - min_allowed_x
        } else if anchor_u > max_allowed_x {
            anchor_u - max_allowed_x
        } else {
            0.0
        };
        let shift_x = Self::clamp_rect_shift_axis(rect.p1.x, rect.p2.x, desired_shift_x);
        rect.p1.x += shift_x;
        rect.p2.x += shift_x;

        let span_y = (rect.p2.y - rect.p1.y).max(0.0);
        let extra_y = span_y * BUBBLE_ANCHOR_OUTSIDE_RECT_SPAN_MULT.max(0.0);
        let min_allowed_y = rect.p1.y - extra_y;
        let max_allowed_y = rect.p2.y + extra_y;
        let desired_shift_y = if anchor_v < min_allowed_y {
            anchor_v - min_allowed_y
        } else if anchor_v > max_allowed_y {
            anchor_v - max_allowed_y
        } else {
            0.0
        };
        let shift_y = Self::clamp_rect_shift_axis(rect.p1.y, rect.p2.y, desired_shift_y);
        rect.p1.y += shift_y;
        rect.p2.y += shift_y;

        rect.normalized()
    }

    fn clamp_anchor_to_rect(
        desired_u: f32,
        desired_v: f32,
        rect: RectCoords,
        min_margin_u: f32,
        min_margin_v: f32,
    ) -> Pos2 {
        let rect = rect.normalized();
        egui::pos2(
            Self::clamp_anchor_axis_to_rect(desired_u, rect.p1.x, rect.p2.x, min_margin_u),
            Self::clamp_anchor_axis_to_rect(desired_v, rect.p1.y, rect.p2.y, min_margin_v),
        )
    }

    fn clamp_anchor_axis_to_rect(
        desired: f32,
        rect_min: f32,
        rect_max: f32,
        min_margin: f32,
    ) -> f32 {
        let low = rect_min.min(rect_max).clamp(0.0, 1.0);
        let high = rect_min.max(rect_max).clamp(0.0, 1.0);
        if high < low {
            return desired.clamp(0.0, 1.0);
        }

        let span = (high - low).max(0.0);
        let extra = span * BUBBLE_ANCHOR_OUTSIDE_RECT_SPAN_MULT.max(0.0);
        let margin_low = min_margin.clamp(0.0, 0.49);
        let margin_high = 1.0 - margin_low;
        let min_bound = (low - extra).max(margin_low);
        let max_bound = (high + extra).min(margin_high);
        if min_bound <= max_bound {
            desired.clamp(min_bound, max_bound)
        } else {
            desired.clamp(margin_low, margin_high)
        }
    }

    fn clamp_rect_shift_axis(rect_min: f32, rect_max: f32, desired_shift: f32) -> f32 {
        let low = rect_min.min(rect_max).clamp(0.0, 1.0);
        let high = rect_min.max(rect_max).clamp(0.0, 1.0);
        let min_shift = -low;
        let max_shift = 1.0 - high;
        if min_shift <= max_shift {
            desired_shift.clamp(min_shift, max_shift)
        } else {
            0.0
        }
    }

    fn clamp_bubble_shift_axis(
        rect_min: f32,
        rect_max: f32,
        anchor: f32,
        min_margin: f32,
        desired_shift: f32,
    ) -> f32 {
        let margin = min_margin.clamp(0.0, 0.49);
        let low = rect_min.min(rect_max).clamp(0.0, 1.0);
        let high = rect_min.max(rect_max).clamp(0.0, 1.0);
        let min_shift = (-low).max(margin - anchor);
        let max_shift = (1.0 - high).min((1.0 - margin) - anchor);
        if min_shift <= max_shift {
            desired_shift.clamp(min_shift, max_shift)
        } else {
            0.0
        }
    }

    fn uv_from_scene(image_rect: Rect, pos: Pos2) -> Pos2 {
        let w = image_rect.width().max(1.0);
        let h = image_rect.height().max(1.0);
        egui::pos2(
            ((pos.x - image_rect.left()) / w).clamp(0.0, 1.0),
            ((pos.y - image_rect.top()) / h).clamp(0.0, 1.0),
        )
    }

    fn default_rect_coords_for_page(
        &self,
        page_idx: usize,
        page_rect: Rect,
        u: f32,
        v: f32,
    ) -> RectCoords {
        if let Some([w, h]) = self.overlay_size(page_idx) {
            return default_rect_coords_from_source_px(
                u,
                v,
                w as f32,
                h as f32,
                DEFAULT_BUBBLE_RECT_SIDE_SRC_PX,
            );
        }

        let zoom = self.state.zoom.max(f32::EPSILON);
        let source_w = (page_rect.width() / zoom).max(1.0);
        let source_h = (page_rect.height() / zoom).max(1.0);
        default_rect_coords_from_source_px(
            u,
            v,
            source_w,
            source_h,
            DEFAULT_BUBBLE_RECT_SIDE_SRC_PX,
        )
    }

    fn default_rect_coords_for_page_idx(&self, page_idx: usize, u: f32, v: f32) -> RectCoords {
        if let Some([w, h]) = self.overlay_size(page_idx) {
            return default_rect_coords_from_source_px(
                u,
                v,
                w as f32,
                h as f32,
                DEFAULT_BUBBLE_RECT_SIDE_SRC_PX,
            );
        }

        if let Some(page_rect) = self.page_scene_rect(page_idx) {
            return self.default_rect_coords_for_page(page_idx, page_rect, u, v);
        }

        default_rect_coords(
            u,
            v,
            LEGACY_DEFAULT_RECT_DELTA_UV,
            LEGACY_DEFAULT_RECT_DELTA_UV,
        )
    }

    fn page_world_rect(&self, page_idx: usize) -> Option<Rect> {
        let rect = self.scene.page_world_rects.get(page_idx).copied()?;
        if !rect.is_positive() {
            return None;
        }
        Some(rect)
    }

    pub fn page_scene_rect(&self, page_idx: usize) -> Option<Rect> {
        let rect = self.scene.page_rects.get(page_idx).copied()?;
        if !rect.is_positive() {
            return None;
        }
        Some(rect)
    }

    pub fn overlay_size(&self, page_idx: usize) -> Option<[usize; 2]> {
        let size = self.overlay_runtime.overlay_images.get(&page_idx)?.size;
        if size[0] == 0 || size[1] == 0 {
            return None;
        }
        Some(size)
    }

    /// Localised caption of the «Лента» dock tab.
    ///
    /// The ONE place `canvas.ribbon.tab_title` is looked up: all three canvas
    /// program tabs pass this function to `PanelTab::title`, which evaluates it
    /// once per drawn frame, so a runtime language switch is picked up and the
    /// catalog key exists in exactly one place. Never used as an id source.
    #[must_use]
    pub fn ribbon_tab_title() -> &'static str {
        t!("canvas.ribbon.tab_title")
    }

    // The three bottom-hint API methods below are the public surface used by the per-tab wiring:
    // the tab feeds content each frame, seeds the collapsed state from `user_config` at
    // construction, and reads it back on exit for persistence (see `studio.rs` on_exit).

    /// Sets the bottom-hint content for the current frame. `None` hides the hint. Content only --
    /// does not change collapsed state.
    pub fn set_bottom_hint(&mut self, hint: Option<CanvasBottomHint>) {
        self.bottom_hint = hint;
    }

    /// Seeds the collapsed state. Call ONCE at tab construction with the value loaded from
    /// `user_config` (default `false` = expanded). Calling every frame would override the user's
    /// toggle.
    pub fn set_bottom_hint_collapsed(&mut self, collapsed: bool) {
        self.bottom_hint_collapsed = collapsed;
    }

    /// Current collapsed state, for persisting to `user_config` on exit. `true` = collapsed.
    #[must_use]
    pub fn bottom_hint_collapsed(&self) -> bool {
        self.bottom_hint_collapsed
    }

    fn rect_from_coords(image_rect: Rect, coords: RectCoords) -> Rect {
        let p1 = egui::pos2(
            image_rect.left() + image_rect.width() * coords.p1.x.clamp(0.0, 1.0),
            image_rect.top() + image_rect.height() * coords.p1.y.clamp(0.0, 1.0),
        );
        let p2 = egui::pos2(
            image_rect.left() + image_rect.width() * coords.p2.x.clamp(0.0, 1.0),
            image_rect.top() + image_rect.height() * coords.p2.y.clamp(0.0, 1.0),
        );
        Rect::from_two_pos(p1, p2)
    }

    fn new_scene_overlay_child(
        ui: &mut egui::Ui,
        rect: Rect,
        scene_clip_rect: Rect,
        layout: egui::Layout,
    ) -> egui::Ui {
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(layout));
        child.set_clip_rect(scene_clip_rect.intersect(rect));
        child
    }

    fn draw_overlay_on_page(
        &mut self,
        ui: &mut egui::Ui,
        page_idx: usize,
        image_rect: Rect,
        tile_budget: &mut usize,
        bytes_budget: &mut usize,
    ) {
        self.overlay_runtime.draw_overlay_on_page(
            ui,
            page_idx,
            image_rect,
            tile_budget,
            bytes_budget,
            self.pixel_sampling_nearest,
        );
    }
}

fn bubble_spellcheck_disabled_key(field: BubbleTextField) -> &'static str {
    match field {
        BubbleTextField::Original => BUBBLE_ORIGINAL_SPELLCHECK_DISABLED_KEY,
        BubbleTextField::Translation => BUBBLE_TRANSLATION_SPELLCHECK_DISABLED_KEY,
    }
}

/// Reads plain text from the system clipboard (`ms_platform::clipboard`), sanitized for
/// canvas use.
///
/// `None` when the clipboard holds no text OR the read failed; a failure (including a
/// platform without a clipboard reader, e.g. wasm) is logged with its typed error, so the
/// paste becomes a no-op instead of a fake success.
fn read_system_clipboard_text() -> Option<String> {
    match ms_platform::clipboard::read_text() {
        Ok(Some(raw)) => Some(sanitize_clipboard_text(&raw)),
        Ok(None) => None,
        Err(err) => {
            runtime_log::log_warn(format!("[canvas] clipboard text read failed: {err:?}"));
            None
        }
    }
}

/// Builds the cache key identifying a rendered image-bubble preview.
///
/// For `page_crop` bubbles the key is derived purely from the crop page index and rect.
/// For `external` bubbles it embeds the resolved path plus `external_fingerprint`, a
/// throttled `len:mtime` of the source file produced by `image_bubble_external_fingerprint`
/// (the caller stats the file at most once per `IMAGE_BUBBLE_META_THROTTLE` so the key is
/// not stat-ing the filesystem every frame). A changed file still eventually invalidates the
/// preview once the throttle window elapses.
fn image_bubble_preview_key(
    project: &ProjectData,
    bubble: &Bubble,
    crop_override: Option<[f32; 4]>,
    external_fingerprint: &str,
) -> String {
    let source_type = bubble
        .extra
        .get("image_source_type")
        .and_then(Value::as_str)
        .unwrap_or("external");
    if source_type == "page_crop" {
        let page_idx = bubble
            .extra
            .get("crop_page_idx")
            .and_then(Value::as_u64)
            .unwrap_or(u64::try_from(bubble.img_idx).unwrap_or(u64::MAX));
        // Prefer the live runtime crop rect so the preview key changes as the image-area rect is
        // edited; fall back to the persisted crop rect.
        let rect = crop_override.map_or_else(
            || {
                bubble
                    .extra
                    .get("crop_rect")
                    .map_or_else(String::new, Value::to_string)
            },
            |rect| format!("{rect:?}"),
        );
        return format!("crop:{page_idx}:{rect}");
    }
    let path = bubble
        .extra
        .get("image_path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let resolved_path = resolve_image_bubble_path(project, path);
    format!(
        "external:{}:{external_fingerprint}",
        resolved_path.display()
    )
}

/// Stats `path` and returns a `len:mtime_nanos` fingerprint, or an empty string when the
/// file is missing or has no readable mtime. Used to detect external image-bubble changes.
fn image_bubble_file_fingerprint(path: &Path) -> String {
    fs::metadata(path)
        .ok()
        .map(|metadata| {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_nanos());
            format!("{}:{modified}", metadata.len())
        })
        .unwrap_or_default()
}

fn load_image_bubble_preview(
    ctx: &egui::Context,
    project: &ProjectData,
    bubble: &Bubble,
    key: &str,
    crop_override: Option<[f32; 4]>,
) -> ImageBubblePreviewCacheEntry {
    match load_image_bubble_color_image(project, bubble, crop_override) {
        Ok(image) => {
            let size_px = image.size;
            let texture = ctx.load_texture(
                format!("image-bubble-preview-{}-{key}", bubble.id),
                image,
                egui::TextureOptions::LINEAR,
            );
            ImageBubblePreviewCacheEntry {
                key: key.to_string(),
                texture: Some(texture),
                size_px,
                error: None,
            }
        }
        Err(error) => ImageBubblePreviewCacheEntry {
            key: key.to_string(),
            texture: None,
            size_px: [1, 1],
            error: Some(error),
        },
    }
}

fn load_image_bubble_color_image(
    project: &ProjectData,
    bubble: &Bubble,
    crop_override: Option<[f32; 4]>,
) -> Result<egui::ColorImage, String> {
    let source_type = bubble
        .extra
        .get("image_source_type")
        .and_then(Value::as_str)
        .unwrap_or("external");
    if source_type == "page_crop" {
        return load_image_bubble_crop(project, bubble, crop_override);
    }
    let raw_path = bubble
        .extra
        .get("image_path")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty())
        .ok_or_else(|| t!("canvas.image_bubble.no_image").to_string())?;
    let path = resolve_image_bubble_path(project, raw_path);
    let image = image::open(&path)
        .map_err(|err| tf!("canvas.image_bubble.open_error", path = path.display(), err = err))?
        .to_rgba8();
    color_image_from_rgba(image)
}

fn load_image_bubble_crop(
    project: &ProjectData,
    bubble: &Bubble,
    crop_override: Option<[f32; 4]>,
) -> Result<egui::ColorImage, String> {
    let page_idx = bubble
        .extra
        .get("crop_page_idx")
        .and_then(Value::as_u64)
        .and_then(|raw| usize::try_from(raw).ok())
        .unwrap_or(bubble.img_idx);
    let page = project
        .pages
        .iter()
        .find(|page| page.idx == page_idx)
        .ok_or_else(|| tf!("canvas.image_bubble.crop_page_not_found", page_idx = page_idx + 1))?;
    let source = image::open(&page.path)
        .map_err(|err| tf!("canvas.image_bubble.open_page_error", page = page.path.display(), err = err))?
        .to_rgba8();
    let rect = crop_override.unwrap_or_else(|| image_bubble_crop_rect(bubble));
    let width = source.width().max(1);
    let height = source.height().max(1);
    let max_x = width as f32;
    let max_y = height as f32;
    let x1 = (rect[0] * max_x).floor().clamp(0.0, (max_x - 1.0).max(0.0)) as u32;
    let y1 = (rect[1] * max_y).floor().clamp(0.0, (max_y - 1.0).max(0.0)) as u32;
    let x2 = (rect[2] * max_x).ceil().clamp(x1 as f32 + 1.0, max_x) as u32;
    let y2 = (rect[3] * max_y).ceil().clamp(y1 as f32 + 1.0, max_y) as u32;
    let cropped = image::imageops::crop_imm(&source, x1, y1, x2 - x1, y2 - y1).to_image();
    color_image_from_rgba(cropped)
}

fn color_image_from_rgba(image: image::RgbaImage) -> Result<egui::ColorImage, String> {
    let w = usize::try_from(image.width()).map_err(|_| t!("canvas.image_bubble.too_wide").to_string())?;
    let h = usize::try_from(image.height()).map_err(|_| t!("canvas.image_bubble.too_tall").to_string())?;
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [w, h],
        image.as_raw(),
    ))
}

fn resolve_image_bubble_path(project: &ProjectData, raw_path: &str) -> PathBuf {
    let path = PathBuf::from(raw_path);
    if path.is_absolute() {
        path
    } else {
        let unsaved_path = project.paths.unsaved_dir.join(&path);
        if unsaved_path.exists() {
            return unsaved_path;
        }
        let saved_path = project.project_dir.join(&path);
        if saved_path.exists() {
            return saved_path;
        }
        unsaved_path
    }
}

fn image_bubble_crop_rect(bubble: &Bubble) -> [f32; 4] {
    let mut rect = [
        bubble.img_u - 0.05,
        bubble.img_v - 0.05,
        bubble.img_u + 0.05,
        bubble.img_v + 0.05,
    ];
    if let Some(items) = bubble.extra.get("crop_rect").and_then(Value::as_array)
        && items.len() == 4
    {
        for (idx, item) in items.iter().enumerate() {
            if let Some(value) = item.as_f64() {
                rect[idx] = value as f32;
            }
        }
    }
    [
        rect[0].min(rect[2]).clamp(0.0, 1.0),
        rect[1].min(rect[3]).clamp(0.0, 1.0),
        rect[0].max(rect[2]).clamp(0.0, 1.0),
        rect[1].max(rect[3]).clamp(0.0, 1.0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    // The marks cache key must change on any vertical layout change and ignore the horizontal one.
    #[test]
    fn page_vertical_layout_key_tracks_page_tops_and_heights_only() {
        let rects = vec![
            Rect::from_min_size(Pos2::new(0.0, 10.0), Vec2::new(100.0, 200.0)),
            Rect::from_min_size(Pos2::new(0.0, 220.0), Vec2::new(100.0, 300.0)),
        ];
        let key = page_vertical_layout_key(&rects);
        let mut shifted_x = rects.clone();
        shifted_x[1] = shifted_x[1].translate(Vec2::new(40.0, 0.0));
        assert_eq!(page_vertical_layout_key(&shifted_x), key);
        let mut moved_down = rects.clone();
        moved_down[1] = moved_down[1].translate(Vec2::new(0.0, 5.0));
        assert_ne!(page_vertical_layout_key(&moved_down), key);
        let mut taller = rects.clone();
        taller[0].max.y += 1.0;
        assert_ne!(page_vertical_layout_key(&taller), key);
        assert_ne!(page_vertical_layout_key(&rects[..1]), key);
    }

    #[test]
    fn hook_bubbles_key_compares_allocation_identity_and_revision() {
        let bubbles = Arc::new(Vec::new());
        let key = HookBubblesKey { project_bubbles: Arc::clone(&bubbles), revision: 3 };
        assert_eq!(key, HookBubblesKey { project_bubbles: Arc::clone(&bubbles), revision: 3 });
        assert_ne!(key, HookBubblesKey { project_bubbles: Arc::clone(&bubbles), revision: 4 });
        assert_ne!(key, HookBubblesKey { project_bubbles: Arc::new(Vec::new()), revision: 3 }, "equal content in another allocation is a different key");
    }

    /// The reserve keeps a right-anchored panel off the canvas' vertical
    /// scrollbar, and the rule must stay total: a canvas narrower than the
    /// reserve may not produce an inverted rect for the solver.
    #[test]
    fn the_dock_area_reserves_the_scrollbar_strip_without_inverting() {
        let canvas = Rect::from_min_max(Pos2::new(10.0, 20.0), Pos2::new(1010.0, 800.0));
        let area = dock_area_rect(canvas);
        assert_eq!(area.min, canvas.min);
        assert!(
            (area.right() - (canvas.right() - CANVAS_DOCK_AREA_SCROLLBAR_RESERVE_PX)).abs()
                <= f32::EPSILON
        );
        assert!((area.bottom() - canvas.bottom()).abs() <= f32::EPSILON);

        let narrow = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(8.0, 100.0));
        let area = dock_area_rect(narrow);
        assert!(area.width() >= 0.0, "the reserve must not invert the area");
        assert_eq!(area.right(), narrow.left());
    }

    #[test]
    fn pixel_inspection_threshold_is_dpi_correct() {
        // 4 device px per source px is the boundary.
        assert!((device_pixels_per_source_for(4.0, 1.0) - 4.0).abs() <= f32::EPSILON);
        // At 1x DPI, zoom must reach the device-px threshold directly.
        assert!(!pixel_inspection_recommended_for(3.9, 1.0));
        assert!(pixel_inspection_recommended_for(4.0, 1.0));
        // At 2x DPI, half the zoom reaches the same physical magnification.
        assert!(!pixel_inspection_recommended_for(1.9, 2.0));
        assert!(pixel_inspection_recommended_for(2.0, 2.0));
        // Negative/zero inputs never recommend inspection and never go below 0.
        assert!((device_pixels_per_source_for(-5.0, 1.0)).abs() <= f32::EPSILON);
        assert!(!pixel_inspection_recommended_for(0.0, 1.0));
    }

    #[test]
    fn image_bubble_zoom_preview_scale_clamps_to_contract() {
        // zoom >= 1.0 never enlarges the preview.
        assert!((image_bubble_zoom_preview_scale(1.0) - 1.0).abs() <= f32::EPSILON);
        assert!((image_bubble_zoom_preview_scale(2.0) - 1.0).abs() <= f32::EPSILON);
        // zoom < 1.0 shrinks proportionally.
        assert!((image_bubble_zoom_preview_scale(0.5) - 0.5).abs() <= f32::EPSILON);
        assert!((image_bubble_zoom_preview_scale(0.3) - 0.3).abs() <= f32::EPSILON);
        // Floor at 0.2 for very low, zero, and negative zoom.
        assert!((image_bubble_zoom_preview_scale(0.1) - 0.2).abs() <= f32::EPSILON);
        assert!((image_bubble_zoom_preview_scale(0.0) - 0.2).abs() <= f32::EPSILON);
        assert!((image_bubble_zoom_preview_scale(-1.0) - 0.2).abs() <= f32::EPSILON);
    }

    #[test]
    fn image_bubble_preview_size_is_deterministic_and_height_matches_draw() {
        // Same inputs must always yield the same size (layout height == drawn height).
        let cases: &[([usize; 2], f32, f32, f32)] = &[
            ([400, 300], 200.0, 500.0, 1.0),  // width-limited, no zoom shrink
            ([300, 600], 200.0, 250.0, 1.0),  // height-limited by max_h
            ([100, 80], 400.0, 500.0, 1.0),   // smaller than fit -> no upscale (scale clamp 1.0)
            ([800, 1200], 180.0, 220.0, 0.5), // zoom shrink applied
            ([640, 480], 150.0, 300.0, 0.05), // extreme zoom floored at 0.2
            ([1, 1], 0.0, 0.0, 1.0),          // degenerate inputs are clamped, never NaN
        ];
        for &(source_px, width, max_h, zoom) in cases {
            let a = image_bubble_preview_size(source_px, width, max_h, zoom);
            let b = image_bubble_preview_size(source_px, width, max_h, zoom);
            assert_eq!(a, b, "helper must be deterministic for {source_px:?}");
            assert!(a.x.is_finite() && a.y.is_finite());
            assert!(a.x >= 0.0 && a.y >= 0.0);
        }
    }

    #[test]
    fn image_bubble_preview_size_preserves_source_aspect_ratio() {
        // fit_to_bubble + uniform zoom factor must keep the source aspect ratio.
        let size = image_bubble_preview_size([400, 300], 200.0, 500.0, 1.0);
        let expected_ratio = 400.0_f32 / 300.0;
        assert!((size.x / size.y - expected_ratio).abs() <= 1e-4);
    }

    #[test]
    fn image_bubble_preview_size_never_upscales() {
        // Source smaller than the available box must not be enlarged (scale clamped to 1.0).
        let size = image_bubble_preview_size([100, 80], 400.0, 500.0, 1.0);
        assert!((size.x - 100.0).abs() <= 1e-4);
        assert!((size.y - 80.0).abs() <= 1e-4);
    }

    #[test]
    fn apply_viewport_snapshot_sets_zoom_and_pending_scroll() {
        let mut canvas = CanvasView::default();
        let snapshot = CanvasViewportSnapshot {
            zoom: 2.25,
            scroll_x_from_center: 120.0,
            scroll_y: 340.0,
            laid_out: true,
        };

        canvas.apply_viewport_snapshot(snapshot);

        assert!((canvas.zoom() - 2.25).abs() <= f32::EPSILON);
        assert_eq!(
            canvas.scene.pending_scroll_offset,
            Some(PendingScrollOffset::FromCenter {
                scroll_x_from_center: 120.0,
                scroll_y: 340.0,
            })
        );
        // The never-laid-out receiver has no strip yet, so the provisional read-back puts x at the
        // left edge and keeps y.
        assert_eq!(canvas.scene.scroll_offset, egui::vec2(0.0, 340.0));
        assert!(canvas.scene.pending_zoom_anchor.is_none());
    }

    #[test]
    fn never_laid_out_snapshot_applies_zoom_only() {
        // Contract: a snapshot published by a canvas that never ran a scene pass carries a
        // meaningless `Vec2::ZERO` offset. Applying it must not pin the destination canvas to the
        // left edge, must not consume its pending focus, and must not burn its initial centering.
        let mut canvas = CanvasView::default();
        canvas.focus_page(2, Some(egui::vec2(10.0, 10.0)), 1.0);

        canvas.apply_viewport_snapshot(CanvasViewportSnapshot {
            zoom: 3.0,
            scroll_x_from_center: 0.0,
            scroll_y: 0.0,
            laid_out: false,
        });

        assert!((canvas.zoom() - 3.0).abs() <= f32::EPSILON);
        assert!(canvas.scene.pending_scroll_offset.is_none());
        assert!(
            canvas.scene.pending_focus.is_some(),
            "an unusable snapshot must not supersede a pending focus"
        );
        assert_eq!(
            canvas.scene.horizontal_centering,
            scene::HorizontalCenteringState::Live {
                last_requested_x: None
            }
        );
    }

    #[test]
    fn viewport_snapshot_reports_layout_state() {
        // Contract: `laid_out` mirrors "a scene pass has happened", i.e. `scroll_inner_rect`.
        let mut canvas = CanvasView::default();
        assert!(!canvas.viewport_snapshot().laid_out);

        canvas.scene.scroll_inner_rect =
            Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 600.0)));
        assert!(canvas.viewport_snapshot().laid_out);
    }

    #[test]
    fn viewport_snapshot_keeps_page_screen_x_across_strip_widths() {
        // Contract: a snapshot transfers the horizontal position strip-independently. The source
        // canvas has no aside gutter (strip 2240), the destination reserves one (strip 3120); the
        // page must land at the same screen x in both, for a centered and an off-center view.
        let viewport = Rect::from_min_size(Pos2::ZERO, egui::vec2(1600.0, 900.0));
        let page_width = 800.0;
        let laid_out_canvas = |content_world_width: f32| {
            let mut canvas = CanvasView::default();
            canvas.state.zoom = 1.0;
            canvas.scene.content_world_width = content_world_width;
            canvas.scene.max_page_world_width = page_width;
            canvas.scene.scroll_inner_rect = Some(viewport);
            canvas
        };
        // Page screen x relative to the viewport: in-strip image offset minus the scroll offset.
        let page_screen_x = |canvas: &CanvasView, scroll_x: f32| {
            let inset = canvas.viewport_content_inset_x(viewport.width());
            let image_offset_x = (canvas.scene.content_world_width - page_width) * 0.5;
            inset + image_offset_x - scroll_x
        };

        for source_x in [320.0_f32, 100.0, 560.0] {
            let mut source = laid_out_canvas(page_width);
            source.scene.scroll_offset = egui::vec2(source_x, 1234.0);
            let snapshot = source.viewport_snapshot();
            assert!(snapshot.laid_out);
            assert!((snapshot.scroll_y - 1234.0).abs() <= 1e-4);

            let mut destination = laid_out_canvas(page_width + 2.0 * 1160.0);
            destination.apply_viewport_snapshot(snapshot);
            let Some(request) = destination.scene.pending_scroll_offset else {
                panic!("a laid-out snapshot must queue a scroll request");
            };
            let resolved = destination.resolve_pending_scroll_offset(request, viewport.width());

            assert!((resolved.y - 1234.0).abs() <= 1e-4);
            let expected = page_screen_x(&source, source_x);
            let actual = page_screen_x(&destination, resolved.x);
            assert!(
                (expected - actual).abs() <= 1e-3,
                "source x {source_x}: page at {expected} before, {actual} after"
            );
        }
    }

    /// Builds a loaded `PageImageInfo` for the deferred-focus tests.
    fn page_info(width_px: u32, height_px: u32) -> PageImageInfo {
        PageImageInfo {
            width_px,
            height_px,
            load_state: ms_models::page_view::SourcePageLoadState::Available,
        }
    }

    #[test]
    fn focus_page_defers_until_layout_and_center_are_known() {
        let mut canvas = CanvasView::default();
        let mut page_infos: HashMap<usize, PageImageInfo> = HashMap::new();

        canvas.focus_page(3, None, 1.5);

        // Zoom applies immediately; the scroll target stays pending: no layout, no page info.
        assert!((canvas.zoom() - 1.5).abs() <= f32::EPSILON);
        assert!(canvas.scene.pending_scroll_offset.is_none());
        assert!(!canvas.try_apply_pending_focus(&page_infos));
        assert!(canvas.scene.pending_focus.is_some());

        // A known world rect alone is not enough while the implicit center is unresolvable.
        canvas.scene.page_world_rects = vec![Rect::from_min_size(Pos2::ZERO, Vec2::ZERO); 3];
        canvas
            .scene
            .page_world_rects
            .push(Rect::from_min_size(egui::pos2(50.0, 100.0), egui::vec2(200.0, 400.0)));
        canvas.scene.scroll_inner_rect =
            Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 600.0)));
        assert!(!canvas.try_apply_pending_focus(&page_infos));
        assert!(canvas.scene.pending_focus.is_some());

        // Page metadata arrives: the request applies once and clears itself.
        page_infos.insert(3, page_info(200, 400));
        assert!(canvas.try_apply_pending_focus(&page_infos));
        assert!(canvas.scene.pending_focus.is_none());
        // content center = (world_min + page_size/2) * zoom = (225, 450); y = 450 - 600/2 = 150.
        // The default scene geometry (content 1.0 world px) makes the strip fit the 800px
        // viewport, so the horizontal scroll range is empty and x clamps to 0 for lack of ANY
        // valid offset, not because the mapping bottoms out.
        assert_eq!(canvas.max_scroll_offset_x_for_viewport(800.0), 0.0);
        assert_eq!(
            canvas.scene.pending_scroll_offset,
            Some(PendingScrollOffset::Absolute(egui::vec2(0.0, 150.0)))
        );
        assert_eq!(canvas.scene.scroll_offset, egui::vec2(0.0, 150.0));
        assert_eq!(
            canvas.scene.horizontal_centering,
            scene::HorizontalCenteringState::Latched
        );
        // Applied request is gone: the next call is a no-op.
        assert!(!canvas.try_apply_pending_focus(&page_infos));
    }

    #[test]
    fn focus_page_with_explicit_center_applies_from_last_layout() {
        let mut canvas = CanvasView::default();
        canvas.scene.page_world_rects =
            vec![Rect::from_min_size(Pos2::ZERO, egui::vec2(100.0, 300.0))];
        canvas.scene.scroll_inner_rect =
            Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(400.0, 200.0)));

        canvas.focus_page(0, Some(egui::vec2(50.0, 150.0)), 2.0);

        // An explicit center needs no page info: an empty map still resolves.
        assert!(canvas.try_apply_pending_focus(&HashMap::new()));
        // content center = (50, 150) * 2.0 = (100, 300); offset = (100, 300) - (200, 100).
        assert_eq!(
            canvas.scene.pending_scroll_offset,
            Some(PendingScrollOffset::Absolute(egui::vec2(0.0, 200.0)))
        );
        assert!(canvas.scene.pending_focus.is_none());
    }

    #[test]
    fn newer_navigation_request_supersedes_pending_focus() {
        let mut canvas = CanvasView::default();

        // The newest focus_page replaces the pending request and drops a stale raw offset.
        canvas.scene.pending_scroll_offset =
            Some(PendingScrollOffset::Absolute(egui::vec2(11.0, 22.0)));
        canvas.focus_page(1, Some(egui::vec2(10.0, 10.0)), 1.0);
        canvas.focus_page(2, None, 1.0);
        assert!(canvas.scene.pending_scroll_offset.is_none());
        assert_eq!(
            canvas.scene.pending_focus,
            Some(crate::types::PendingPageFocus {
                page_idx: 2,
                center_px: None,
            })
        );

        // A snapshot restore is newer still: it drops the pending focus entirely.
        canvas.apply_viewport_snapshot(CanvasViewportSnapshot {
            zoom: 1.0,
            scroll_x_from_center: 5.0,
            scroll_y: 6.0,
            laid_out: true,
        });
        assert!(canvas.scene.pending_focus.is_none());
        assert_eq!(
            canvas.scene.pending_scroll_offset,
            Some(PendingScrollOffset::FromCenter {
                scroll_x_from_center: 5.0,
                scroll_y: 6.0,
            })
        );
    }

    #[test]
    fn horizontal_scroll_range_starts_before_content_reaches_viewport_width() {
        // A ribbon whose widest page is narrow enough (2.8 * page <= viewport) still fits, so no
        // scroll range appears; a slightly wider page already creates one, well before the visible
        // content reaches viewport width. Content == page here (no aside gutters).
        let viewport_width = 1000.0;

        assert_eq!(
            CanvasView::canvas_row_screen_width_for_content(viewport_width, 300.0, 300.0),
            viewport_width
        );
        assert!(
            CanvasView::canvas_row_screen_width_for_content(viewport_width, 400.0, 400.0)
                > viewport_width
        );
    }

    #[test]
    fn ribbon_side_free_space_is_proportional_to_the_widest_page() {
        // Contract: when the page-driven term dominates, the free space beyond EACH edge of the
        // widest page is `RIBBON_SIDE_FREE_SPACE_FACTOR` of that page's screen width, no matter
        // how wide the viewport is.
        let max_page_screen_width = 500.0_f32;
        for viewport_width in [400.0_f32, 1000.0, 1400.0] {
            let row = CanvasView::canvas_row_screen_width_for_content(
                viewport_width,
                max_page_screen_width,
                max_page_screen_width,
            );
            let free_space_per_side = (row - max_page_screen_width) * 0.5;
            assert!(
                (free_space_per_side - 0.9 * max_page_screen_width).abs() <= 1e-3,
                "viewport {viewport_width}: free space {free_space_per_side} per side"
            );
        }
    }

    #[test]
    fn wide_aside_content_keeps_the_far_column_reachable() {
        // Contract: content wider than the page-driven strip (a page with two aside columns on
        // both sides) still fits inside the row, so the far aside column stays scrollable to.
        let max_page_screen_width = 200.0_f32;
        let content_screen_width = 2000.0_f32; // > 2.8 * 200
        let row = CanvasView::canvas_row_screen_width_for_content(
            1000.0,
            content_screen_width,
            max_page_screen_width,
        );
        assert!(
            row >= content_screen_width,
            "row {row} must not cut off the {content_screen_width}px content"
        );
    }

    #[test]
    fn zoomed_out_content_stays_centered_without_scroll_range() {
        // Hard contract: zooming out until the whole strip fits must leave NO horizontal scroll
        // range and center the content in the viewport through the row inset alone.
        let mut canvas = CanvasView::default();
        canvas.scene.content_world_width = 800.0;
        canvas.scene.max_page_world_width = 600.0;
        let viewport_width = 1000.0_f32;
        // 2.8 * 600 * zoom <= 1000  =>  zoom <= 0.595; 0.2 is the minimum zoom of the canvas.
        canvas.state.zoom = 0.2;

        let content_screen_width = 800.0 * 0.2;
        assert_eq!(canvas.max_scroll_offset_x_for_viewport(viewport_width), 0.0);
        assert!(
            (canvas.viewport_content_inset_x(viewport_width)
                - (viewport_width - content_screen_width) * 0.5)
                .abs()
                <= 1e-3
        );
    }

    #[test]
    fn focusing_the_widest_page_center_matches_the_centered_offset() {
        // Contract: focusing the center of the widest page must produce exactly the offset the
        // initial centering produces (`max_scroll / 2`). This is the identity that the
        // content-space -> scroll-offset-space mapping in `try_apply_pending_focus` exists for.
        let page_size = egui::vec2(900.0, 1200.0);
        let content_world_width = 1400.0_f32;
        let viewport = Rect::from_min_size(Pos2::ZERO, egui::vec2(1000.0, 800.0));
        let mut canvas = CanvasView::default();
        canvas.state.zoom = 1.5;
        canvas.scene.content_world_width = content_world_width;
        canvas.scene.max_page_world_width = page_size.x;
        canvas.scene.scroll_inner_rect = Some(viewport);
        // The page is centered inside the content row, exactly as `reserve_canvas_page_frame`
        // lays it out.
        canvas.scene.page_world_rects = vec![Rect::from_min_size(
            egui::pos2((content_world_width - page_size.x) * 0.5, 0.0),
            page_size,
        )];

        let max_scroll_x = canvas.max_scroll_offset_x_for_viewport(viewport.width());
        assert!(max_scroll_x > 0.0, "the test geometry must be scrollable");

        canvas.focus_page(0, Some(page_size * 0.5), canvas.state.zoom);
        assert!(canvas.try_apply_pending_focus(&HashMap::new()));

        assert!(
            (canvas.scene.scroll_offset.x - max_scroll_x * 0.5).abs() <= 1e-2,
            "focused x {} must equal the centered offset {}",
            canvas.scene.scroll_offset.x,
            max_scroll_x * 0.5
        );
    }

    #[test]
    fn zoom_anchor_x_offset_is_clamped_to_scrollable_range() {
        let mut canvas = CanvasView::default();
        canvas.scene.content_world_width = 400.0;
        canvas.scene.max_page_world_width = 400.0;
        canvas.state.zoom = 1.0;
        let anchor = crate::types::PendingZoomAnchor {
            viewport_local: egui::vec2(900.0, 0.0),
            world_focus: egui::vec2(400.0, 0.0),
        };

        let offset = canvas.scroll_offset_for_zoom_anchor(anchor);

        assert!(
            offset.x <= canvas.max_scroll_offset_x_for_viewport(1000.0),
            "zoom-anchor x offset must not exceed current horizontal scroll range"
        );
    }

    #[test]
    fn initial_horizontal_scroll_is_centered_once_when_range_exists() {
        // Settled geometry: the very first centering request is also the last one.
        let mut canvas = CanvasView::default();
        canvas.scene.content_world_width = 800.0;
        canvas.scene.max_page_world_width = 700.0;
        canvas.state.zoom = 1.0;
        let viewport_width = 1000.0;
        let max_scroll_x = canvas.max_scroll_offset_x_for_viewport(viewport_width);

        let first_offset = canvas.initial_horizontal_center_scroll_offset(viewport_width, true);
        let second_offset = canvas.initial_horizontal_center_scroll_offset(viewport_width, true);

        assert!(max_scroll_x > 0.0);
        assert_eq!(first_offset, Some(egui::vec2(max_scroll_x * 0.5, 0.0)));
        assert!(second_offset.is_none());
    }

    #[test]
    fn centering_follows_growing_geometry_until_it_settles() {
        // Contract: page sizes arrive asynchronously, so the strip keeps growing over the first
        // frames. The canvas must re-center on each new geometry instead of latching on the
        // smallest one, and the LAST offset must be the center of the FINAL range.
        let mut canvas = CanvasView::default();
        canvas.state.zoom = 1.0;
        let viewport_width = 1000.0;
        // Simulated per-frame growth: only the last frame reports settled geometry.
        let growth = [(400.0_f32, 400.0_f32), (900.0, 700.0), (1600.0, 1200.0)];

        let mut last_offset = None;
        for (frame_index, (content, max_page)) in growth.into_iter().enumerate() {
            canvas.scene.content_world_width = content;
            canvas.scene.max_page_world_width = max_page;
            let settled = frame_index + 1 == growth.len();
            if let Some(offset) = canvas.initial_horizontal_center_scroll_offset(viewport_width, settled)
            {
                // The `ScrollArea` honours the request; the next frame reads it back.
                canvas.scene.scroll_offset = offset;
                last_offset = Some(offset);
            }
        }

        let final_max_scroll = canvas.max_scroll_offset_x_for_viewport(viewport_width);
        assert!(final_max_scroll > 0.0);
        assert_eq!(last_offset, Some(egui::vec2(final_max_scroll * 0.5, 0.0)));
        // Settled geometry latches: no further centering, ever.
        assert!(
            canvas
                .initial_horizontal_center_scroll_offset(viewport_width, true)
                .is_none()
        );
    }

    #[test]
    fn user_horizontal_scroll_freezes_the_centering() {
        // Contract: any read-back offset that is not the one the canvas asked for is the user's,
        // and it stops the automatic centering permanently — even while the geometry is still
        // provisional and would otherwise keep re-centering.
        let mut canvas = CanvasView::default();
        canvas.state.zoom = 1.0;
        canvas.scene.content_world_width = 900.0;
        canvas.scene.max_page_world_width = 700.0;
        let viewport_width = 1000.0;

        let requested = canvas
            .initial_horizontal_center_scroll_offset(viewport_width, false)
            .expect("provisional geometry with a scroll range must center");
        // The user drags the ribbon sideways after that frame.
        canvas.scene.scroll_offset = requested + egui::vec2(120.0, 0.0);

        assert!(
            canvas
                .initial_horizontal_center_scroll_offset(viewport_width, false)
                .is_none()
        );
        assert_eq!(
            canvas.scene.horizontal_centering,
            scene::HorizontalCenteringState::Latched
        );
        // Growing geometry must not revive it.
        canvas.scene.content_world_width = 2000.0;
        canvas.scene.max_page_world_width = 1600.0;
        assert!(
            canvas
                .initial_horizontal_center_scroll_offset(viewport_width, false)
                .is_none()
        );
    }

    #[test]
    fn a_frame_without_scroll_range_does_not_poison_provisional_centering() {
        // Contract: a provisional frame whose strip happens to fit the viewport requests nothing,
        // so it must also forget the request of the previous frame. Otherwise the offset egui
        // clamps to 0 on that frame would be read back as a user scroll and latch the ribbon
        // against the left edge — the exact symptom this whole change removes.
        let mut canvas = CanvasView::default();
        canvas.state.zoom = 1.0;
        let viewport_width = 1000.0;

        // Frame 1: a scroll range exists, the canvas centers and remembers its request.
        canvas.scene.content_world_width = 900.0;
        canvas.scene.max_page_world_width = 700.0;
        let centered = canvas
            .initial_horizontal_center_scroll_offset(viewport_width, false)
            .expect("a provisional frame with a scroll range must center");
        canvas.scene.scroll_offset = centered;

        // Frame 2: the geometry shrinks below the viewport (an aside side disappeared, a page
        // decoded smaller than reserved), so the strip fits and egui clamps the offset to 0.
        canvas.scene.content_world_width = 200.0;
        canvas.scene.max_page_world_width = 200.0;
        assert!(
            canvas
                .initial_horizontal_center_scroll_offset(viewport_width, false)
                .is_none()
        );
        canvas.scene.scroll_offset = Vec2::ZERO;
        assert_eq!(
            canvas.scene.horizontal_centering,
            scene::HorizontalCenteringState::Live {
                last_requested_x: None
            },
            "a frame that requested nothing must not leave a request behind"
        );

        // Frame 3: the range reappears; the canvas must still be centering.
        canvas.scene.content_world_width = 900.0;
        canvas.scene.max_page_world_width = 700.0;
        assert_eq!(
            canvas.initial_horizontal_center_scroll_offset(viewport_width, false),
            Some(centered),
            "the centering must survive a frame that had no scroll range"
        );
    }

    #[test]
    fn degenerate_viewport_width_never_latches_the_centering() {
        // Contract (closes a pre-existing hole): a frame drawn at an unusable width — a
        // collapsing dock layout, a canvas rect not sized yet — must be skipped outright. Before
        // this guard, settled geometry would latch on the garbage offset such a frame produces and
        // the content would end up centered on the viewport's left edge at the real width.
        let mut canvas = CanvasView::default();
        canvas.state.zoom = 1.0;
        canvas.scene.content_world_width = 900.0;
        canvas.scene.max_page_world_width = 700.0;

        assert!(
            canvas
                .initial_horizontal_center_scroll_offset(0.0, true)
                .is_none()
        );
        assert_eq!(
            canvas.scene.horizontal_centering,
            scene::HorizontalCenteringState::Live {
                last_requested_x: None
            },
            "a degenerate frame must neither latch nor record a request"
        );

        // The first usable frame still centers.
        let viewport_width = 1000.0;
        let max_scroll_x = canvas.max_scroll_offset_x_for_viewport(viewport_width);
        assert!(max_scroll_x > 0.0);
        assert_eq!(
            canvas.initial_horizontal_center_scroll_offset(viewport_width, true),
            Some(egui::vec2(max_scroll_x * 0.5, 0.0))
        );
    }

    #[test]
    fn aside_widths_stretch_between_minimum_and_maximum() {
        let mut canvas = CanvasView::default();
        canvas.state.scale_bubbles = true;
        canvas.state.side_margin = 20.0;
        canvas.state.bubble_min_width = 200.0;
        canvas.state.bubble_max_width = 500.0;
        let image_rect =
            egui::Rect::from_min_max(egui::pos2(400.0, 0.0), egui::pos2(900.0, 1000.0));
        let viewport_rect =
            egui::Rect::from_min_max(egui::pos2(250.0, 0.0), egui::pos2(1000.0, 800.0));

        let [left_width, right_width] =
            canvas.aside_available_widths_for_page_viewport(image_rect, viewport_rect);

        assert_eq!(left_width, 200.0);
        assert_eq!(right_width, 200.0);
    }

    #[test]
    fn aside_widths_ignore_viewport_distance_when_stretching_is_disabled() {
        let mut canvas = CanvasView::default();
        canvas.state.scale_bubbles = false;
        canvas.state.side_margin = 20.0;
        canvas.state.bubble_min_width = 200.0;
        canvas.state.bubble_max_width = 500.0;
        let image_rect =
            egui::Rect::from_min_max(egui::pos2(400.0, 0.0), egui::pos2(900.0, 1000.0));
        let viewport_rect =
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1500.0, 800.0));

        let [left_width, right_width] =
            canvas.aside_available_widths_for_page_viewport(image_rect, viewport_rect);

        assert_eq!(left_width, 200.0);
        assert_eq!(right_width, 200.0);
    }
}
