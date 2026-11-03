# Module: crates/ms-tab-cleaning/src/tools/region_edit_v2

## Purpose
The reusable on-canvas region-editing framework of the cleaning tab, and the GENERIC host tool
built on it. The framework replaces the detached region-editor window flow (not
`RegionEditToolBase` itself, which stays untouched) with a selection FRAME drawn over the page
strip: eight resize handles, a drag strip above it, a colour marks layer, N mask layers over it and a processed-result layer
inside it, and a button row plus a status line below it (the frame size in pixels, e.g. `512x512`, right-aligned in the same row; the status text is elided before it), with a generation-variant switcher between the two while the host holds several results. The host (`RegionEditHost`) turns that
frame plus a catalog of AI engines (`AiEngine`) into a whole `CleaningTool`: it loads the source
region, runs the selected engine, fills a mask layer from a backend detector and merges a result
into the clean overlay. A consumer tool is only a `HostSpec` — id, title, egui id salts, log tag,
engine catalog and its «Постобработка» settings file (`PostprocessStoreSpec`) — beside this
directory (`../ai_editor/` and `../ai_api_editor/`).
Design and the decisions behind every rule here: `dev-docs/region_edit_v2_plan.md`.

## Architecture
Five framework layers, deliberately separated so that almost everything is testable without a
window, and the host on top of them:

