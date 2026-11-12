# Module: crates/ms-widgets/src/panel_dock

## Purpose
The reusable panel system every floating panel of the studio is built from: a data model of how
panels and their tabs are arranged, a pure layout solver, the two widgets that draw it
(`PanelTab`, `CollapsiblePanel`), the per-frame driver (`PanelDock`), persistence of the
arrangement and detached OS windows. Design contract: `dev-docs/dockable_panels_plan.md` (the
"plan §N" references in file headers).

Consumers: four program tabs. Three canvas tabs — «Текст», «Клининг», «Перевод» — declare the
canvas' «Лента» next to their own tabs; «PS редактор» is the non-canvas host: no «Лента», its own
`DockArea::rect` (the canvas' `dock_area_rect` reserves a scrollbar strip that tab lacks), and
panel VISIBILITY driven by flags in its tab's `TabExtras`.

## Architecture
```text
PanelDock (mod.rs)   per-frame driver: declarations -> plan -> solve -> draw -> gestures -> write-back
   |  DockLayout + measured sizes                  ^ CollapsiblePanel (panel.rs) draws one panel
   |                                               | PanelTab (tab.rs) declares one tab
   |  solved rects + pointer                       | drag.rs decides where a gesture lands
   v
DockLayout (model.rs)      panel/tab graph, invariants, mutations
   |  anchors + per-panel sizes
   v
solve()  (solver.rs)       -> SolvedLayout: rect + body_max_height + shrunk per panel
```

- A panel owns one or more tabs and shows one. It is free (`pos` authoritative) or anchored to
  another panel or to a side of the host area; anchors form a forest whose components (*chains*)
  are laid out and clamped as a unit. The solver places with `DOCK_GAP`, shrinks what overflows
  (responsibility-driven on both axes, manually sized panels last — `solver.rs` header and
  `SHRINK_PRIORITIES`), then translates what shrinking could not resolve; the remaining body
  height is `body_max_height` and the body scrolls inside it.
- **Inversion (plan §4.2).** The layout, not the call site, decides which panel a tab lives in, so
  a caller declares TABS: `ensure_default_layout(key, fn)`, then `PanelDock::begin(ctx, &mut state,
  DockArea { rect, layout_key: AppTab::key() })`, `dock.tab(ID).title(..).visible(..).show(|ui, cx|
  ..)` (queued, not drawn), `dock.end(&mut cx)`. Bodies reach caller state only through the
  per-frame context `C`, lent to one body at a time (`tab.rs`, `mod.rs` headers).
- **Frame model (plan §4.3).** Geometry lags content by one frame: `end()` solves with last
  frame's measurements (a never-drawn tab uses `initial_size`, then `min_size`, then
  `DEFAULT_PANEL_SIZE`), draws each body in a bounded `ScrollArea`, and repaints when a content
  height moved by `MEASUREMENT_EPSILON` against what the drawn tab contributed. `egui::Resize` is
  not used; sizes live in `PanelNode::size_override`.
- **Caches are per program tab.** Measurements, pinned-bottom heights, header metrics and tab
  extras are keyed by `AppTab::key()` first: «Лента» is ONE `TabId` declared by three program tabs
  sharing one state (`PanelDockState` field docs).
- **Tab extras** (`extras.rs`): named boolean flags per tab, handed to the body
  (`show_with_extras`) and persisted in the same `PanelLayout` section, because eframe is built
  WITHOUT `persistence` and egui memory never reaches disk.
- **Sub-windows (plan §4.9).** A panel's `HostId` may be `SubWindow(index)`; each window runs the
  same `draw_host` pass. Immediate viewports while a dock host draws, deferred idle viewports
  otherwise (`window.rs`, `mod.rs` headers). A gesture that crosses a window border is addressed
  by geometry at the end of the frame (`cross_window.rs`); the «Переместить в окно →» submenu is
  the platform-independent path and the only one on Wayland (`menu_move.rs`). Only in Separate
  window mode: `embedded_window::effective_mode` decides, `apply_window_mode` re-docks every
  sub-window in Embedded mode.

