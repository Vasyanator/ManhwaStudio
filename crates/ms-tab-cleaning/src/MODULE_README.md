# Module: crates/ms-tab-cleaning/src

## Purpose
This directory implements the Cleaning tab. It provides the canvas-facing UI for editing
per-page clean overlays, quick text-mask cleanup, history controls, and the tool picker
backed by reusable cleaning tools. All of that UI lives in dock tabs; the tab owns no floating
surface of its own.

This directory is the crate root of `ms-tab-cleaning`, re-exported by the binary from
`src/tabs/mod.rs` as `crate::tabs::cleaning`, so every existing
`crate::tabs::cleaning::…` path stays valid. Layer: the TOP of the library stack — above
`ms-canvas` / `ms-models` / `ms-tools` / `ms-widgets`, the level-0 `ms-raster` (square
dilation), `ms-ai-api` (the cloud image-edit layer of «ИИ редактирование (API)») and
`ms-tab-translation` (the text detector and the MT service), `ms-local-ai` (backend health), and below only `studio.rs`, which calls
`CleaningTabState::draw`. It must never name `studio` or `launcher`. There is NO dependency on
`ms-tab-typing`. Atomic file writes (the hosted engines' settings files) go through the level-0 owner `ms-atomic-file`, never a private temp + rename copy.

## Architecture
`CleaningTabState` owns a dedicated `CanvasView`, the active `CleaningTool`, cleaning UI state,
and optional shared models injected by `StudioApp`. The tab routes this frame's declared input
(`ms-input`, see "Input" below) into the active tool and lends it the frame for its own surfaces. Tools edit canvas overlay scratch state and
commit through `CanvasView`, which synchronizes committed pages into `CleanOverlaysModel`
and its diff-based undo/redo history. Frame order for stroke previews (S-096): at the top of
`draw` the active tool releases a settled `RetiringPreview` (`release_settled_preview`), then the
tab hands its `overlay_suppressed_pages` to `CanvasView::set_overlay_render_suppressed_pages`;
strokes commit after `canvas.draw` (`drive_strokes`); `draw_stroke_preview` paints the previews
after `draw_overlay_ui`, regardless of the pointer; the tab repaints while a preview retires.

Text mask data flows from `TextMaskModel` when available, or from `text_detection/` files through
a background load job. The tab uploads mask tiles to egui textures and exposes them to canvas via
`CanvasHooks::draw_canvas_mask_overlay_on_page`. Those mask textures are a reconstructable display
cache with memory snapshots and eviction; the underlying mask data stays in `TextMaskModel` or on
disk. Every image this crate shows that may exceed one GPU texture is tiled by the one owner,
`ms_widgets::tiled_image` (tile side capped at the backend's `max_texture_side`): the text-mask
overlay (`tab.rs`) and the brush tools' scratch-stroke preview (`tools/base.rs`) each hold a
`TiledImage`, and every other tool image (region-editor image and masks, stamp scratch, SDXL latent
preview, `region_edit_v2` frame layers) goes through
`tools/tiled_layer.rs` over it; no private tile loop.

Quick text cleanup builds per-page jobs from source pages plus text masks, runs page processing in
workers, and applies prepared `ColorImage` patches into `CleanOverlaysModel` as results arrive.
The tab has NO save action of its own. Clean edits mark pages dirty in `CleanOverlaysModel`; the
app-level overlay autosave (`ms-canvas` workers) writes them to the chapter's unsaved staging
`clean_layers/`, and «Сохранить проект» (`studio.rs`) flushes the remaining dirty pages there and
merges the staging tree into the committed chapter. Nothing in this crate writes the committed
`clean_layers/` directly, so staging/discard semantics hold.

This tab HOSTS the shared panel dock (`crates/ms-widgets/src/panel_dock`), and every floating surface it has
is a dock tab. It declares SEVEN: the canvas' own «Лента» (`canvas::CANVAS_RIBBON_TAB`, body
`CanvasView::draw_ribbon_tab_body`, declared through `canvas::declare_ribbon_tab` — the canvas' one
declaration of it) plus six of its own — «Клин» (`cleaning.clean`: layer visibility, clear current
layer, the quick-clean toggle and the clean-folder status area), «Инструменты клина» (`cleaning.tools`: the tool picker,
rows wrapping to the panel width), «Выбранный инструмент» (`cleaning.active_tool`:
`CleaningTool::draw_ui`), «Быстрый клин найденного текста» (`cleaning.quick_clean`: the
quick-clean parameters, its two run buttons and its progress), «Редактор области»
(`cleaning.area_editor`: `CleaningTool::draw_main_panel`, the MAIN interface of a tool that edits a
region on the canvas — for «ИИ-редактор области» that is the SELECTED engine's own parameter panel
plus the run/apply/cancel row and the frame's status line) and «Библиотека знаков»
(`cleaning.watermark_library`: `CleaningTool::draw_library_panel`, a SECOND tool-owned panel,
asked for by «Водяные знаки» (`tools/watermark_templates/`) while it is active; the id is a
persisted layout key). Its default arrangement
is `cleaning_default_dock_layout` — seven panels,
handed to the dock both through `StudioTab::default_dock_layout` (restored by the studio's `restore_panel_dock`) and by `ensure_default_layout`. A tab body cannot mutate the tab: the
dock runs inside `CanvasView::draw`, so a body only raises a flag on `CleaningDockOut` and
`CleaningTabState::apply_dock_out` performs every mutation after that call returns, in the order the
three floating surfaces these tabs replaced performed theirs. The dock state is NOT owned here: it is
app-owned (`StudioApp::panel_dock`, one per studio window) and lent in for the frame through
`CleaningDrawParams::panel_dock`, which `tab.rs` passes on to `CanvasDrawParams`. The dock runs in
`CleaningHooks::draw_canvas_overlay_top_left` — inside `CanvasView::draw`, so a «Лента» edit still
lands before `publish_canvas_settings` — and it must run on EVERY frame this tab is active,
because the dock's detached OS windows are immediate viewports that only exist while
`PanelDock::end` shows them. The panels it drew are collected into `CleaningHooks::dock_panel_rects`
and folded into `panel_rects` after `canvas.draw` returns (the tab clears that list there), or the
active tool would paint under a panel. `PanelDockOutput::drawn_panels` reports MAIN-WINDOW panels
only, so a panel the user detached into a sub-window cannot enter that list — its rect is in that
window's own frame and would blank out this window's top-left corner.

Long-running AI, image processing and mask loading work runs on worker threads.
The GUI thread polls job receivers and applies already prepared results.
AI-backed tools receive backend health/Torch availability from the tab, then run model checks and
backend requests inside tool worker paths. A tool declares the local runtime it needs as ONE answer,
`CleaningTool::ai_requirement()` (`None`, `Torch`, or `TorchOrSdcpp` for the AI region editor);
the tab's tool button (`AiButton`, badge from `cleaning_tool_marker`), its width budget and
`ensure_active_tool_available` all read it against the strict `AiCaps`. App-managed inpaint weights must be resolved through
`ms_sysprobe::ai_models` before calling Python backend endpoints.

## Files and submodules
- `tab.rs`: tab state, canvas orchestration, the dock tabs and their default arrangement, mask
  loading, quick text-clean job orchestration, the clean-overlay history commands
  (`apply_history_commands`) and the stroke dispatch (`drive_strokes`).
- `input.rs`: the tab's `ms-input` declarations (`declarations()`), its contexts, the frame /
  editor-window gesture targets, `STROKE_ACTIONS` / `PRESS_ACTIONS`, `StrokeModes`, the hint
  labels (`CleaningLabels` + `CleaningLabelsCache`) and the crate's headless input test bench
  (`test_support`).
- `canvas_input.rs`: `StrokeDriver`, the pure state machine that turns this frame's canvas-wide
  claim (`InputFrame::claimed(canvas view)`: a mouse drag or a finger long-press drag alike) into
  the active tool's `stroke_begin` / `update` / `end` / `stroke_cancel` and `on_page_press`.
  egui has no pointer for a claimed finger, so the tool cursor and the region tools' rubber band
  are anchored at the finger stroke's point first (`tab.rs` `cursor_anchor_pos`), then at egui's
  pointer, then at the stroke's last point.
- `autoclean.rs`: quick text-clean image engine. GUI-free core (`run_autoclean_engine`)
  clusters the text mask, then per cluster runs: `has_text_structure` gate -> two candidates
  (A = strokes via `fill_holes`+dilate, B = detector-box union / cluster bbox) ->
  `evolve_mask_to_homogeneous` on both in parallel (`rayon::join`) -> coverage/area selection
  -> universal `clip_fill_to_bubble_interior` -> conditional background-only padding ->
  `final_sanity_trim`. The thin `autoclean_page` wrapper is the only egui-touching part; it
  rasterizes the winning `RegionFill`s into the overlay patch. Its entry guard (sides fit
  `i32`, area fits `usize`, mask is exactly `width * height` bytes) returns
  `AutocleanInputError`, which `tab.rs` reports as a failed page; the engine relies on it. Includes synthetic pipeline and
  characterization tests. Detector boxes arrive from `tab.rs` already in page-pixel space.
  Both of its dilations (cluster slack, 0/255; stroke growth in place, keeping existing nonzero
  values) are thin adapters over the one square dilation `ms_raster::dilate_square`.
- `clean_status.rs`: the «Клин» tab's clean-folder status area — up to two dismissible warnings
  below the hints: the CURRENT page's committed `clean_layers/<source stem>.png` was skipped by
  the overlay loader for its size, and a clean file (committed or staging) that matches no page.
  Its data is `ms_models::clean_assign::scan_orphan_cleans` run on an `ms_thread` worker (the
  same owner the page manager uses), one scan at a time with an epoch that drops superseded
  replies. Rescans: the first draw, every entry into the tab (a gap in
  `Context::cumulative_frame_nr` between draws — so a return from the page manager counts), and
  `CleaningTabState::request_orphan_clean_rescan`, which the studio reaches through
  `StudioTab::on_committed_tree_changed` after a successful «Сохранить проект». Message selection is the pure, unit-tested
  `select_clean_status_messages`. Dismissals are session-only and never persisted.
- `tools/`: cleaning tool trait — including the five additive, defaulted methods a tool that owns
  more than «Выбранный инструмент» uses (`set_panel_rects`, fed from `panel_rects` after
  `canvas.draw`; and two visibility/body PAIRS — `wants_main_panel` / `draw_main_panel` for
  «Редактор области» and `wants_library_panel` / `draw_library_panel` for «Библиотека знаков»,
  both bodies bound by the same "a body may not mutate the tab" rule as
  `draw_ui`) — brush/region-edit bases, the on-canvas region frame and its generic engine host
  (`tools/region_edit_v2/`), which splits a hosted tool's UI across those two tabs, and its two
  consumers `tools/ai_editor/` (a `HostSpec` plus the local AI engine catalog, FLUX.2 klein first)
  and `tools/ai_api_editor/` (one cloud engine over `ms_ai_api::image_edit`), local fill tools, stamp tool, the on-canvas patch tool
  (`tools/patch/`, gradient-domain seamless cloning), the AI-backed
  inpaint tool FLUX.1 Fill (`tools/flux_fill.rs`; AOT is an `ai_editor` engine) and the watermark
  template tool «Водяные знаки» (`tools/watermark_templates/`, over `ms-watermark`: library, pick
  session, build / extension, «Найти в главе» detection, page and scrollbar marks, «Удалить знаки»
  removal layers and «Применить в клин»). See
  `tools/MODULE_README.md`.
- `studio_tab.rs`: `impl ms_studio_tab::StudioTab for CleaningTabState` — the studio root's
  order-free per-tab hooks: the input declarations (`input::declarations`) and contexts (the
  canvas's plus the active tool's), the dock builder, GPU eviction (canvas clean overlay, then
  detector-mask textures), the canvas source-page window / NEAREST sampling, the
  committed-tree rescan, and `poll_background`: the text-mask load and the quick text clean are
  drained every frame whatever tab is active (`CleaningTabState::poll_background_jobs`, the same
  polls `draw` runs), so their `TextMaskModel` / `CleanOverlaysModel` writes do not wait for the
  user to come back and quick-clean page patches do not pile up in the channel; a 100 ms repaint
  runs while one is in flight. The region-edit tools' jobs are still polled only while the tab
  draws (their polls need the canvas and the open editor session). At teardown
  `flush_debounced_stores_blocking` writes what the tools' settings writers still owe
  (`CleaningTool::flush_settings_blocking` of every tool; the region-edit engines' `SettingsSaver`s),
  then (native) stops the sd.cpp worker process when one runs (`ms_sdcpp::service().unload()`;
  that hook runs only from the studio teardown worker, so the blocking unload is allowed there).
- `text_mask_storage.rs`: reads a page's stored text-detector mask (`{idx:05}_mask.png`) with
  the `source_size` / `mask_size` its `{idx:05}_blocks.json` records — an adapter over the
  format's one reader `ms_tab_translation::text_detector::read_text_detection_page` (never a
  second parser; a mask may be stored smaller than the page). Used by the display-cache
  load and the quick text clean's disk fallback, so a scaled stored mask reaches `TextMaskModel`
  with the page's real source size, never as a source-sized mask of another image.
- `watermark_detections.rs`: `WatermarkDetections`, the tab's IN-MEMORY records of where stored
  watermark templates were found in the open chapter (one run per template: id, name and revision
  at run time, the searched `Template`, a unique run serial, frame, cell grid, chapter key, every
  copy with its stable id, page, page size, window origin and per-cell verdict, skipped pages,
  pages whose clean was not used, run time; copies are found on the clean-over-source composite). `CleaningTabState::default` creates it and hands the
  `Arc<Mutex<_>>` to the tools at construction: «Водяные знаки» writes it (detection; removal
  drops fully applied copies), any cleaning tool may read it. Never persisted: a chapter switch, a page op (the
  studio rebuilds the tab) or a restart drops it, so it needs no page-op remap. Locked only on the
  GUI thread, briefly; its `revision` moves on every change, so a reader rebuilds derived data
  (the tool's marks) after a change instead of scanning per frame.
- `watermark_removals.rs`: `WatermarkRemovals`, the tab's IN-MEMORY watermark removal layers
  (one per removed copy, keyed by `(template, run serial, copy id)`: class, parts per page,
  restored pixels, keep mask, display clean) and the last run's failures. Created beside
  `WatermarkDetections` and handed to «Водяные знаки»; same lifetime and lock rules. Written into
  the clean only by «Применить в клин» (`tools/watermark_templates/removal/`).
- `lib.rs`: module wiring and public re-export of `CleaningTabState`.

## Contracts and invariants
- The cleaning tab uses shared clean-overlay visibility from `CleanOverlaysModel`; typing
  tab visibility toggles must not change this state.
- Tool operations must not block the GUI thread. CPU-heavy or AI-backed work must use
  background jobs and report explicit errors.
- App-managed cleaning/inpaint model checks and downloads must stay inside tool worker paths
  and go through `ai_models.rs` before Python backend requests.
- Overlay edits must validate page index, dimensions, and region bounds before mutating
  shared state.
- Shared model locks must be short-lived and released before image processing or file I/O.
- Text-mask overlays are display state only until quick-clean applies explicit overlay patches.
- The «Клин» status area's message 1 mirrors the overlay LOADER: the current page's
  `PageCleanEntry` resolved in the loader's scope (`clean_status::LOADER_SCOPE`,
  `StagedOverCommitted`) is a `SizeMismatch`; it never restates the binding rule itself, and the
  scope must change together with the loader's in `src/studio/residency/loader.rs` (`loadable_clean_overlay`); message 2 is
  `NoMatchingPage` only (minus deliberately detached `*_detached` files, `clean_assign::is_detached_clean_file`), never `Unreadable`. Its body only draws; cross clicks leave through
  `CleaningDockOut::clean_status_dismiss`. With nothing to say it lays out nothing at all.
- Text-mask GPU cache eviction must not mutate `TextMaskModel`, loaded mask data, quick-clean jobs,
  or committed clean-overlay edits.
- No raw key, modifier or wheel read anywhere in this crate (see "Input"); the canvas adapters
  still called are listed there with their removal condition.
- `panel_rects` is a SAME-FRAME list, cleared once per frame after `canvas.draw`. Every floating
  surface that may swallow a tool click has to be in it, and they are all dock panels now, which is
  why their rects are carried out of the hook rather than pushed straight into the field. A rect is
  never pushed into it directly: it arrives through `PanelDockOutput::drawn_panels`, which answers
  for the MAIN window alone.
- «Лента» holds the LEFT viewport edge, «Библиотека знаков» hangs UNDER it and «Редактор области»
  under THAT. Not beside the ribbon: it is itself `ViewportEdge::Left`, so anchoring a panel to
  the ribbon's `Left` would place that panel outside the dock area and the solver's whole-chain
  translation would un-flush the ribbon. And not the other way round either — both tool panels are
  hidden for every tool but one, and a ribbon anchored to either would depend on a panel that
  usually is not there. A CHAIN rather than two children of the ribbon, because two panels sharing
  a `target` + `edge` + `align` solve to the very same rect and the model does not refuse it, so
  the second one would be buried. Dropping either for a frame is free: `remove_panel` hands a
  dropped panel's own anchor down, so a frame without the library panel gives «Редактор области»
  the ribbon's `Bottom` slot, nothing is anchored to the area editor at all, and the other panels
  land at exactly the rects they get without the tabs. Both took a fresh `PanelId` rather than a
  renumbering, so «Лента» keeps the id every canvas program tab gives it.
- Three of the seven tabs are CONDITIONAL and all three are declared on every frame, hidden
  through `.visible(..)`: the quick-clean tab follows `quick_text_mask_panel_open`, «Редактор
  области» follows the ACTIVE TOOL's `CleaningTool::wants_main_panel()` and «Библиотека знаков»
  its `CleaningTool::wants_library_panel()`, both re-asked every frame and never cached — a cached
  answer would keep the panel of the tool the app started with. Their `min_size` and
  `initial_size` are FIXED constants, not caption-derived ones, for the same reason as «Выбранный
  инструмент»: the body is opaque per-tool UI whose captions this tab cannot measure. The width of
  everything on the left chain is bounded by the ribbon's own width plus the dock gap, which is
  where «Клин» starts.
- The default dock layout is the DICTIONARY of this tab's dock tabs: a `TabId` missing from
  `cleaning_default_dock_layout` is dropped from the user's stored arrangement on every load, so
  adding a dock tab here means adding it to that builder too. It is this tab's OWN builder — every
  canvas program tab has one, there is no shared ribbon-only builder to fall back on — and
  it is registered under `AppTab::Cleaning.key()` through `StudioTab::default_dock_layout` as well; a builder
  wired in only one of the two places silently resets the stored arrangement.
  `StudioTab::default_dock_layout` (`studio_tab.rs`) returns that same `fn` item, and its crate test
  checks both the identity and that the layout names every declared dock tab.
- A dock tab body runs INSIDE `CanvasView::draw`. It edits the state its own widgets own — the
  active tool's UI mutates that tool, exactly as it did inside the tool window — but it may not
  perform, or invalidate the inputs of, anything the tab defers: the canvas' overlay edits, the job
  starters (`start_text_mask_load_job_if_needed`, `start_quick_text_clean_job`)
  and the tool switch (`activate_tool`) all need `&mut CleaningTabState` and would land
  mid-canvas-frame. Those are raised as flags on `CleaningDockOut` and run by `apply_dock_out`
  after the canvas draw returns, in the order the surfaces they came from ran them. The worker/job
  code itself never moves into a body. The same rule applies one level down, INSIDE a tool: the
  «Библиотека знаков» body may mutate the tool's own state, but anything reaching the canvas or a
  worker leaves as a request the tool's `draw_overlay_ui` runs later in the same frame.
- Anything a tab body READS is polled BEFORE `canvas.draw`, not after it: `CleaningHooks` snapshots
  the active tool index when it is built, so `ensure_active_tool_available` runs at the top of
  `CleaningTabState::draw`. Polling after the draw showed the previous frame's answer for one
  frame — a tool that had just become unavailable still drawn selected — with nothing requesting
  the correcting repaint.
- The tool buttons' captions are resolved at DRAW time from `CleaningTool::title()`, never cached in
  the tab state: a cached caption keeps the language the app started in.
- Every tab whose width is caption-driven («Инструменты клина», «Клин», «Быстрый клин найденного
  текста») derives its `min_size` — and the last two their `initial_size` too — from the captions
  they are about to draw, per frame and therefore per locale. The dock never re-measures a tab's
  WIDTH (it stores the width the panel ASKED for), so a hardcoded width is permanent, and one sized
  for Russian opens the French panel on a horizontal scrollbar.
- `quick_text_mask_panel_open` is the ONE source of truth for the quick-clean tab: it is the tab's
  `.visible(..)` and it gates the canvas' text-mask overlay, so it must never be forked into a
  second flag. The tab is DECLARED on every frame regardless — a hidden tab keeps its slot in the
  layout and only its panel is skipped, while an undeclared one would be re-seeded a fresh panel on
  the next open. Its only affordance is the «Быстрый клин найденного текста» button in «Клин»,
  which is drawn `selected` while the tab is open: the `egui::Window` it replaced had a title-bar
  ✕, and a dock tab has no close affordance by design (a tab is only ever MOVED). The same rule
  governs «Библиотека знаков», whose one source of truth lives in the TOOL
  (`CleaningTool::wants_library_panel`).
- Single-image session (a hidden scratch chapter): the crate never asks the project for its
  session kind; the root pushes `ms_models::SessionCapabilities` once
  (`CleaningTabState::set_session_capabilities`). Without `clean_scan` the tab skips the
  clean-folder status scan (`clean_status::clean_scan_should_start` — both messages point at the
  page manager, which that mode hides), and it pushes the whole value to the active tool every
  frame through `CleaningTool::set_session_capabilities` before `canvas.draw`; the tool-side
  guards are in `tools/MODULE_README.md`. Hidden features never rewrite a persisted setting. A
  file dialog that sets a starting directory must use `ProjectData::user_facing_dir` (none of
  this crate's dialogs sets one today).

## Input
The studio's `InputRouter::begin_frame` decides every key, wheel and canvas-wide drag before the
tab draws; `CleaningDrawParams::{input, input_registry}` carry the frame and the registry.
- **Declared here** (`input.rs`): tab scope — `cleaning.clean.undo` (Ctrl+Z) / `redo`
  (Ctrl+Shift+Z | Ctrl+Y), off while a legacy editor window is open. Sub scope — modes
  `cleaning.erase_mode` (Shift; not in a region selection state), `cleaning.rect_mode` (Ctrl, brush
  tools), `cleaning.select_mode` (Shift, region tools), `cleaning.stamp.rotate_mode` (R); canvas-wide
  gestures on `view.surface` — `cleaning.stroke` (LMB drag; accepts erase latest, rect at the
  press), `cleaning.pick_color` / `cleaning.stamp.set_anchor` (RMB click: a canvas-wide `Click`
  claimed and acted on at the press),
  `cleaning.region.select_rect` ([select_mode]+LMB drag | finger long-press drag),
  `…select_rect_armed` (LMB drag while a selection is expected), `cleaning.patch.drag`; axes
  `cleaning.stamp.rotate` / `rotate_coarse` (R+wheel / Shift+R+wheel, over the canvas); commands
  `cleaning.region.cancel` / `cleaning.patch.cancel` (Esc); the region frame's mode
  `cleaning.frame.marks_rect_mode` (Ctrl), gestures `cleaning.frame.{paint,erase,marks_rect}` on
  the frame body (60), `move` on the grip (70), `resize` on a handle (90), command
  `cleaning.frame.undo_stroke` (Ctrl+Z, shadows the clean undo while the frame is up). Window
  scope — `cleaning.editor.{paint,erase}` on a legacy editor window's preview. The «Водяные
  знаки» removal layers (sub scope): `cleaning.watermark.select_copy` (LMB click on
  `view.surface`, a press action), commands `cleaning.watermark.removal_undo` (Ctrl+Z) /
  `removal_redo` (Ctrl+Shift+Z | Ctrl+Y), which shadow the clean undo / redo ONLY while their
  contexts say the local history can step. Brush size is the
  shared `brush.*` set of `ms_tools::mask_brush` (one owner: `MaskBrush::apply_input`).
- **Contexts** (`StudioTab::input_contexts`): the canvas's (none: it edits no bubbles), then the
  active tool's
  (`CleaningTool::input_contexts`): `cleaning.tool.brush` + `cleaning.tool.zamazka` /
  `cleaning.tool.stamp`, `cleaning.tool.patch`, `cleaning.region.select` (+ `cleaning.region.armed`),
  `cleaning.region_frame`, `cleaning.editor_window`, `cleaning.watermark.removal` (the removal
  select state; its brush state publishes `cleaning.tool.brush`), `cleaning.watermark.removal_undo`
  / `_redo` (the local history can step), and `brush.active` while a brush takes the size
  actions. The canvas owners (`input::CANVAS_OWNER_CONTEXTS`) form one exclusive group (and
  zamazka / stamp another; the region frame and the removal undo a third), so equal bindings of
  different tools are no conflict; a tool publishes at most one owner (`studio_tab.rs` test).
- **Order in `draw`**: history commands and the active tool's `apply_input` before
  `canvas.draw`; the stroke driver (`canvas_input.rs`) after it; the tool's `draw_overlay_ui`
  gets the frame for the region frame (targeted gestures through `gesture_for` on its own
  `Response`s) and the legacy window (which publishes its own `ViewSurface`, so the shared
  `view.*` zoom aims at it while the pointer is over it).
- **Occlusion** is the router's: the stroke driver and the tool cursor act only while the pointer
  is on the canvas view (dock panels, the frame's `Area`, windows and popups are not) and not over
  a canvas scrollbar.
- **Hints** name the current bindings (`CleaningLabels`, pushed to the active tool every frame
  through `CleaningTool::set_input_labels`); no locale string of this crate spells a binding.
- **No canvas adapters**: stroke points are screen positions, and the canvas itself locks its zoom
  and wheel scrolling while any claim of ours runs on its view and keeps its capture `Area` down
  while `view.pan` is held (Space+drag pans; the stroke driver ignores claims meanwhile). The
  canvas scrollbars are view-surface holes, so they stay draggable with a brush tool active.
- **A claim that vanishes** without a `Finished` frame the driver saw (`canvas_input.rs`): a paint
  stroke (`cleaning.stroke`) is committed once; a region or patch selection is cancelled (no
  region load, no patch from a half gesture).
- **Widget-owned, not bindings**: text editing in the prompts, the «Сравнить» press-and-hold
  button of the frame, the `ViewportColorSelector` eyedropper (`ms-widgets` cannot see `ms-input`;
  its LMB-sample / RMB-or-Esc-cancel stays inside the widget), slider wheels.

## Editing map
- To change top-level cleaning UI, history, or quick-clean orchestration,
  edit `tab.rs`.
- To change which dock tabs this program tab declares or how big they start, edit
  `CleaningHooks::draw_canvas_overlay_top_left` in `tab.rs`; where their panels sit by default is
  `cleaning_default_dock_layout` in the same file, and both places have to agree. The «Лента» tab's
  own content, sizes, title and declaration (`canvas::declare_ribbon_tab`) live in `crates/ms-canvas/src/`.
- To change what a dock tab SHOWS, edit `draw_clean_tab_body` / `draw_tools_tab_body` /
  `draw_active_tool_tab_body` / `draw_quick_clean_tab_body` / `draw_area_editor_tab_body` /
  `draw_watermark_library_tab_body` in
  `tab.rs`; to change what a click
  there DOES, add a field to `CleaningDockOut` and apply it in `apply_dock_out`.
- To change how the tool buttons are laid out or how narrow the tool panel may get, edit
  `draw_tool_button_rows` (rows wrap automatically; a caption never wraps) and the pair
  `cleaning_tool_button_width` / `cleaning_tools_tab_min_width`.
- To change quick text-clean pixel classification, mask evolution (grow/shrink), candidate
  selection, bubble-interior clipping, or conditional padding, edit `autoclean.rs`; keep
  worker/job coordination, mask resize, and detector-box source->page scaling
  (`scale_blocks_source_to_page`) in `tab.rs`. The engine core must stay GUI-free; only the
  `autoclean_page` boundary and `paint_patch_from_mask` may touch egui.
- To change what the «Клин» status area reports, when it rescans, or how a message looks, edit
  `clean_status.rs`; the classification of a clean file itself belongs to `ms_models::clean_assign`.
- To change a binding default, add an action or a context, edit `input.rs` (ids are persisted
  user bindings and must never be renamed); how a claimed canvas drag reaches the tool is
  `canvas_input.rs`; GPU eviction or any other studio-root hook is `studio_tab.rs`.
- To change brush, stamp, inpaint, or fill behavior, edit the relevant file under `tools/`.
- To change the watermark template session (picks, build / extension, result, save, the marks it
  paints on pages), the «Найти в главе» detection or the removal layers, edit
  `tools/watermark_templates/` (removal: its `removal/` subdirectory; its
  `MODULE_README.md` maps the files); the per-page paint hook it uses is
  `draw_active_tool_page_marks` in `tab.rs`, the scrollbar one `active_tool_scrollbar_marks` +
  `tool_scroll_mark` there; what a detection record holds is `watermark_detections.rs`, what a
  removal layer holds `watermark_removals.rs`.
- To change text-mask loading or tiled mask drawing, start in `tab.rs` (the stored-file reader is
  `text_mask_storage.rs`) and check `TextMaskModel` contracts in `crates/ms-models/src/`.
- Tile size, upload and paint rules of the text-mask overlay, the scratch preview and every tool
  image belong to `ms_widgets::tiled_image`; here only what is uploaded (tile pixels, sampling) and
  when — for the tools through `tools/tiled_layer.rs`.
- To change committed overlay mutation/history semantics, use `CanvasView` overlay APIs and
  `CleanOverlaysModel`; do not mutate shared overlay storage directly from tools.
