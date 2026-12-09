# Module: crates/ms-tab-cleaning/src/tools/region_edit_v2

## Purpose
The reusable on-canvas region-editing framework of the cleaning tab, and the GENERIC host tool
built on it. The framework replaces the detached region-editor window flow (not
`RegionEditToolBase` itself, which stays untouched) with a selection FRAME drawn over the page
strip: eight resize handles, a drag strip above it, a colour marks layer, N mask layers over it,
a processed-result layer inside it, a button row plus a status line below it (the frame size in
pixels right-aligned in the status row), and a generation-variant switcher between the two while
the host holds several results. The host (`RegionEditHost`) turns that frame plus a catalog of
AI engines (`AiEngine`) into a whole `CleaningTool`: it loads the source region, runs the
selected engine, fills a mask layer from a backend detector and merges a result into the clean
overlay. A consumer tool is only a `HostSpec` — id, title, egui id salts, log tag, engine catalog
and its «Постобработка» settings file (`PostprocessStoreSpec`) — beside this directory
(`../ai_editor/` and `../ai_api_editor/`).
Design and the decisions behind every rule here: `dev-docs/region_edit_v2_plan.md`.

## Architecture
Five framework layers, separated so almost everything is testable without a window, and the host
on top of them:

```
geometry.rs        pure maths      size constraints, hitbox, viewport clamp, page transition, arrow
layers.rs          pixels          MaskStack (N L8 layers + the RGBA marks layer, one undo history) and ResultLayer, all shown as GPU tiles
input.rs           hit geometry    handle rects, and the move/resize maths a drag performs
render.rs          paint only      strokes, handles, chrome plates, status text, off-screen arrow
frame.rs           the pass        RegionFrame: state, the per-frame pass, the reported intent
engine.rs          the contract    AiEngine + run request/poll; the one size-violation wording; the variant count row
engine_settings.rs engine helper   the settings save gate shared by every hosted engine
engine_settings_file.rs  engine helper   an engine's settings file: read/quarantine, atomic write, SettingsSaver
host.rs            the tool        HostSpec, RegionEditHost: run, mask generation, apply, tests
host_panels.rs     the panels      the host's compact panel and its half of the main panel
postprocess.rs     host helper     a raw answer's capture and its latest-wins post-process worker
postprocess_store.rs   host helper the tool's ONE live «Постобработка» settings, their file, the legacy migration
postprocess_section.rs host panel  the «Постобработка» section under the engine's parameters, its attention (open, scroll, flash)
variants.rs        host helper     the generation variants: store, step model, run sequence, count and seed rules, budget, action resolver
```

Dependency direction: the framework files know nothing of the host; `host*.rs`, `engine.rs` and
`engine_settings*.rs` know nothing of any consumer tool or engine — a consumer depends on them,
never the reverse.

The authoritative frame state is `(page_idx, rect_px: OverlayRectPx)` in SOURCE PAGE PIXELS. The
screen rectangle is re-derived every frame from `CanvasView::page_scene_rect` and
`CanvasView::zoom()` and never stored as truth, so the page-pixel footprint is stable across zoom
and scroll.

One pass per frame (`RegionFrame::update`), run by the host from `CleaningTool::draw_overlay_ui` —
the only hook that owns the context, the canvas and the project at once:

1. `usable_viewport_for(hitbox, canvas.visible_scene_rect(), panel_rects)` — dock panels cut out
   RELATIVE to the current hitbox (an unplaced frame passes the viewport as its own hitbox).
2. Place the frame if it has none yet (centred on the current page).
3. Free frame only: `choose_page` may re-anchor it, then `keep_in_view_delta` clamps it and the
   correction is written back into `rect_px`.
4. If the hitbox left the viewport entirely, paint the off-screen arrow and stop.
5. Otherwise one `egui::Area` sized to the HITBOX senses the strip, the handles, the body and the
   chrome, applies what they did, and paints the result at the rectangle it settled on.

## Files and submodules
- `geometry.rs`: every rule that is maths; GUI-free. The ONE owner of what a legal frame size is
  (`FrameConstraints` / `AspectLimit` data; `check_size`, `upscale_factor_for`, `snap_size`).