```
geometry.rs        pure maths      size constraints, hitbox, viewport clamp, page transition, arrow
layers.rs          pixels          MaskStack (N L8 layers + the RGBA marks layer, one undo history) and ResultLayer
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

The authoritative frame state is `(page_idx, rect_px: OverlayRectPx)` in SOURCE PAGE PIXELS.
The screen rectangle is re-derived every frame from `CanvasView::page_scene_rect` and
`CanvasView::zoom()` and is never stored as truth, which is what makes the frame's page-pixel
footprint stable across zoom and scroll.

One pass per frame, run by the host tool from `CleaningTool::draw_overlay_ui` — the only hook
that owns the context, the canvas and the project at once:

1. `usable_viewport_for(hitbox, canvas.visible_scene_rect(), panel_rects)` — the dock panels are
   cut out RELATIVE to the frame's current hitbox (see the contract below). Before the frame has
   been placed there is no hitbox yet, so the placement step passes the viewport as its own
   hitbox.
2. Place the frame if it has none yet (centred on the current page).
3. Free frame only: `choose_page` may re-anchor it, then `keep_in_view_delta` clamps it and the
   correction is written back into `rect_px`.
4. If the hitbox left the viewport entirely, paint the off-screen arrow and stop.
5. Otherwise one `egui::Area` sized to the HITBOX senses the strip, the handles, the body and
   the chrome, applies what they did, and paints the result at the rectangle it settled on.

## Files and submodules
- `geometry.rs`: every rule of the design that is maths. GUI-free; uses `Rect`/`Pos2`/`Vec2` as
  plain geometry only and must never touch `Ui`, `Context`, `Painter` or a texture. The ONE
  owner of what a legal frame size is: `FrameConstraints` / `AspectLimit` (the data),
  `check_size`, `upscale_factor_for` and `snap_size` (the semantics).
- `size_oracle.rs`: TEST ONLY. A frozen copy of the size rules from before the extended rules
  existed, and the sweep `assert_equivalent_to_legacy`; permanent, never refactored with
  `geometry.rs`.
- `layers.rs`: `MaskLayerSpec` (what a consumer declares about one layer: its tint and the
  catalog key of its name), `MaskStack` (per-layer L8 buffer, O(1) set-pixel counter, tinted
  preview, partial texture upload; the straight-alpha RGBA marks layer; ONE per-stroke undo
  history over both), `hollow_rect_boxes` (the pixel boxes of a marks rectangle) and
  `ResultLayer` with `Lineage` / `ResultPatch` (a patch upload is trusted only within one
  lineage, after the texture exists, and only when it fits). The disc and the segment walk are one rasterizer shared by masks and marks;
  only the `Disc` differs (masks: a radius disc, `2r + 1` px wide like `MaskBrush`; marks: a
  diameter disc, exactly the size wide). No brush size policy lives here.
- `input.rs`: `HandleKind`, the handle hit rects and arcs, and `moved_rect_px` /
  `resized_rect_px`. Every drag is measured from an anchor captured on `drag_started`, never
  accumulated per frame.
- `render.rs`: the local chrome colour constants and every paint call; the state colours
  (backing ring, refused red, occupied green) are `ms_theme::canvas` tokens. Registers no hitbox, ever.
- `frame.rs`: `RegionFrame` and the per-frame pass; `FrameLock`, `FrameVisual`, `FrameHost`,
  `FrameOutcome`, `FrameButtons`, `PaintTarget` (mask or marks), the two brushes, the marks
  colour and the Ctrl+drag marks rectangle.
- `engine.rs`: the `AiEngine` trait (`EngineSection`, `EngineRunRequest`, `EnginePoll`,
  `MaskLayerSpec` re-exported from `layers`, `MarksMode` / `MarksSupport` / `RunMarks`,
  `RunOptionsCtx`, `ParametersCtx` / `ParametersRequest` and the pure `composite_marks_over`), plus `violation_text` — the ONE mapping from a
  `SizeViolation` to its sentence — and `region_size_refusal`, the engines' run-path size
  re-check built on it, and `mask_for_run` — the ONE working-mode rule of an engine whose mask
  means "you MAY change what is under it" (painted -> verbatim; empty -> a solid mask and
  `whole_region`), re-exported to the local engines through `ai_editor/engines/shared`. Mask
  generation is deliberately ABSENT from the trait: it is the host's.
- `engine_settings.rs`: pure, engine-agnostic helpers for an engine's own settings file —
  `settings_save_due(dirty, settings_loaded, save_in_flight)`, the ONE save gate every engine's
  `poll` saver consults. Each engine still owns its document, path and IO; add a rule here only
  when it is the same for every engine, never a copy in an engine.
- `engine_settings_file.rs`: the shared file half of every engine's settings (both consumer
  tools: `ai_editor/engines/*` through `shared`'s re-export, and `ai_api_editor/`):
  `read_settings_file` (missing -> first run; damaged -> moved aside to the first free
  `<stem>.malformed-<unix_secs>[-<n>].json`, reserved with `create_new`; unreadable or
  unquarantinable -> saving BLOCKED), `write_settings_json` (atomic through `ms_atomic_file` with
  `unique_temp`: a sibling temp `.<name>.<pid>.<n>.tmp`, synced, renamed over the file; typed
  `SettingsWriteError`),
  `SettingsSaver` + `SaveGate` (one writer, never before the load, never while blocked; a change
  is written only after `SETTINGS_SAVE_DEBOUNCE` = 700 ms of quiet, detected BY VALUE so the
  settings type is `PartialEq`; `wake_after(now)` says when the engine must be polled again; a
  failed write restores `dirty` and retries after `save_retry_delay`: 2 s doubling to 60 s).
  Teardown: `flush_blocking` writes the owed value synchronously on the studio teardown worker
  (reached through `AiEngine::flush_settings_blocking`, `CleaningTool::flush_settings_blocking`
  and the tab's `StudioTab::flush_debounced_stores_blocking`), waiting at most 5 s for a write
  in flight; a saver dropped while still owing a value (no teardown flush ran, or it gave up on
  that write) flushes it on a detached worker as a last resort. An engine's product writer
  writes nothing in a test build.
- `host.rs`: `HostSpec`, `RegionEditHost` (the `CleaningTool` impl, built by
  `RegionEditHost::new(&'static HostSpec)`), the run and mask-generation pipelines, the D7 size
  check `check_result_fits`, `ApplyError` / `CaptureError`, and the host's tests (over a test
  spec of recording engines).
- `postprocess.rs`: `RunCapture` (the unmarked region, and the marked one the model was sent in
  overlay-marks mode) and `PendingRaw` — ONE `ms_thread` worker per pending raw result that owns an
  `ms_region_postprocess::RegionPostprocessor`, converts to RGB on the worker, renders the newest
  requested settings straight into a copy of the original's `Color32` pixels
  (`render_masked_into`; latest-wins: the worker drains its queue, `poll` drops older answers),
  cuts the run mask's bounding box out as a `ResultPatch`, and wakes the GUI
  (`request_repaint_of` the viewport captured at `start`) after every answer and on exit — the
  host never polls on a timer. It logs the first derivation at INFO, later ones to the trace log
  (`ms_log::trace_log!`), failures as warnings; `PostprocessFailure` is its technical error.
  Split from `host.rs` for size; only the host uses it.
- `postprocess_store.rs`: `PostprocessStoreSpec` (what a consumer declares: its file, the legacy
  engine files adopted once, the section's frozen salt, a log label) and `PostprocessStore`, the
  tool's ONE live `PostprocessSettings` — every raw variant follows it, whichever engine produced
  it. The load runs on a worker through `read_settings_file` (damaged -> moved aside, unreadable
  -> saving blocked); a MISSING file adopts the first legacy file whose post-process keys,
  normalized, differ from the defaults (`adopt_legacy`, read-only: a legacy file is never moved,
  quarantined or written) and the host's file is written at once (`write_back`, also after a
  move-aside), so the migration runs once. Saving is the shared `SettingsSaver` over
  `PostprocessDocument` (the frozen keys flattened, a `version`, the path serde-skipped because
  the saver's write is a bare `fn`); an edit made before the load landed wins and is written to
  the resolved path. Never written in a test process (`cfg!(test)` OR the sticky latch armed by
  `suppress_postprocess_persistence_for_tests`, re-exported by the crate root).
- `postprocess_section.rs`: `draw_postprocess_section` (the region-editor section chrome via
  `RegionEditToolBase::draw_region_editor_collapsible_section_with`, the store's notice line,
  the body `ms_region_postprocess::draw_postprocess_body`, inside `elastic::bottom_aligned`,
  collapsed by default) and `RegionEditHost::draw_postprocess`, which hands an edit to the store;
  `PostprocessAttention` (GUI-free state machine, unit-tested) with the pure `flash_intensity`
  curve, driven one step per drawn frame by `draw_postprocess_section`.
- `host_panels.rs`: `impl RegionEditHost` panel bodies — engine picker, brush, layer picker, mask
  generation, mask actions and summary, and the host actions under the engine's parameters. Split
  from `host.rs` for size only; the fields it reads are `pub(super)` for that reason.
- `mod.rs`: submodule declarations. No flattening re-exports.

## Contracts and invariants
- **The lock is derived, never assigned.** `Processing` > `ResultPending` > `MaskPainted` >
  `Free`. A locked frame cannot be moved, cannot be resized, and is NOT kept in view — it
  scrolls away and grows an arrow. This is what makes `MaskStack::resize` free to clear: a
  resize can never reach a stack that holds work.
- **A gesture in flight locks the frame too.** A paint or erase stroke whose button is still
  down derives `MaskPainted` even when the mask is empty, and `drag_active()` reports it. Both
  exist because erasing the last painted pixel mid-stroke would otherwise free the frame
  BEFORE the button is released, and the page transition, the keep-in-view clamp and the
  resize a page change performs would then run under the live stroke and throw its undo
  snapshot away. A move/resize drag keeps the keep-in-view clamp on purpose — that clamp IS
  "manual dragging stops at the viewport border" — and never coexists with a stroke.
- **A dock panel is cut from the viewport RELATIVE to the hitbox, per axis.** A cut is a
  full-width or full-height band, so it may only be charged to a panel that could actually hide
  the frame: a panel sharing neither the hitbox's columns nor its rows costs nothing, one sharing
  exactly one axis is cut from the edge it lies on, and one genuinely over the hitbox is cut from
  the edge that removes the LEAST AREA (`slab × viewport height` against `slab × viewport width`).
  Choosing by smallest SLAB instead is the defect this rule replaced: a right-docked panel that
  starts near the top of the viewport had a top slab shorter than its right slab, so it cut a
  full-width band and the frame could not be dragged above the panel's bottom edge. The cut set
  therefore depends on where the frame is and can change after a correction; that converges rather
  than oscillating, because a correction only pushes the hitbox AWAY from the edge that cut it and
  the clamp never pulls it back when a cut disappears (`geometry.rs`, the fixed-point test).
- **The keep-in-view correction is truncated toward zero.** Rounding it to the nearest page
  pixel overshoots, and at exactly half a pixel the frame alternates between two origins every
  frame; a sub-pixel residual overhang is tolerated instead, and tolerating it is what makes
  the clamp terminate. Drag deltas still round to nearest — the two live in separate functions
  in `input.rs`.
- **The handles live entirely OUTSIDE the frame.** Each of the eight is the part of a
  `HANDLE_RADIUS` disc that falls outside the frame — a half disc on a side midpoint, a
  three-quarter disc on a corner — and its hit rectangles cover exactly that and nothing more.
  The interior belongs to mask painting: a handle centred on the border reached half-way into
  it and swallowed strokes. Two consequences carry through the module. The hitbox grows by
  `FrameChrome::handle_margin` on every side, so the keep-in-view clamp cannot park a handle
  beyond the viewport border and the handles stay inside the `Area` that senses them; and the
  chrome rows are measured from the handles' outer edge, never from the frame's. A CORNER's
  area is L-shaped, so it is sensed through TWO `ui.interact` rectangles with distinct ids —
  the drag state is keyed by `HandleKind`, so either of them starts the same resize.
- **The chrome does not inherit the frame's screen width.** The rows are at least
  `FrameChrome::min_row_w` wide, widened symmetrically about the frame's centre, and the
  hitbox grows with them; a status sentence that still does not fit is elided, never spilled
  over the artwork. The rows are laid out from the HITBOX, which is also what the viewport
  clamp holds on screen.
- **The frame is never the only way to resolve a pending result.** A result-pending frame is
  locked and its own button row is only as wide as the frame is on screen, so the host tool's
  main dock panel must offer «Применить» and «Отменить» as well. Both surfaces go through
  `FrameButtons` and `FrameOutcome`; a panel queues through `request_apply` / `request_cancel`
  and the next pass re-checks the same enablement table. Queued requests are folded at the TOP
  of the pass, so they survive the off-screen early return — which is exactly the state that
  strands the user otherwise. «Обработать» has no chrome button at all: the row holds exactly
  «Применить», «Сравнить», «Скрыть рамку», «Отменить» and «Стереть маску» (in that slot order),
  so starting a run is always a panel action. «Сравнить» and «Скрыть рамку» are the chrome
  buttons a panel must NOT repeat — a frame that scrolled out of view has nothing to look at.
  The variant switcher IS repeated (`request_variant`, the same `variant_combo`): what the panel
  applies is the shown variant, so the panel must be able to choose it.
  `CHROME_MIN_W` is sized from the widest Russian / English caption for FIVE slots
  (`chrome_caption_slots_hold_the_russian_and_english_captions` guards it).
- **«Сравнить» is a MOMENTARY HOLD, not a toggle, and with «Скрыть рамку» it is one of the two
  buttons that are not a request.** It is enabled while a result is held, also under a further
  run, when «Применить» is closed; «Применить» also waits out a settling result
  (`set_result_settling`, see the host) — and
  while its pointer button is down the pending result layer is not painted, so the original
  pixels show through. `compare_held` is recomputed from scratch in every drawn pass as
  "enabled AND `Response::is_pointer_button_down_on`" — never toggled, never accumulated — and
  `result_hidden` re-checks the enablement again when the contents are painted, so a result
  applied or cancelled mid-hold can never leave the frame hiding a layer that is gone. The MASK
  layers keep drawing in both states: they are the user's own marking, equally present before
  and after a run, and blinking them would disturb the comparison rather than help it. This is
  also why the button row is sensed BEFORE the frame's contents are painted — a hold sensed
  after them would apply one frame late, and egui may not repaint again until the release.
- **«Скрыть рамку» is a LATCHING toggle with «Сравнить»'s enablement** (`FrameButtons::hide_frame`
  = a result is held, settling and a further run included — tuning a settling result with the frame hidden is
  its main use). A click flips the private `frame_hidden` latch, read only through the pure
  `chrome_hidden(buttons, latch)`, which re-checks the enablement like `result_hidden`; the
  button shows its state through egui's selected style. The latch is cleared by
  `set_result(None)` and `reset()` — so apply, cancel, deactivate and a dropped result all end
  it — and deliberately NOT by `cancel_gestures`, which runs on every off-screen pass: the
  toggle survives scrolling. While hidden, the frame skips the top strip (painting AND grip /
  chip sensing), the border, the eight handles, the marks layer, the mask layers and the status
  row; it keeps the button row with its plate, the result layer and the off-screen arrow, and
  the hitbox is unchanged, so the row does not jump. The status row is painted only after the
  buttons are sensed, so the toggle takes effect in the frame of the click. With «Сравнить»
  held as well only the page and the button row show.
- **The host never publishes `cleaning.editor_window`.** That context also switches off the
  clean-overlay undo for the whole session; the host publishes `cleaning.region_frame` and
  `brush.active` only. The frame's `Area` is not the canvas view for the input router, so the
  canvas strokes, cursor and zoom drag stop over it by themselves.
- **The `Area` is sized to the hitbox, never to the viewport.** A viewport-sized area makes
  egui report the pointer as "over an area" everywhere and kills canvas wheel scrolling. It
  sits on `Order::Middle`, below the dock panels on `Order::Foreground`.
- **Fingers: the body pans, the chrome stays operable.** After the pass the frame registers its
  area as a touch capture layer of the canvas and publishes `geometry::chrome_touch_holes(hitbox,
  body)` (strip, handles, rows and their margins) with `ms_input::touch::publish_hole`: a finger on the
  body pans the canvas — the body's primary drag paints the mask, which a finger must never do —
  and a finger on the chrome reaches its widgets through egui. The frame has no selection drag,
  so the host declares no touch alternative and a long-press drag pans.
- **Hover and drags go through a `Response`, gestures through `gesture_for`.** Never test a raw
  pointer position against a rect to decide hover (`egui-docs/06-overlays.md` §5), and never read
  a key, modifier or button: `InputFrame::gesture_for` on the body / grip / handle `Response`
  resolves `cleaning.frame.{paint,erase,marks_rect}` / `move` / `resize` with the chord held at
  the PRESS (LEFT button by default; another button's drag does nothing). The one raw read left is
  the pointer POSITION of a drag already claimed through a `Response`. The body senses `drag()`
  only, so a stroke starts at the press and a click paints a dot.
- **Colours: red wins over green.** A locked frame whose size stopped satisfying the consumer is
  drawn red and its status line says it must be released first.
- **The size rules have ONE owner: `geometry.rs`.** A consumer declares DATA
  (`FrameConstraints`: grid, side floor and ceiling, area floor and ceiling, an `AspectLimit` of
  two independent maxima, an allowed-size table, an upscale allowance `max_upscale` = K); what
  the data means — validity, the upscale factor a valid region is sent at, snapping and page
  fitting — is decided only by `check_size`, `upscale_factor_for` and `snap_size`. A size is
  valid when SOME `k` in `1..=K` makes `k·w × k·h` pass every rule, so `check_size(..).is_none()`
  exactly when `upscale_factor_for(..).is_some()`, and a consumer that sends the region upscaled
  takes `k` from `upscale_factor_for`, never from its own evaluation. `snap_size` never returns
  a size larger than the page; a rule set no size on the page satisfies yields a red frame, not
  an error. Declarations are written as `..FrameConstraints::UNCONSTRAINED` updates, so a new
  rule reads as absent everywhere. The test-only `size_oracle.rs` pins the original four rules
  (grid, minimum side, maximum area, symmetric aspect) to their legacy answers; every hosted
  engine is swept against it.
- **The consumer's shape is PUSHED in, and a change never resizes the frame.** A host publishes
  `set_constraints`, `set_mask_layers` and `set_allows_empty_mask` when the active consumer
  changes, and re-pushes `set_allows_empty_mask` and `set_constraints` (never the mask layers)
  every frame because a consumer may derive either from one of its own parameters.
  `set_constraints` only re-validates: a rectangle the new consumer refuses
  turns the frame red and blocks «Обработать» rather than being snapped, because the user placed
  that rectangle by hand. `set_mask_layers` with the SAME layer count only re-tints the layers
  and renames them (`MaskStack::retint`): pixels, counters, active layer, marks and the undo
  history stay, under any lock. Another count RE-CREATES the stack, so it is refused (logged,
  no-op) unless the frame is free — the same protection the lock gives painted work everywhere
  else. `set_allows_empty_mask` relaxes the non-empty-mask
  requirement of «Обработать» and NOTHING else: the size check and the lock still apply.
- **The frame applies nothing.** `update` borrows the canvas SHARED and reports intent through
  `FrameOutcome`; the tool performs it with `&mut CanvasView`, and must refuse a result whose
  size differs from `rect_px` — `replace_overlay_region_px` silently rescales.
- **Reuse, never copy.** Pointer-to-pixel and overlay-chunk conversions come from `tools/base.rs`
  (`pub(super)`); brush radius policy comes from `crate::tools::MaskBrush`.
- **A mask that did not come from the brush enters through `MaskStack::set_active_from_alpha`,
  and through the same door a stroke uses.** It writes the ACTIVE layer only, binarizes its
  input to `0`/`255` (the layer's own invariant, and what keeps the set-pixel counter exact),
  and SNAPSHOTS the layer first, so a whole generated mask is one undo step and erases exactly
  like painted work. A buffer that is not exactly `width * height` bytes is refused, having
  written nothing and taken no snapshot: every consumer indexes the mask and the region with
  the same stride, so a mask of the wrong shape must never be stretched over a layer. The
  consumer checks the SHAPE (a transposed buffer has the right length); this checks the length.
  The host's «Сгенерировать маску» is the only caller today.
- **«Заполнить обведённое» fills what the ACTIVE layer encloses, through
  `MaskStack::fill_enclosed_in_active` and the one hole fill `ms_raster::fill_enclosed`.** The
  background is flooded 4-connected from the layer's border, so a loop closed only by the frame
  edge encloses nothing and a diagonal-only wall still closes. It is computed on a copy: nothing
  enclosed changes nothing and takes no undo step; otherwise the old buffer becomes ONE undo
  step, filled pixels are `255` and the counter grows by the returned count. The host gates the
  button and the click on one rule (`fill_enclosed_block_reason`: unplaced frame, a frame holding
  work, an empty active layer) and runs the fill straight from the compact panel, like the undo
  and erase buttons — a mask-only O(w*h) edit of its own frame, the same class of work as a
  stroke.
- **Painting is refused while a result is pending or work is running**: the mask then describes
  work already handed over. It is also refused while a canvas zoom modifier (Ctrl/Cmd/`Z`) is
  held, because Ctrl+drag over the frame zooms the page and must not leave a stroke behind —
  with ONE exception, the marks rectangle below. `Z` refuses in every mode. Painting is also
  refused while the host's marks-colour eyedropper waits for its sampling click
  (`set_painting_suppressed`), so that click never paints too.
- **The marks layer is the user's colour annotation, owned by `MaskStack` but not a mask
  layer.** It has no spec and no index, never reaches `bytes(idx)` and is drawn UNDER the mask
  layers; `resize` and `clear_all` cover it, and mask strokes, marks strokes and marks
  rectangles share ONE ordered undo history (an enum step, bounded by count and by a byte budget
  that is SHARED with the mask snapshots, so a very large frame keeps fewer mask steps too), so
  «Отменить мазок» always takes back the latest gesture. The layer is allocated LAZILY: until
  the first mark it holds no buffer and no texture, a snapshot of an empty layer is a marker
  rather than a copy, and `resize` / `clear_all` release it. A mark REPLACES the pixel (straight
  alpha, never blended) and erases to transparent. Marks LOCK the frame exactly like a mask
  (`is_blank` is the lock signal, `is_empty` stays masks-only) but never enable «Обработать»;
  «Стереть маску» clears both. «Сравнить» still hides only the result.
- **Two brushes, one policy.** The mask brush and the marks brush are both `MaskBrush`es with
  separate values; the first switch to marks creates the marks brush at `max(1, mask / 2)`. The
  mask brush's value is a RADIUS (like every `MaskBrush` user); the marks brush's value is read
  as a DIAMETER: a marks stroke and a rectangle wall are exactly that many pixels wide, and the
  marks cursor ring is half of it, centred on the dot the next stamp paints. The slider and the
  shared `brush.*` actions (the host's `apply_input`) act on the ACTIVE brush through
  `active_brush_mut`.
- **`cleaning.frame.marks_rect` (Ctrl+drag by default) over the body in marks mode** draws an
  unfilled rectangle (walls exactly the marks size thick, inside the dragged rect, clamped to the frame;
  a drag along one axis is a line of that thickness; live preview drawn where the result lands,
  between the marks and the masks; one undo step on release; a release where it started commits
  nothing; the erase mode held at the press erases). In mask mode the gesture paints nothing.
  Nothing has to be blocked for the canvas zoom: the router never sees the canvas under the frame.
- **Erasing** follows the region editor's rule (`stroke_erases`): `cleaning.frame.erase` (the
  right button, or the erase mode held at the press) erases whatever the panel says, and the
  panel's `set_erase` mode turns `cleaning.frame.paint` into an erase. A paint / erase drag does
  not start while the view zoom modifier is held (Z+drag leaves no stroke). The brush ring is
  painted INSIDE the pass, on the frame body, because `tab.rs` draws a tool cursor only over the
  canvas view. The stroke undo is `cleaning.frame.undo_stroke` (Ctrl+Z by default, the host's
  `apply_input`), which shadows the clean-overlay undo while the frame is up.
- Every `t!` key of this module lives under `cleaning.region_frame.*`.

## Editing map
- To change what a size must satisfy, how the frame is clamped, or when it changes page:
  `geometry.rs` (all of it is unit-tested; add the test with the rule). A NEW size rule also
  needs its `SizeViolation` sentence in `violation_text` (`engine.rs`) and its panel sentence in
  `constraint_lines` (`host_panels.rs`), keys under `cleaning.tools.area_editor.*`; leave
  `size_oracle.rs` alone — it guards the old rules, it does not follow the new ones.
- To change what a handle drag does to the rectangle: `resized_rect_px` in `input.rs`.
- To change how big a handle is, where it may be grabbed, or how much of a disc it shows:
  `HANDLE_RADIUS`, `handle_hit_rects` and `handle_arc` in `input.rs` — the three agree by
  construction, and `render.rs` only turns the arc into a polygon.
- To change a chrome colour, a plate, the grip or the arrow: `render.rs` only; the state colours
  are retuned studio-wide in `crates/ms-theme/src/canvas.rs`.
- To change the variant switcher's look: `variant_row_layout`, `variant_combo` and
  `sense_variant_row` in `frame.rs`, `draw_variant_switcher` in `host_panels.rs`. To change which
  actions of one frame win: `resolve_actions` in `variants.rs`. To change the budget:
  `next_run_bytes` / `run_fits_budget` there, the tiers in `ms-memory`. To change the sequence:
  `RunSequence` there, `advance_sequence` / `land_variant` / `end_run` in `host.rs`; the count row
  is `draw_variant_count` in `engine.rs`, the seed rule `pinned_variant_seed`.
- To change the lock rules, the button enablement, the status line or the pass order:
  `frame.rs`. The chrome row's buttons are `sense_buttons` there (slot order and captions;
  `CHROME_MIN_W` and its caption test when a slot is added); what «Скрыть рамку» hides is
  gated on `chrome_hidden` in `pass`, `draw_rows` and `paint_contents`.
- To change how a mask layer or the marks layer stores, previews or uploads its pixels, or how
  the shared undo history is bounded: `layers.rs`.
- To change the marks gestures (stroke, Ctrl rectangle, crosshair, brush switch): `frame.rs`
  (`sense_mask_painting`, `commit_marks_rect`, `paint_brush_cursor`, `set_paint_target`); the
  rectangle geometry is `hollow_rect_boxes` in `layers.rs`.
- To change how marks reach an engine: `prepare_run_marks` / `reconcile_marks_mode` in `host.rs`,
  the types in `engine.rs`; the compact-panel controls are in `host_panels.rs`. To change what
  an engine's parameter body learns of the marks or may ask of them: `ParametersCtx` /
  `ParametersRequest` in `engine.rs`, `parameters_ctx` / `apply_parameters_request` in
  `host_panels.rs`.
- To change how a mask arrives from somewhere other than the brush: `set_active_from_alpha` in
  `layers.rs`. To change «Заполнить обведённое»: `fill_enclosed_in_active` in `layers.rs`
  (the stack side), `fill_enclosed_block_reason` / `fill_enclosed_in_frame` in `host.rs` (the
  gate and the report), the button in `host_panels.rs` (`draw_mask_generation`); what counts as
  enclosed is `ms_raster::fill_enclosed`, never here. `place_for_test` in `frame.rs` is how a CONSUMER's own tests reach a placed
  frame — the rectangle stays unsettable from production code, which is what keeps every
  placement inside the pass with its constraints and its clamp.
- To change what a consumer may declare about a layer, or how a consumer switch re-shapes the
  frame: `MaskLayerSpec` in `layers.rs` and the three setters in `frame.rs`. To change WHEN an
  engine switch is allowed: `switch_refusal` / `engine_switch_refusal` in `host.rs` only (the
  picker in `host_panels.rs` and `select_engine` both read it).
- To add an AI tool, add a directory beside this one holding a `static HostSpec` (unique
  `tool_id`, its own title key, its own pair of id salts, its own log tag, its own
  `PostprocessStoreSpec` — file, legacy files, section salt) and an engine catalog,
  expose `RegionEditHost::new(&SPEC)` and register it in `../../tab.rs`; do not add tool-specific
  state here. The worked examples are `../ai_editor/` (four local engines) and `../ai_api_editor/` (one cloud engine).
- To build a region tool that is NOT an engine host, drive `RegionFrame` from its own
  `CleaningTool::draw_overlay_ui`, as `host.rs` does.
- To change the post-process settings' file, migration or saving: `postprocess_store.rs`; the
  section's chrome or placement: `postprocess_section.rs`, and when it is shown:
  `postprocess_section_shown` in `host.rs`; its dials and texts: `ms-region-postprocess`. The
  "look here" after a generation: `PostprocessAttention` / `flash_intensity` in
  `postprocess_section.rs` (timing, scroll, flash), armed in `land_variant` and cleared in
  `discard_results` (`host.rs`); its colour is `ms_theme::status::ATTENTION_FLASH_FILL`.
- To change the host's run path: `start_run`, `poll_region_load`, `hand_region_to_engine`,
  `poll_engine`, `accept_result` in `host.rs` — in that order, they are one pipeline. A raw
  answer continues in `accept_raw_result`, `request_postprocess` and `poll_postprocess`; the worker, its generations
  and the RGB conversion are `postprocess.rs`, the pixels are `ms-region-postprocess`.
- To change the mask-generation path: `start_mask_generation`, `start_mask_detection`,
  `poll_mask_generation`, `accept_generated_mask` in `host.rs`. To change a SOURCE, a requirement
  rule, the detection call or the shared controls: `../mask_generation.rs`, never here.
- To change what the compact panel offers or what the main panel shows under the engine:
  `host_panels.rs`. Where the main panel SITS is `cleaning_default_dock_layout` in `../../tab.rs`.
- To change what the host may ASK of an engine: `engine.rs`, and record the change in
  `dev-docs/region_edit_v2_plan.md` §13.3. To change how a size violation is worded:
  `violation_text` in `engine.rs`, the one owner.
- To change an engine, its size requirements or its mask layers: the consumer's `engines/`
  (`constraints()` / `mask_layers()`). The host only forwards them.

## The generic host (`host.rs`, `host_panels.rs`)
The split of duties is fixed: an ENGINE owns its parameters, its settings file, its wire
protocol, its worker threads and its OWN progress bar (no shared progress vocabulary — design
§13.2 D13); the HOST owns the rectangle, the mask stack, the source region, mask GENERATION into
that stack, the pending result and the apply path, and learns only Running / Done / Failed.
The host also decides WHERE the engine's parts are drawn (§13.3 pinned-panel amendment).

```
CleaningTool::draw_ui           compact panel: engine picker, mask/marks switch, brush and marks
                                colour, mask layer, mask generation, mask actions, marks mode
CleaningTool::draw_main_panel_top     «Редактор области», pinned top: engine.draw_progress
CleaningTool::draw_main_panel         «Редактор области», scrolled: engine.draw_parameters(ParametersCtx)
                                      -> ParametersRequest applied, then
                                      (LAST, bottom-docked) the host's «Постобработка» while shown
CleaningTool::draw_main_panel_bottom  «Редактор области», pinned bottom: host actions
                                      (draw_host_actions), then engine.draw_run_options(RunOptionsCtx)
CleaningTool::draw_overlay_ui   the per-frame pass (order below), the run, the generation, the apply;
                                the frame's gestures come from the `InputFrame` it is handed
CleaningTool::input_contexts    `cleaning.region_frame` + `brush.active`
CleaningTool::apply_input       the shared brush actions on the active brush, the stroke undo
```

`draw_overlay_ui` is the whole per-frame pass and its ORDER is load-bearing:

0. `PostprocessStore::poll`: a landed settings load is applied and the saver runs (the GUI is
   woken per its deadline), so the request below sees this frame's settings;
1. `push_engine_rules`, `push_variant_budget`, `request_postprocess`, `set_variant_row`: read `allows_empty_mask()` and `constraints()` back from the engine into
   the frame and `marks_support()` into the marks mode — the engine may derive any of them from
   a parameter the user changed in this same frame's panel body, which ran earlier inside
   `CanvasView::draw`; a stale copy silently blocks or allows a run (§13.5) or validates against
   the previous model's size rules. It also pushes the marks eyedropper's claim on the click.
   `request_postprocess` (`reconcile_postprocess`) points the one worker at what needs it and
   sets the frame's settling flag BEFORE the pass, which folds a queued apply (and draws its own
   button) against `buttons()`: an apply in the frame of a settings change is dropped, never
   merged with the previous settings' image. The variant row is fixed here too, so one pass
   lays out its hitbox, rows and touch holes from one answer;
2. `RegionFrame::update` — the frame settles its rectangle and reports a `FrameOutcome`;
3. push `set_backend_available` / `set_torch_available` / `set_region` — after the pass, so the
   rectangle is THIS frame's (an engine may treat a moved rectangle as "a different image" and
   cancel its run). `set_region` also carries `geometry_settled` = `!drag_active()`, read after
   the pass, so the frame on which the pointer is released already reports settled;
4. act on the outcome: clear mask (re-checked against the lock), then `resolve_actions` decides
   which of cancel, pick, apply and process run, in that order — «Обработать» stands open beside
   «Применить» and «Отменить» while a result is held, so two surfaces can ask for both in one
   frame. Last comes the mask generation the compact panel may have queued — `cancel_work` clears
   that flag, so a cancel and a generate clicked in the same frame resolve as the cancel;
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
                                         while the settings change
«Сгенерировать маску» -> start_mask_generation() -> poll_region_load() (purpose MaskGeneration)
             -> start_mask_detection() -> poll_mask_generation() -> accept_generated_mask()
«Заполнить обведённое» -> fill_enclosed_in_frame() (from the panel, at once)
             -> MaskStack::fill_enclosed_in_active() -> ms_raster::fill_enclosed
```

The source region is the SOURCE PAGE crop composited with the current clean overlay (D14),
produced by `base.rs::spawn_region_loader_thread`, reused rather than copied (D10); each host
instance owns one such worker and sends `None` and joins it on drop.

Host contracts:
- **The main panel has three sections and the panel's height does not depend on them.** The
  cleaning tab declares «Редактор области» with a pinned top (`draw_main_panel_top` ->
  `AiEngine::draw_progress`) and a pinned bottom (`draw_main_panel_bottom` -> the separator,
  `draw_host_actions`, then `AiEngine::draw_run_options`) around the scrolled
  `draw_main_panel` (-> `draw_parameters`). Both pinned parts stay visible however far the
  parameters scroll; the dock keeps the solved height and only the scroll viewport shrinks
  (`ms_widgets::panel_dock`, «Pinned sections»). An engine draws its progress ONLY in
  `draw_progress` (nothing while idle, so the scroll gets the room back) and only per-run
  options in `draw_run_options`. `RunOptionsCtx::mask_painted` is `!MaskStack::is_empty()` —
  the marks never count; `RunOptionsCtx::marks_reference` is "marks drawn AND the mode in force
  is «Отдельный референс»", i.e. exactly when `prepare_run_marks` would build a
  `RunMarks::Reference` (an engine whose forecast counts references uses it).
- **The parameter body sees the marks and may ask for a marks mode or colour.**
  `draw_parameters` is handed a `ParametersCtx` (`parameters_ctx`, `host_panels.rs`): marks
  drawn (`!MaskStack::marks_is_empty()`), the mode IN FORCE (`reconcile_marks_mode`), the marks
  colour and the `cleaning.frame.marks_rect` binding label (`CleaningLabels::frame_marks_rect`,
  kept by `set_input_labels`). The `ParametersRequest` it returns is applied right after the
  draw (`apply_parameters_request`): a mode the engine's `marks_support()` does not offer is
  refused and logged; a colour first cancels a pending eyedropper sampling. Neither is persisted
  any more than the compact panel's own controls are.
- **Only the spec differs between hosted tools.** `tool_id`, `title`, `log_tag`, both id salts,
  `catalog` and `postprocess` (the «Постобработка» file, its legacy files and its section salt)
  come from the `HostSpec`; a salt (and a post-process file) must be unique per tool (two tools sharing one share
  stored widget state) and frozen once shipped (changing it resets that state).
- **What is pushed when.** Mask layers reach the frame on construction (engine 0) and on
  `select_engine` ONLY; `constraints()` and `allows_empty_mask()` are re-read every frame (pass
  step 1, `push_engine_rules`; also on construction and `select_engine`); the backend/Torch flags
  and the rectangle are pushed every frame (step 3). Re-pushing mask layers per frame would be
  wrong: a declaration of another count is refused and logged on a locked frame. A per-frame constraint push is
  free because `set_constraints` only re-validates.
- **The host owns the marks mode and packages the marks.** `select_engine` sets the new engine's
  preferred mode; the per-frame re-read moves a mode the engine stopped supporting to its
  preferred one (logged); otherwise the user's choice stands. `hand_region_to_engine` hands the
  engine the marks through `prepare_run_marks`: nothing drawn -> region unchanged and
  `RunMarks::None` in every mode; Overlay -> composited "over" the region; Reference -> region
  unchanged plus a composited copy; Layer -> region unchanged plus the straight-alpha layer. An
  engine never composites. The marks colour presets are the shipped palette and are not
  persisted; a sampling of the marks eyedropper is cancelled whenever the selector is not drawn
  (mask mode, a hidden panel, tool deactivation), so it can never eat a later click.
- **Marks are instructions, never content.** An Overlay run keeps the unmarked region and the
  region it sent; `accept_result` restores every pixel the marks changed that the engine handed
  back UNTOUCHED (`restore_untouched_marked_pixels`), so a mark outside an inpainting mask can
  never reach the clean overlay through «Применить». A pixel the engine changed is the engine's
  answer and is kept. The other two modes never put marks into the region at all.
- **A run's answer is pixels, final or raw (D12 amended, plan §13.3).** An engine whose
  `answers_raw()` is `true` answers `EnginePoll::DoneRaw(RawRegionResult { image, mask,
  sample_mask, whole_region })` — the RAW model output plus the run facts only the engine knows —
  and every other engine answers `Done` with final pixels. Whether the run is raw is decided at
  hand-off (`hand_region_to_engine` keeps a `RunCapture` instead of a `MarksRestore`); the other
  pairing (`Done` after a capture, `DoneRaw` without one) is a logged contract violation and is
  refused. The HOST owns the post-process: the composite BASE is the unmarked region (so outside
  the run mask the result is the page as loaded, original alpha included, and marks never bleed
  into it), the colour-match REFERENCE is the region the model was sent, measured on the ring
  around the run mask — or, for a `whole_region` run, on the region's edge band
  (`ms_region_postprocess::ColourReference`, chosen in `postprocess.rs`). The shown variant is
  re-derived from its kept raw answer whenever the HOST's live settings change
  (`PostprocessStore`, re-read every frame); the first derivation runs while the frame is still `Processing`
  and creates the variant, later ones replace the shown pixels in place
  (`ResultLayer::replace_image`): a re-derivation of the SAME variant (`Lineage`: the host's
  `raw_lineage` id) uploads only the mask's bounding box (`TextureHandle::set_partial`), since
  outside the run mask every derivation is the original; anything else is one full
  `TextureHandle::set`. While the shown variant is stale the frame is SETTLING: «Применить» is
  closed and the status line says so, `processing` is never toggled, «Сравнить» / «Отменить» stay.
  `cancel_run`, `apply_result` and `deactivate` drop the capture and the worker. A failed
  derivation is logged with its detail and shown as `error_postprocess`: on a landing it releases
  the frame with nothing added, on a stored variant it leaves that variant final.
- **The post-process settings are the HOST's, one instance per hosted tool.** No engine
  persists, draws or publishes them; an engine only says whether it answers raw
  (`AiEngine::answers_raw`, read at hand-off and per frame). Every raw variant follows the one
  live value whichever engine produced it, also after a switch to a final-pixel engine, so
  `Variant::stale(live)` always has a value to compare with. The section is drawn while
  `postprocess_section_shown`: the selected engine answers raw, or the shown variant is raw.
  Each tool has its own file (`ms_config::ai_editor_postprocess_settings_path`,
  `ai_api_edit_postprocess_settings_path`) and its own frozen section salt.
- **After a generation the section calls for attention, once.** The first variant of a generation
  that lands RAW arms `RegionEditHost::postprocess_attention` (a later variant of the same
  generation does not; final pixels never do). Nothing happens until the section is DRAWN (a
  hidden dock tab or a collapsed dock panel just leaves it armed; the dock panel is never forced
  open); that frame starts the clock and opens the section ONCE (`CollapsingHeader::open` stores
  the state, so a user who closes it again is not fought), the dock body scrolls the section's top
  into view while it opens plus one settle frame (the bottom-docked body lags its height by a
  frame) and stops for good when the user starts closing it, and two yellow pulses are painted
  behind the section within `ATTENTION` (3 s). Repaints are requested only while it runs. It is
  cleared with the variants (`discard_results`: cancel, apply, deactivate), NOT by an engine
  switch: the section is the host's.
- **A frame holds many results, one at a time on screen (`variants.rs`).** A repeated «Обработать»
  keeps what is pending and adds a generation; it is jumped to when it lands, and the number is
  its index + 1, so a failed or cancelled run consumes none. Nothing but `clear` removes a
  variant, so flat indices are stable. The frame has one `ResultLayer` (one texture); the host
  shows a variant through `show_result`, a full upload that shares the pixels. «Применить» merges
  what is on screen and releases everything.
  - **One worker, retargeted by lineage.** A worker whose lineage is in the store belongs to the
    shown variant (`reconcile_postprocess` drops it otherwise); one whose lineage is not is
    LANDING, and that fact replaces `result().is_none()`, which no longer means "first
    derivation". At most one landing exists and it outranks a re-derivation.
  - **Settling is one fact:** `shown.stale(live)`, true in the very call a dial or a pick changes
    it, so «Применить» never opens on a picture the settings no longer describe.
  - **`Processing` over a result** leaves it clear of the scrim, with the row, «Сравнить» and
    «Скрыть рамку» live; «Применить» and «Стереть маску» are closed, `apply_result` and
    `clear_requested_mask` restate that. The mask stays locked while any result is held.
  - **«Отменить» has two meanings:** with work in flight `cancel_work` stops it and keeps every
    finished variant (a landing derivation counts as unfinished); with none `cancel_run` drops
    them all. A frame never stays `Processing`: a failed load, run or landing releases it.
  - **The budget refuses, it never evicts.** `MemoryBudget::region_variant_bytes` by the live
    memory profile, read per frame with `try_lock` (a worker may hold that mutex across a page
    clone, so a busy model keeps the last value); `budget_block_reason` closes «Обработать»,
    charging the whole count and what the run keeps (`RunKeeps`: an overlay-marks raw generation
    holds two capture images), and a
    first single run always fits. A running sequence is never re-checked.
  - **A sequence is the host's, an engine still does "one `start`, one image".**
    `AiEngine::variant_count()` is read at «Обработать» and frozen in `RunSequence`. The region,
    the masks and the marks are captured once per generation at hand-off (`SequenceInput`: the
    request as a template, the shared `RunCapture` / `MarksRestore`), so later runs need no load
    and see the pixels the first saw. Parameters are NOT frozen: an engine reads its settings per
    `start`, so an edit during a sequence reaches the variants not started yet (accepted).
    `variant_index` moves only a pinned seed (`pinned_variant_seed`, wrapping inside the runtime's
    domain); a pinned seed with an unchanged click repeats the previous generation.
    The next run starts in `advance_sequence`, after every poll, once `land_variant` counted the
    last one, i.e. after its derivation, so at most one landing exists. `Processing` is held
    across the gap. The first variant opens the generation with Y = planned and is jumped to; a
    later one joins without moving the view. `end_run` is the one way a run ends: it seals Y to
    what landed, so a failure, a refused start, a gate closed between variants (engine gate only:
    nothing closes it transiently, so it stops rather than waits) or a cancel keeps what landed.
    Nothing advances while the tab is undrawn: the host is polled only from `draw_overlay_ui`,
    so for the cloud engine no paid request starts unattended.
  - **A cancelled run cannot land.** `AiEngine::cancel` empties the engine's run slot; `poll` reads
    only that slot, and `abandoned` / `detached` only wait for the worker to end. A new engine
    must keep this: the host trusts it and keeps no run id of its own.
- **Apply validates the size and refuses (D7).** `check_result_fits` rejects a wrong size or an
  out-of-overlay rectangle before `replace_overlay_region_px` could rescale or clip; the same
  check runs on the engine's answer (`accept_result`) and on the loaded region
  (`hand_region_to_engine`). Never relax any of them into a rescale.
- **The engine picker exists only for a choice.** A one-engine catalog draws no picker (and no
  separator after it): `engine_picker_shown` in `host_panels.rs`, the one rule; the empty-catalog
  error line is still drawn.
- **One engine-switch rule (D15): `RegionEditHost::engine_switch_refusal`**, over the pure
  table `switch_refusal`, read by EVERY picker button (each enabled on its own answer, the
  refusal as its disabled tooltip) and by `select_engine` (refuses and logs), so the control and
  the action cannot drift apart. In order: `Processing` refuses (a run, a sequence gap, a landing
  derivation, a mask generation or its load — only the selected engine is polled and cancelled,
  so a switch would strand that work; `engine_switch_busy_hint`); then the SELECTED engine's
  `switch_block_reason()` (work no frame state describes, e.g. a model job on its bundle); then,
  on a frame that is not `Free`, a target declaring ANOTHER mask-layer count
  (`engine_switch_layers_hint`). Everything else is allowed, `ResultPending` included. An
  equal-count switch keeps the mask layers, their undo, the marks layer with its undo and the
  marks brush (`set_mask_layers` re-tints); the marks MODE moves to the new engine's preferred
  one (every `MarksSupport` holds at least its preferred mode, so drawn marks always have a way
  to travel and are never dropped). Every catalog engine declares one layer today
  (`../ai_editor/` `every_catalog_engine_declares_one_mask_layer` pins it), so the
  count branch is reached only by a future multi-layer engine.
- **Variants survive a switch and record their engine.** The held variants, the worker on the
  shown one and the host's post-process settings are untouched by a switch; a later
  «Обработать» of the new engine adds its generation to the same store. `Variant` keeps the
  catalog index of the engine whose run produced it (`RunSequence::engine`, frozen at the press;
  a switch cannot happen mid-run). `VariantStore::row` carries `engine_titles` only while the
  held variants come from two or more engines, and the switcher label then reads «Генерация #X:
  N/Y · <engine>» (`variant_engine_label`); with one engine it stays «Генерация #X: N/Y». The
  combo TRUNCATES its selected text to its fixed width (egui would wrap or extend it) and shows
  the full label on hover while names are shown.
- **A switch never resizes the frame.** A rectangle the new engine refuses turns red, blocks
  «Обработать» and gets its requirements spelled out in the main panel (`constraint_lines`, one
  sentence per declared rule, plus the nearest legal size from `snap_size` when one exists).
- **A per-frame push is not permission to work per frame.** `set_region` carries
  `geometry_settled`; an engine may DISPLAY an unsettled rectangle but must not start work off it.
- **The engine is polled every frame, panel visible or not** — `poll` is where an engine drains
  its channels and runs its settings saver. A test pins it.
- **`AiEngine::cancel` ends the run for the host at once; the engine may outlive it.** An engine
  whose worker cannot be interrupted mid-call keeps the abandoned worker until it ends (drained
  in `poll`, its answer never reported) and refuses a new start meanwhile through
  `run_block_reason`, so cancel-and-restart never stacks blocked workers (the cloud engine does).
- **Runtime gating has three levels: tool, engine, run.** Each engine declares the local
  runtimes it can run on, `AiEngine::ai_requirement()` (trait default: `Torch` when
  `requires_torch()`, else `None`; FLUX answers `TorchOrSdcpp` whichever runtime is selected). The
  tool button's requirement (`CleaningTool::ai_requirement`, the tab's `AiButton` and
  `ensure_active_tool_available`) is their UNION (`catalog_requirement`: met as soon as one engine
  is; `None` for an empty catalog, a runtime-free engine, or a mix no single `AiRequirement`
  expresses). In the picker each engine is an `AiButton` with its own requirement (strict
  `AiCaps`); a selected engine whose runtime goes away stays selected. The need of the SELECTED
  configuration is enforced at «Обработать» by the host's `run_block_reason()` — the engine's
  own `run_block_reason` first, then `requires_torch()` against the pushed Torch flag
  (`cleaning.region_edit.torch_required_error`, naming the engine) — read by the button AND
  `start_run`.
- **`AiEngine::on_selected` fires on user events only**: a picker switch (`select_engine`) and the
  tool's activation (`CleaningTool::activate`), with the strict `AiCaps` of that moment; never per
  frame. FLUX uses it to leave an out-of-reach PyTorch for sd.cpp (`shared::sdcpp_auto_switch`);
  an engine whose settings are still loading defers the decision until they land.
- **Mask generation belongs to the host; what the mask MEANS belongs to the engine.** The block is
  drawn for every engine and says nothing about meaning; `../mask_generation.rs` owns the
  sources, rules, worker and validation. A generated mask enters through
  `MaskStack::set_active_from_alpha` into the SELECTED layer (one undo step) and is refused, never
  rescaled, on a size mismatch. `mask_generation_block_reason` is read by the button AND the
  click; a detection locks the frame for its whole duration and `cancel_run` drops its receiver.
  It is started through the `spawn_detection` field so tests can stub the real detector.
- **A stale load answer is dropped on its job id**, and `PendingLoad::purpose` says whether a
  load is for the run or for a detection — the loader has one slot for both.
- **A missing clean overlay is `None`, not a fabricated chunk**; once an overlay exists, a failed
  or wrong-size capture is a `CaptureError` with a user message and a log.
- **User message and technical detail are separate.** `report_error` shows a localized sentence
  and logs `"{log_tag} {text} | {detail}"`; a technical reason never enters a translated string.
- **The host's contexts are `cleaning.region_frame` + `brush.active`, never
  `cleaning.editor_window` (D5)**; a test pins it
  (`the_area_editor_never_publishes_the_editor_window_context`). It takes no canvas gesture.
- **Nothing blocks the GUI thread**: the only GUI-thread work of a job is capturing an
  in-memory overlay chunk when it starts and, when marks are drawn, ONE per-pixel pass over the
  region at hand-off (`prepare_run_marks`: a composite or a copy of the marks layer), one region
  copy for a raw-answer engine (`RunCapture`), plus the same order of work once on accept
  (`restore_untouched_marked_pixels`). These are linear in the frame size and happen once per
  run; moving them into the shared loader worker would widen `base.rs`'s `RegionLoadRequest` for
  every tool, so they stay here. The post-process itself, RGB conversion and the composition of
  the shown image included, runs on its own worker; the GUI thread only moves each finished
  derivation into the result layer and re-uploads it into the existing texture
  (`ResultLayer::replace_image` shares the pixels with the upload, no copy). That re-upload
  happens once per DERIVATION, so up to every frame while a dial is dragged.
- **A failed re-derivation keeps the last good result** (a deliberate choice): a failed landing
  derivation releases the frame with nothing added, but a later one (reachable only
  through a worker panic or a `Render` error the normalized settings cannot produce) drops the
  worker and leaves the last shown image pending with «Применить» open, so the user is never
  locked out. From then on post-process edits no longer re-derive it; the error is reported
  once. The stricter alternative (drop the result like a cancel) was considered and not taken.
- The host's own `t!` keys live under `cleaning.tools.area_editor.*`; the frame's button and
  status vocabulary it repeats in its panels and messages is the frame's `cleaning.region_frame.*`
  (`button.*`, `status.result_settling`), the brush-size label is the shared
  `cleaning.common.size_label`, generation-block keys are the mask editor's own
  `cleaning.mask_editor.*`, and the dock tab caption is `cleaning.tab.area_editor_tab`.