## Files and submodules
- `mod.rs` — public surface, `PanelDockState` (layouts, defaults, caches, sub-windows, `dirty`),
  `DockArea`, `PanelDock`, `PanelDockOutput`, `TabMeta`. Private frame-step children
  (`pub(super)` only):
  - `host_draw.rs` — `draw_host`, one window's pass, its records and pending drops.
  - `frame_plan.rs` — `plan_frame` / `tab_request` / `frame_layout` (pure).
  - `seeding.rs` — where a newly declared tab's panel lands (pure).
  - `panel_drag.rs` — applies panel moves and tab drops, `write_back_positions`.
  - `drop_apply.rs` — addressed cross-window drops, detaches into a new window, `apply_mutations`.
  - `menu_move.rs` — the «Переместить в окно →» move and its landing rules.
  - `sub_windows.rs` — live window geometry, immediate / idle passes, cross-window feedback,
    `apply_frame_detaches`.
  - `tests.rs` — GPU-free tests of the driver and the children.
- `model.rs` — ids, `PanelAnchor`, `PanelNode`, `DockLayout`, every checked mutation,
  `validate()`, `chains()`.
- `solver.rs` — `PanelSizes`, `PanelChrome`, `PanelHeaderMetrics` / `PanelHeaders`,
  `solve_with_headers` / `solve`, the shrink, and the layout constants.
- `extras.rs` — `TabExtras` (pure).
- `tab.rs` — widget #1, `PanelTab`, the per-frame declaration builder.
- `panel.rs` — widget #2, `CollapsiblePanel`: header with wrapping caption rows, body, pinned
  sections, resize grip, move zones, drop zone, context menus, transparent-until-hover gate
  (`ChromeGate`). Reports; never mutates the model, knows nothing of windows.
- `elastic.rs` — `bottom_aligned` (a body's last section at the viewport bottom through a filler
  the panel excludes from its measurement) and the `open_body` / `close_body` bracket.
- `persist.rs` — the `PanelLayout` section of `user_config`: serde mirror, decode / encode,
  `PanelLayoutWriter`. The ONLY file here that touches the disk.
- `window.rs` — `SubWindowNode`, the tear-out tension model and detach verdicts, window
  lifecycle, menu destinations and window names, idle-window hand-over, viewport id / builder.
- `drag.rs` — `DragSession`, `DraggedTab`, snap search, the sibling rule (`resolve_slot`),
  `header_rows`, `insertion_slot`, `empty_space_drop`, the three preview painters.
- `cross_window.rs` — `WindowGeometry` (shared physical-pixel frame), `window_at`,
  `address_drop`, `tab_landing`, `panel_landing`. Pure.

## Contracts and invariants
- **Both widgets are mandatory.** Every floating panel is `CollapsiblePanel` + `PanelTab`; no
  hand-rolled `Area + Frame::popup` panel, no bare `egui::Window` used as a panel.
- **One dock state per studio window, and it is the APPLICATION's** (`StudioApp::panel_dock`, lent
  to the drawing tab). Sub-window `ViewportId`s come from a per-state counter, the persisted
  `sub_windows` list is global, and pruning judges windows against that state's layouts — a second
  state would break all three.
- **The dock state must be its own borrow.** `begin` borrows it for the whole frame, so it may not
  be part of `C`; keep it disjoint from every field a body touches (a lent-in parameter is
  disjoint by construction).
- **Tab bodies reach caller state only through `C`** (`FnOnce(&mut Ui, &mut C, &mut TabExtras)`),
  never through captured borrows.
- **Extra tab state** belongs to the STATE, not to `DockLayout` («Сбросить раскладку» leaves it
  alone), is keyed program tab first, is delivered only to the drawn tab of an expanded panel, and
  raises `dirty` only on a real change (`TabExtras::set_flag`). Hosts write it outside a body with
  `set_tab_extras_flag` and bring a tab to front with `focus_tab`.
- **The solver is a pure, total function.** No egui state, I/O, logging or interior mutability;
  non-finite input is sanitized, a chain that cannot fit is returned at the area's top-left with
  `shrunk: true`. No `egui::Context` / `Ui` / `Memory` in `model.rs`, `solver.rs`, `extras.rs`.
- **Model invariants** (`DockLayout::validate`): unique panel ids; every panel holds ≥ 1 distinct
  tab and its `active_tab` is one of them; a `TabId` is in exactly one panel; a `Panel` anchor
  targets a panel of the same host without a cycle. No `&mut PanelNode` leaves the model; `edit`
  validates and rolls back.
- **Positions are refreshed from the solve and never dirty.** `write_back_positions` stores every
  solved origin so a panel whose anchor stops resolving falls back to where it was last drawn.
- **`min_size` is a shrink floor, not a request.** The only bounds that raise a request are the
  physical ones: `PANEL_MIN_WIDTH` or the caption-driven minimum width, and the measured header plus
  `PANEL_MIN_BODY_HEIGHT`.