- `size_oracle.rs`: TEST ONLY — a frozen copy of the original four size rules and the sweep
  `assert_equivalent_to_legacy`; permanent, never refactored with `geometry.rs`.
- `layers.rs`: `MaskLayerSpec`, `MaskStack` (mask layers, the marks layer, one undo history),
  `hollow_rect_boxes`, `ResultLayer` with `Lineage` / `ResultPatch`; each layer's GPU side is a
  `ms_widgets::tiled_image::TiledImage` (through the shared `../tiled_layer.rs` `TiledLayer`). No brush size policy.
- `input.rs`: `HandleKind`, handle hit rects and arcs, `moved_rect_px` / `resized_rect_px`; every
  drag is measured from an anchor captured on `drag_started`.
- `render.rs`: local chrome colours and every paint call (state colours are `ms_theme::canvas`
  tokens); registers no hitbox, ever.
- `frame.rs`: `RegionFrame` and the per-frame pass; lock, visual, buttons, paint target, the two
  brushes, the marks colour and the Ctrl+drag marks rectangle.
- `engine.rs`: the `AiEngine` trait and its request / poll / marks / context types,
  `violation_text` (the ONE `SizeViolation` sentence), `region_size_refusal` (the engines' run-path
  re-check) and `mask_for_run` (the ONE working-mode rule of a "you MAY change it" mask, re-exported
  through `ai_editor/engines/shared`). Mask generation is deliberately absent from the trait.
- `engine_settings.rs`: `settings_save_due`, the ONE save gate every engine's saver consults.
- `engine_settings_file.rs`: the shared file half of every engine's settings (both consumer tools):
  quarantining read, atomic write, debounced `SettingsSaver`, teardown flush, and the crate's ONE
  test-process latch `user_data_suppressed_by_tests`.
- `host.rs`: `HostSpec`, `RegionEditHost` (`RegionEditHost::new(&'static HostSpec)`), the run and
  mask-generation pipelines, `check_result_fits` (D7), `ApplyError` / `CaptureError`, and the host's
  tests over a test spec of recording engines.
- `host_panels.rs`: the host's panel bodies (picker, brush, layers, mask generation and actions,
  host actions); split from `host.rs` for size only, hence its `pub(super)` fields.
- `postprocess.rs`: `RunCapture` and `PendingRaw`, the latest-wins worker that derives a raw
  answer's shown result; only the host uses it.
- `postprocess_store.rs`: `PostprocessStoreSpec` and `PostprocessStore`, the tool's ONE live
  `PostprocessSettings`, its file and the one-time legacy migration.
- `postprocess_section.rs`: `draw_postprocess_section`, `RegionEditHost::draw_postprocess`, and the
  GUI-free `PostprocessAttention` with its `flash_intensity` curve.
- `variants.rs`: the generation variants and the run sequence (store, step model, budget,
  `resolve_actions`).
- `mod.rs`: submodule declarations; no flattening re-exports.

## Contracts and invariants
Each rule is stated in full in the header of the file named.
- **The lock is derived, never assigned**, and a gesture in flight locks the frame too
  (`frame.rs`). A locked frame is not moved, resized or kept in view.
- **Size rules have ONE owner, `geometry.rs`**; consumers declare data. Dock panels are cut per
  axis relative to the hitbox, and the keep-in-view correction truncates toward zero
  (`geometry.rs`).
- **The frame applies nothing**: it reports `FrameOutcome`; the tool applies with
  `&mut CanvasView` and refuses a result whose size differs from `rect_px`.
- **The consumer's shape is PUSHED in and never resizes the frame** (`set_constraints`,
  `set_mask_layers`, `set_allows_empty_mask`; `frame.rs`).
- **The frame is never the only way to resolve a pending result**: the main panel repeats
  «Применить» / «Отменить» and the variant switcher, never «Сравнить» / «Скрыть рамку» (`frame.rs`).
- **The host never publishes `cleaning.editor_window`** (it would switch off the clean-overlay
  undo for the whole session); it publishes `cleaning.region_frame` + `brush.active` (D5).
