# Module: crates/ms-tab-ps-editor/src/tools

## Purpose
Tool subsystem of the PS-like editor: the `PsTool` trait, its per-frame context and outcome types,
and the concrete tools the tab routes pointer input to. The tab owns a `Vec<Box<dyn PsTool>>`, so a
new tool touches the tab only at registration. Parent map: `../MODULE_README.md`.

## Architecture
`mod.rs` defines the contract (its header lists every type):
- `PsToolId` (identity for the selector and hotkeys), `PsToolSection` (toolbar grouping; `ORDER` is
  the top-to-bottom order, `PsToolId::section` the assignment, so the toolbar needs no tool list).
- `PsToolContext`: this frame's `LayerStack`, page `Selection`, `page_idx`, pointer in image px,
  modifiers, Esc / Backspace edges, raw `secondary_down` and `pointer_delta`.
- `ToolOutcome` (dirty rect in the ACTIVE LAYER's own pixels + `selection_changed`), `PsHotkeyRow`
  (one already-localized row), `PsToolAction` / `ToolRegionWrite` (the out-channel),
  `PsToolOverlayCx` (geometry for `draw_overlay_ui`), `TouchSelectionInput` (finger selection).
- `PsTool`: `interact`, `draw_overlay`, the REQUIRED `has_options` / `hotkey_rows` /
  `gesture_in_flight`, the defaulted `options_ui`, `reset` / `freeze`, the `as_brush_mut` downcast
  (the tab forwards brush keys and wheel), the defaulted REGION-TOOL block and the defaulted finger
  pair `accepts_touch_selection` / `touch_selection`.

Tools mutate the in-memory stack and selection ONLY — no GPU, file, shared model or backend. The tab
turns `ToolOutcome::dirty` into tile re-uploads; anything durable is requested through
`PsToolAction` (below).

## Files
- `mod.rs`: trait, context, outcome, ids, actions; tests incl. the `registered_tools` fixture.
- `brush.rs`: `BrushTool` — Photoshop-like round brush on the active editable layer, clipped by the
  selection; own parameters (diameters, not `MaskBrush` radii), sparse stroke buffer, pixel-exact
  cursor. Its header and item docs hold the brush model and the cursor contract.
- `select.rs`: `SelectTool` — rectangle marquee or freehand / polygonal lasso (`SelectMode`) with the
  Photoshop combination modes; the pure state machine `step` and its finger mapping `touch_step`.
- `transform.rs`: `TransformTool` — move / rotate / uniform scale of the active raster's
  `LayerTransform` (no pixels, no tile re-upload); base layers and layers with their OWN mesh are
  refused; a layer bound to a transformation layer is driven through `active_layer_bound`.
- `deform.rs`: `DeformTool` — grid-point drag over the active raster's own `deform` mesh (page px),
  identity grid on first use; makes the mesh the layer's own (which unbinds it).
- `patch.rs`: `PatchTool` — the «Заплатка» region tool, a HOST of the shared core
  `ms_tools::patch` (gesture, ROI geometry, membrane solve, outline live there; storage here).

## Contracts for every tool
- **Starting vs continuing a gesture.** A gesture may not START off the viewport, but one in flight
  may leave it. Panels float over the canvas, so `pointer_in_viewport` is false under a panel; the
  tab already suppresses `primary_pressed` there, so a press-frame check is dead code. Gate on the
  tool's own in-flight marker (`BrushTool::stroke`), which blocks a start every frame while letting a
  stroke cross a panel — the tab's rule for panning too.
- **`gesture_in_flight` is REQUIRED** (only the tool knows what an accepted gesture is):
  `BrushTool::stroke`, `SelectTool::gesture`, `TransformTool` / `DeformTool::drag` — never a
  per-frame overlay cache (`gizmo`, `handles`) nor `SelectTool::last_pointer` (outlives a commit).
  Never `true` for a press the tool REFUSED (the tab must not substitute `primary_down`), never
  `false` for the lasso's button-up pending polygon. The tab uses it to keep the cursor preview
  under a floating panel (`overlay_pointer`, `../canvas_draw.rs`) and to refuse the eyedropper.
- **Gesture lifecycle is driven by the tab.** `reset` = abandon: the tool is usable at once and the
  committed selection is untouched; called for the outgoing tool of `set_active_tool`, on a page
  switch and on Esc while input is suppressed (the tab first commits a painted brush stroke).
  `freeze` = this frame's input went to a pan or text drag: the next routed frame must treat a
  swallowed release as a finish, not an abort (`SelectTool` commits on resume, `BrushTool` ends the
  stroke, others keep the no-op); a genuine interrupt (focus loss) still aborts. A tool with
  cross-frame state must implement both.
- **Empty means `None`.** `ensure_selection` allocates eagerly, so every commit path ends in
  `PsToolContext::normalize_selection` (pure core `normalize_selection_slot`); `Some(all-zero)` hides
  the marquee yet blocks the brush. A click is not special: a degenerate shape with `Replace` clears
  the mask (click to deselect), other ops leave it.
- **Dirty and coordinates.** `interact` reports what it changed via `ToolOutcome::dirty` (too small
  a rect leaves stale pixels); `pointer_image` is fractional image px; `draw_overlay` gets the
  `ViewTransform`.
- **Shortcuts and parameters.** `hotkey_rows` has no default: an empty `Vec` is the explicit "none".
  Hint text lives there, one row per shortcut, never as a label in `options_ui`; a tool lists only
  keys it handles itself (tab shortcuts are appended by the panel). `has_options` is the
  «Выбранный инструмент» panel's only question (`false` prints `ps_editor.active_tool.no_options`);
  answer `true` only for a control that CHANGES a parameter (`BrushTool`, `SelectTool`; not
  `TransformTool` / `DeformTool`).
- The brush paints only when `LayerStack::active_editable_mut()` yields a layer; erasing scales the
  pre-stroke premultiplied channels down, painting is premultiplied source-over; outside an active
  selection nothing changes. The brush's keys and its Alt + click eyedropper are dispatched by the
  TAB (`../canvas_draw.rs`); the tool stands aside for a hold that began with Alt down. The
  eyedropper does not sample TEXT overlays (drawn by the typing renderer, no `Layer` buffer) —
  accepted limitation.

## Deferred tool actions (`take_actions`)
The tool's only durable write path. `take_actions` DRAINS the tool's own queue (pushed from
`interact`, `poll_workers` or `draw_overlay_ui`, which see no context — hence a queue on the tool,
like the panel's `PanelActions`). The tab drains EVERY tool once per frame in `apply_tool_actions`
(a result landing after a tool switch is still the user's work).
- One variant: `PsToolAction::WriteRegion(ToolRegionWrite)` — write this rect into the ACTIVE
  EDITABLE layer as ONE undo step with this label. Add a variant only together with the tool that
  raises it and the tab arm that performs it.
- Geometry is in the active layer's own pixels; `pixels` are premultiplied RGBA; `coverage` (one
  byte per pixel) blends `dst += (src - dst) * coverage / 255`, so `None` == all-255; a wrong length
  is refused and logged, never padded.
- `page_idx` is mandatory (stamp it from `PsToolContext::page_idx`): a request for a page no longer
  resident is dropped. The tab clips the rect, marks tiles dirty and commits through
  `commit_pixel_region`, the brush's path — as undoable, durable and cross-tab-visible as a stroke.

## Region-tool hooks
All defaulted to inert; `PatchTool` is the worked example.
- `poll_workers() -> bool`: the tool's channels, drained every frame for EVERY tool from
  `poll_tools` (never inside `interact`, which a pan or a panel-covered pointer skips); `true` asks
  for the next frame.
- `set_panel_rects(&[Rect])`: this frame's dock-panel rects (screen points), pushed to the active
  tool after `PanelDock::end`, before the canvas.
- `wants_main_panel` / `draw_main_panel`: the tool's own dock tab (`ps_editor.tool_panel`, captioned
  with `title()`). The body may mutate only the tool; it runs before the canvas, so a button there
  raises a flag acted on in the next `draw_overlay_ui`.
- `draw_overlay_ui(&Context, PsToolOverlayCx)`: run LAST in `draw_canvas` for the active tool while
  a page is resident; may open its own `Area` and paint via `Context::layer_painter`. The context
  carries `viewport`, `view`, `page_size`, `page_idx` and deliberately no stack (pixel work is
  queued).
- `captures_canvas_pointer(Pos2)`: ORed into the tab's occlusion gate (withholds wheel, zoom anchor,
  routing and the cursor preview). Store on-canvas geometry in PAGE px and re-project every frame.
  Keep it NARROW and never add a whole-canvas sibling: undo / redo (`handle_hotkeys`) and panning
  never consult the gate, and must stay that way (a whole-canvas block would disable undo).