- **A panel is as big as its LARGEST shown tab** (`plan_frame`: component-wise maximum of
  measurements or declared sizes); a measurement is compared against what the DRAWN tab
  contributed (`PanelPlan::active_request`), height only.
- **Sizes are outer sizes**, header and frame included. The one-row header (`PanelChrome`) is
  measured, one value for the dock; `COLLAPSED_PANEL_HEIGHT` is only the first-frame fallback. The
  body budget subtracts the frame's border, so the drawn panel equals the solved rect. A panel's
  width is never re-measured from what was drawn; the driver stores the width the panel ASKED for.
- **The body FILLS its budget and scrolls both axes; the measurement comes from the CONTENT.**
  `ScrollArea::both`, `VisibleWhenNeeded`, `auto_shrink([false, false])`, `min_scrolled_*` = 0; the
  reported request is `overhead + content_size.y`, never the drawn height (else a shrink or a
  bigger sibling becomes this tab's request forever). Relies on egui's floating scroll style
  (`allocated_width() == 0`); a solid style would couple bars and measurement (`panel.rs`).
- **A panel states its own height** (`ui.set_height`), or an `Area` caps it at last frame's size
  and it can never grow. **A resize is a gesture** computed from the grab-time anchor
  (`ResizeAnchor`), never `drawn_size + drag_delta()`.
- **Header rows.** Captions wrap onto rows under the first caption and never wrap their own text,
  so width -> rows -> height never feeds back. `PanelChrome` measures the first row only; what
  wrapping adds is per panel (`PanelHeaderMetrics`, cached by key + `PanelId` + shown tabs). A tab's
  stored height counts the header as ONE row. Caption floors are never given up: side-by-side
  floors wider than the area translate the chain and its far grip leaves the area (accepted).
- **Pinned sections** (`pinned_top` / `pinned_bottom`) never change the panel's height, are
  measured as overhead, cost nothing when empty, are never drawn outside the solved rect and are
  content (never faded). The bottom one lags one frame (`pinned_bottom_heights`).
- **Transparent until hover** is a per-frame declaration (never stored, never `dirty`), decided
  for the DRAWN tab (`PanelPlan::transparent`), changes painting only — never geometry — and an
  invisible panel still intercepts pointer input. `ChromeGate::shows_chrome` forces it visible
  during a gesture, a press that started inside, a chrome drag or an open popup.
- **Gestures never start before egui says "drag".** Captions and the header handle are
  `Sense::click_and_drag()`; no hand-rolled distance or time threshold belongs here, and
  `Ui::dnd_drag_source` is not used.
- **Tear-out is decided on release, never measured INSIDE the dock area** (edge docking lives
  there). One tension model for tab and panel (`window::drag_tension`, no latch); dashed contour =
  leaves the window, solid line = docks.
- **Seeding.** A newly declared tab joins a live default panel-mate, else its default panel's
  missing tabs get one new panel together, else it gets its own; placement is asked of the default
  layout first; a seeded panel never buries a live one; roots are seeded before dependants
  (`seeding.rs`). Tabs already in the layout are never moved.
- **Visibility is not deletion.** `visible(false)` and "not declared this frame" keep the slot; a
  panel with nothing to draw is dropped from the SOLVED layout only (`frame_layout`, dependants
  inherit its anchor); a hidden active tab is never overwritten. A duplicate declaration keeps the
  first and logs.
- **No two panels share one slot**, guaranteed per anchor writer: `drag::resolve_slot` for a
  gesture, `seeding::free_anchor_slot` for a seeded panel, distinct anchors by hand in the default
  layouts (the solver itself would stack them).
- **Ids never come from a caption** (`egui-docs/05-ids-and-i18n.md` §2); captions use `t!` with keys
  in every locale file.
- **`PanelDockOutput` answers for the MAIN window only** (`panel_rect` / `tab_rect` /
  `drawn_panels` / `is_empty`); a detached panel reads as "not on screen".
- **A window never claims a drop the shared frame gave to another one** (`accepts_drop(false)`,
  suppressed tear-out preview, forced pending drop — one rule in three places).
- **A sub-window is shown every frame or it ceases to exist**: `PanelDock::end` while a dock host
  draws, `show_idle_sub_windows` otherwise — exactly one of the two per frame. A window closes when
  no layout puts a panel in it or on its close button; its panels return to the main window.
- **Panels stay on `Order::Foreground`**: canvas input gating (`ms_input::Condition::PointerOnView`)
  is z-order based.
- **`dirty` means the USER changed the layout** (move, dock, tab move, collapse, resize, tab switch,
  reset); derived updates and restores never raise it.
- **A program tab's default layout names every tab it can declare**, or `persist.rs` drops the
  tab from the stored arrangement on every load.
- **A tab has no close affordance**; a panel is emptied only by moving its last tab away.
- **The widgets never mutate the layout**; the driver applies their reports through checked model
  calls.
- **Cross-target code.** No native-only dependency, no `std::fs`, no `cfg(not(wasm32))` gate on a
  caller-facing item; config I/O goes through `ms_config`. (The web build is currently not a check
  target, `PROJECT_RULES.md`; keep the code free of new native-only paths anyway.)

### Persistence (plan §5)
The arrangement lives in the self-versioned `PanelLayout` section of `user_config`, keyed by
`AppTab::key()` and by `TabId` literals; `PanelId`s are not stored. Detail and compatibility
rules: `persist.rs` header and the `Stored*` type docs.
- One writer off the GUI thread: `PanelLayoutWriter` over the shared `config_saver::ConfigSaver`
  (debounce / retry policy shared with `Window`), fed by `take_dirty_layouts` once per frame
  (`src/studio.rs`) and flushed at teardown (`src/studio/shutdown.rs`). The write is one
  `ms_docstore::update` (atomic replacement).
- Restore beats default: `install_persisted_layouts` / `install_persisted_tab_extras` run before
  the first frame and do not raise `dirty`.
- A retired `StoredAnchor` tag must keep DECODING (`CanvasControls` decodes to `Free`); retiring
  one for real needs a section version bump and a migration.
- Additive `#[serde(default)]` fields (e.g. `tab_extras`) do NOT bump
  `PANEL_LAYOUT_SECTION_VERSION` (declared in `ms_config`, re-exported here). `tab_extras` is the
  one tolerantly decoded field.
- Nothing wedges the layout: unknown stored tabs are dropped, missing declared tabs re-seeded, an
  unusable or newer section degrades to the default (a newer one is never overwritten).

**Sub-windows in the file.** The section's `sub_windows` list (`index`, outer `pos` when the
platform reports one, inner `size`) is GLOBAL, so the writer REPLACES it while merging layouts per
key; that is sound because there is exactly one dock state (one feeder) per studio window. A panel
naming an undescribed window returns to the main window; a window no restored layout uses is not
opened. Known constraint: `persist.rs` header ("UNDECODED KEYS").