- **The `Area` is sized to the hitbox, never to the viewport** (a viewport-sized area kills canvas
  wheel scrolling) and sits on `Order::Middle`, below the dock panels on `Order::Foreground`.
- **Fingers: the body pans, the chrome stays operable** — the area is a touch capture layer and
  the chrome is published as touch holes (`geometry::chrome_touch_holes`); the host declares no
  touch alternative.
- **Hover and drags go through a `Response`, gestures through `InputFrame::gesture_for`**
  (`cleaning.frame.{paint,erase,marks_rect}` / `move` / `resize`, chord held at the press); never
  a raw key, modifier or pointer-in-rect test (`egui-docs/06-overlays.md` §5).
- **Reuse, never copy**: pointer-to-pixel and overlay-chunk conversions come from `tools/base.rs`
  (`pub(super)`); brush radius policy from `ms_tools::MaskBrush`.
- **A mask that did not come from the brush enters through `MaskStack::set_active_from_alpha`**;
  «Заполнить обведённое» is `fill_enclosed_in_active` over `ms_raster::fill_enclosed` (`layers.rs`).
- **No frame-sized texture**: a frame may be page-tall (LaMa / SDXL set no `max_side`), so masks,
  marks and the result are uploaded as tiles of `EDIT_TILE_SIDE` capped at `max_texture_side`
  through the one owner `ms_widgets::tiled_image`; a brush stroke or a result patch uploads only
  `dirty ∩ tile` per touched resident tile (`TiledImage::patch`). A tiling error is logged once
  per layer geometry by the owner's latch (`TiledImage::sync_logged` / `patch_logged`) and that
  layer draws nothing (`layers.rs`).
- **The marks layer is annotation, not a mask layer**, sharing one ordered undo history with the
  masks (`layers.rs`); the marks brush value is a diameter (`frame.rs`).
- Every `t!` key of the framework lives under `cleaning.region_frame.*`; the host's own under
  `cleaning.tools.area_editor.*` (full list in the `host.rs` header).

## Editing map
- What a size must satisfy, the clamp, a page change: `geometry.rs` (unit-tested; add the test
  with the rule). A NEW size rule also needs its sentence in `violation_text` (`engine.rs`) and in
  `constraint_lines` (`host_panels.rs`), keys under `cleaning.tools.area_editor.*`; leave
  `size_oracle.rs` alone.
- What a handle drag does: `resized_rect_px` in `input.rs`. Handle size and grab area:
  `HANDLE_RADIUS`, `handle_hit_rects`, `handle_arc` in `input.rs` (they agree by construction).
- A chrome colour, plate, grip or arrow: `render.rs`; state colours: `crates/ms-theme/src/canvas.rs`.
- The variant switcher's look: `variant_row_layout`, `variant_combo`, `sense_variant_row` in
  `frame.rs`, `draw_variant_switcher` in `host_panels.rs`. Which actions of one frame win:
  `resolve_actions` (`variants.rs`). The budget: `next_run_bytes` / `run_fits_budget` there, tiers
  in `ms-memory`. The sequence: `RunSequence` there, `advance_sequence` / `land_variant` /
  `end_run` in `host.rs`; the count row `draw_variant_count` (`engine.rs`); the seed rule
  `pinned_variant_seed`.
- The lock rules, button enablement, status line, pass order: `frame.rs` (`sense_buttons` for slot
  order and captions; `CHROME_MIN_W` and its caption test when a slot is added; «Скрыть рамку» is
  gated on `chrome_hidden` in `pass`, `draw_rows`, `paint_contents`).
- How a mask layer or the marks layer stores, previews or uploads pixels, or how the undo history
  is bounded: `layers.rs`.
- The marks gestures: `sense_mask_painting`, `commit_marks_rect`, `paint_brush_cursor`,
  `set_paint_target` (`frame.rs`); rectangle geometry `hollow_rect_boxes` (`layers.rs`).