## Patch tool (`patch.rs`)
The second host of `ms_tools::patch::PatchToolCore` (the cleaning tab's is the first): gesture,
geometry and solve changes belong in the core and affect both; storage changes belong here. The
host is split across a frame boundary (geometry hooks answer from a cached `PageGeometry`; pixel
hooks are parked in `HostState` and serviced by the next `interact`); the ROI composite is
synchronous (`composite_rect`, pixels already in memory). **The solve plane** is
`CompositeBound::UpTo(active)` and the store backdrop `CompositeBound::Below(active)` — they must
agree or every layer above the target is applied twice. Seven refusals, none silent
(`patch_target_for` + `PatchTarget::local_origin_for`); a fresh page's default active layer `Клин`
passes all. Detail: the `patch.rs` header.

## Editing map
- Hide / show the cursor preview: `overlay_pointer` (`../raster_ops.rs`, pure, tested in
  `../tests.rs`) and the tools' `gesture_in_flight`.
- Add a tool: implement `PsTool` (incl. `hotkey_rows`, `has_options`, `gesture_in_flight`), add a
  `PsToolId` and its `PsToolSection`, register it in `PsEditorTabState::default` (`../lib.rs`) and in
  the `registered_tools` fixture of `mod.rs`; a tab hotkey goes in `handle_hotkeys`
  (`../canvas_draw.rs`).
- Finger selection for a tool: override `accepts_touch_selection` / `touch_selection` (see
  `select.rs`).
- A REGION tool: the hooks above; no new tab call site is needed.
- What a tool may ask to commit: `PsToolAction` / `ToolRegionWrite` here AND the arm in
  `apply_tool_actions` (`../canvas_draw.rs`); the write stays on `commit_pixel_region`.
- A tool's shortcut list: its `hotkey_rows`, never `options_ui`.
- Brush behaviour: `brush.rs`; which KEY reaches it: `brush_shortcuts` (`../canvas_draw.rs`) AND
  `BrushTool::hotkey_rows` together. Brush cursor: `draw_overlay` / `draw_pixel_outline`, geometry
  `build_coverage_outline`, fallbacks `refresh_cursor_cache` + `PIXEL_OUTLINE_MIN_SCALE`; what the
  outline encloses is `stamp_coverage`, not the cursor.
- Selection shapes / mask combination: `select.rs` and `../selection.rs`; gesture start / end, Alt
  semantics, pending polygon, frozen resume: `SelectTool::step` (tests beside it).
- Patch gesture / ROI / solve: `ms_tools::patch`; patch storage, eligible layers, backdrop:
  `patch.rs`; the rectangle composite: `composite_rect` (`../composite.rs`).
- When a gesture is abandoned or frozen: `set_active_tool` / `reset_active_tool`
  (`../page_session.rs`), the routing gate in `draw_canvas`, and the tools' `reset` / `freeze`.