**Reset.** The header context menu's «Сбросить раскладку» rebuilds the program tab's default from
the `fn` kept by `ensure_default_layout`; it restores the ARRANGEMENT only (extras stay).

## Editing map
- Panel graph and mutations: `model.rs` (+ invariant tests).
- Placement, gaps, clamping, shrink policy and priorities: `solver.rs`. Layout constants are
  single-source there; `PANEL_MIN_WIDTH` / `PANEL_MIN_BODY_HEIGHT` are shared with `panel.rs` on
  purpose.
- How big a panel asks to be, which tab is drawn, which panels are solved, transparency routing:
  `plan_frame` / `tab_request` / `frame_layout` in `frame_plan.rs`; repaint rules
  (`header_metrics_changed`, `pinned_height_changed`) and caches in `mod.rs`; the frame loop in
  `PanelDock::end` / `draw_host`.
- What a panel LOOKS like (header rows, scroll, pinned budget `scroll_budget`, resize grip,
  transparency `ChromeGate` / `chrome_opacity` / `faded_scroll_style`, submenu drawing): `panel.rs`.
  What forces visibility from outside: `force_visible` at the call site in `host_draw.rs`.
- What a caller may declare: `tab.rs` + `TabMeta` in `mod.rs`. Bottom-aligned sections:
  `elastic.rs` (+ the filler subtraction in `CollapsiblePanel::contents`).
- How a gesture DECIDES (snap, sibling rule, insertion slot — one rule, never re-derived at a call
  site): `drag.rs`; how it is SENSED: `panel.rs`; how it is applied: `panel_drag.rs`.
- When a drag becomes a detach, window lifecycle, names and menu destinations: `window.rs`
  (decisions) and `sub_windows.rs` (egui plumbing).
- Where a cross-window drop goes: `cross_window.rs`; live geometry and feedback: `sub_windows.rs`;
  applying the verdict: `drop_apply.rs`. Where a menu move lands: `menu_move.rs`.
- Where a newly declared tab's panel lands: `seeding.rs`.
- What is stored, how a stored layout is repaired, what tab extras may hold: `persist.rs`,
  `extras.rs` and the extras methods of `PanelDockState`.