- How marks reach an engine: `prepare_run_marks` / `reconcile_marks_mode` (`host.rs`), the types
  in `engine.rs`, the controls in `host_panels.rs`; what a parameter body learns of them:
  `ParametersCtx` / `ParametersRequest` (`engine.rs`), `parameters_ctx` /
  `apply_parameters_request` (`host_panels.rs`).
- A mask from somewhere other than the brush: `set_active_from_alpha` (`layers.rs`).
  «Заполнить обведённое»: `fill_enclosed_in_active` (`layers.rs`), `fill_enclosed_block_reason` /
  `fill_enclosed_in_frame` (`host.rs`), the button in `draw_mask_generation` (`host_panels.rs`);
  what counts as enclosed is `ms_raster::fill_enclosed`.
- A consumer's own tests reach a placed frame through `place_for_test` (`frame.rs`).
- What a consumer may declare about a layer, or how a consumer switch re-shapes the frame:
  `MaskLayerSpec` (`layers.rs`) and the three setters in `frame.rs`. WHEN an engine switch is
  allowed: `switch_refusal` / `engine_switch_refusal` in `host.rs` only.
- To add an AI tool: a directory beside this one with a `static HostSpec` (unique `tool_id`,
  title key, pair of id salts, log tag, its own `PostprocessStoreSpec`) and an engine catalog;
  expose `RegionEditHost::new(&SPEC)` and register it in `../../tab.rs`. No tool-specific state
  here. Worked examples: `../ai_editor/` (local engines) and `../ai_api_editor/` (one cloud engine).
- A region tool that is NOT an engine host drives `RegionFrame` from its own
  `CleaningTool::draw_overlay_ui`, as `host.rs` does.
- Post-process settings' file, migration or saving: `postprocess_store.rs`; the section's chrome
  or placement: `postprocess_section.rs`; when it is shown: `postprocess_section_shown`
  (`host.rs`); its dials and texts: `ms-region-postprocess`; the "look here" after a generation:
  `PostprocessAttention` / `flash_intensity`, armed in `land_variant`, cleared in
  `discard_results`; its colour `ms_theme::status::ATTENTION_FLASH_FILL`.
- The host's run path: `start_run`, `poll_region_load`, `hand_region_to_engine`, `poll_engine`,
  `accept_result` (`host.rs`), one pipeline in that order; a raw answer continues in
  `accept_raw_result`, `request_postprocess`, `poll_postprocess`; the worker is `postprocess.rs`,
  the pixels `ms-region-postprocess`.
- The mask-generation path: `start_mask_generation`, `start_mask_detection`,
  `poll_mask_generation`, `accept_generated_mask` (`host.rs`); a SOURCE, a requirement rule, the
  detection call or the shared controls: `../mask_generation.rs`, never here.
- What the compact panel offers or the main panel shows under the engine: `host_panels.rs`; where
  the main panel SITS: `cleaning_default_dock_layout` in `../../tab.rs`.
- What the host may ASK of an engine: `engine.rs`, recorded in `dev-docs/region_edit_v2_plan.md`
  §13.3. How a size violation is worded: `violation_text` (`engine.rs`), the one owner.
- An engine, its size requirements or its mask layers: the consumer's `engines/`
  (`constraints()` / `mask_layers()`); the host only forwards them.

## The generic host (`host.rs`, `host_panels.rs`)
The split of duties is fixed: an ENGINE owns its parameters, its settings file, its wire
protocol, its worker threads and its OWN progress bar (no shared progress vocabulary — design
§13.2 D13); the HOST owns the rectangle, the mask stack, the source region, mask GENERATION into
that stack, the pending result, the variants, the «Постобработка» settings and the apply path, and
learns only Running / Done / DoneRaw / Failed. The host also decides WHERE the engine's parts are
drawn (§13.3 pinned-panel amendment).

```
CleaningTool::draw_ui           compact panel: engine picker, mask/marks switch, brush and marks
                                colour, mask layer, mask generation, mask actions, marks mode
CleaningTool::draw_main_panel_top     «Редактор области», pinned top: engine.draw_progress
CleaningTool::draw_main_panel         «Редактор области», scrolled: engine.draw_parameters(ParametersCtx)
                                      -> ParametersRequest applied, then
                                      (LAST, bottom-docked) the host's «Постобработка» while shown
CleaningTool::draw_main_panel_bottom  «Редактор области», pinned bottom: host actions
                                      (draw_host_actions), then engine.draw_run_options(RunOptionsCtx)
CleaningTool::draw_overlay_ui   the per-frame pass (order below), the run, the generation, the apply
CleaningTool::input_contexts    `cleaning.region_frame` + `brush.active`
CleaningTool::apply_input       the shared brush actions on the active brush, the stroke undo
```
Both pinned parts stay visible however far the parameters scroll; the dock keeps the solved
height and only the scroll viewport shrinks (`ms_widgets::panel_dock`, «Pinned sections»). An
engine draws progress ONLY in `draw_progress` (nothing while idle) and only per-run options in
`draw_run_options`.

`draw_overlay_ui` is the whole per-frame pass and its ORDER is load-bearing:

0. `PostprocessStore::poll`: a landed settings load is applied and the saver runs, so the request
   below sees this frame's settings;
1. `push_engine_rules`, `push_variant_budget`, `request_postprocess`, `set_variant_row`: re-read
   `allows_empty_mask()`, `constraints()` and `marks_support()` from the engine (it may derive them
   from a parameter changed in this frame's panel body, which ran earlier inside
   `CanvasView::draw`; a stale copy blocks or allows a run wrongly, §13.5), push the eyedropper's
   claim on the click, point the post-process worker and set the settling flag BEFORE the pass (an
   apply in the frame of a settings change is dropped, never merged with the previous settings'
   image), and fix the variant row so one pass lays out hitbox, rows and touch holes from one answer;
2. `RegionFrame::update` settles the rectangle and reports a `FrameOutcome`;
3. push `set_backend_available` / `set_torch_available` / `set_region` — after the pass, so the
   rectangle is THIS frame's; `geometry_settled` = `!drag_active()` read after the pass;
4. act on the outcome: clear mask (re-checked against the lock), then `resolve_actions` decides
   cancel, pick, apply and process, in that order; last the queued mask generation (`cancel_work`
   clears that flag, so cancel + generate in one frame resolve as the cancel);
5. `poll_region_load()`, `poll_mask_generation(ctx)`, `poll_engine(ctx)`, then
   `poll_postprocess(ctx)` (a raw answer that landed in this poll starts its derivation now).

```
«Обработать» -> start_run()             capture the clean-overlay chunk, send a RegionLoadRequest
             -> poll_region_load()      the loader worker answers -> hand_region_to_engine()
             -> AiEngine::start()       the engine's own worker runs the model
             -> poll_engine() each frame -> Done -> accept_result() -> ResultLayer
                                         -> DoneRaw -> accept_raw_result() -> PendingRaw (worker)
             -> request_postprocess() / poll_postprocess() each frame: first derivation ->
                                         ResultLayer, later ones replace its pixels in place
«Сгенерировать маску» -> start_mask_generation() -> poll_region_load() (purpose MaskGeneration)
             -> start_mask_detection() -> poll_mask_generation() -> accept_generated_mask()
«Заполнить обведённое» -> fill_enclosed_in_frame() (from the panel, at once)
             -> MaskStack::fill_enclosed_in_active() -> ms_raster::fill_enclosed
```

The source region is the SOURCE PAGE crop composited with the current clean overlay (D14), from
`base.rs::spawn_region_loader_thread`, reused rather than copied (D10); each host instance owns
one such worker and sends `None` and joins it on drop.

Host contracts are stated in full in the file headers: spec uniqueness, what is pushed when, the
marks mode and its packaging, D7 apply checks, the D15 switch rule, runtime gating, mask
generation, stale loads, error reporting and the bounded GUI-thread work in `host.rs`; the raw
answer and its live re-derivation in `postprocess.rs`; the one live «Постобработка» value per
tool in `postprocess_store.rs`; its attention in `postprocess_section.rs`; variants, sequences,
the budget and the two meanings of «Отменить» in `variants.rs`.
