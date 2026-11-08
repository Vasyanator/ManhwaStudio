# Module: crates/ms-tab-ps-editor/src

## Purpose
Standalone Photoshop-like, single-page, layered editor exposed as the `AppTab::PsEditor`
("PS-подобный редактор") tab. Unlike Translation/Cleaning/Typing it is **not** a `CanvasView`: it
owns its own pan/zoom camera, layer stack, selection, tool set, and tiled GPU cache.

This directory is the crate root of `ms-tab-ps-editor`, re-exported by the binary from
`src/tabs/mod.rs` as `crate::tabs::ps_editor`, so every existing
`crate::tabs::ps_editor::…` path stays valid. Layer: near the top of the library stack —
above `ms-canvas` / `ms-models` / `ms-tools` / `ms-widgets` and `ms-tab-typing` (the layers
panel renders typing's text preview label), below `studio.rs` and the `page_manager` tab. It
must never name `studio` or `launcher`. `ps_editor_default_dock_layout` is `pub` because
the studio restores the stored arrangement against it (`StudioTab::default_dock_layout`).

## Architecture
Data flow for one page:

```
project page -> page_loader (worker) -> LoadedPage (source + clean ColorImage
                                         + DecodedPagePayload: user raster/text/group nodes,
                                           decoded LOCK-FREE via LayerDoc::decode_page_payload)
             -> poll_loader: brief doc lock to insert_decoded_page (NO decode under lock)
             -> LayerStack (Source + Clean base layers); sync_view_from_doc materializes the
                user raster layers + text + bands from the shared LayerDoc (source of truth)
             -> per-layer TiledTexture cache (sized to the layer image, budgeted upload)
             -> draw_canvas: composite bottom->top, each layer mapped local->page->screen
                via its LayerTransform + ViewTransform (rotated/scaled tile meshes)
tool input  -> active PsTool::interact -> ToolOutcome (dirty rect / selection change)
            -> tile invalidation; marquee drawn from Selection::outline_loops
tool worker -> PsTool::poll_workers (poll_tools, every tool, next to poll_loader)
            -> PsTool::take_actions -> apply_tool_actions -> commit_pixel_region
               (the doc push + one doc history step / the CleanOverlaysModel push)
```

PAGE-SWITCH DECODE IS OFF-THREAD. On a page switch the worker now decodes BOTH base layers AND the
persisted user-layer payload (raster PNGs + text + groups + legacy `text_info.json` migration) via the
PURE `LayerDoc::decode_page_payload` (it holds no doc `Arc`, only the dirs + the FULL chapter page-size
map). `request_page` also threads a GATED legacy `text_images/` dir into the request so a never-migrated
legacy chapter's text (the doc is the PS editor's ONLY text source) is visible: it is `Some(text_images_dir)`
only when `migrate::manifest_has_inline_text(layers_dir)` is false, computed once per chapter and cached in
`doc_legacy_text_dir_cache` (keyed by the committed layers dir) so the GUI thread never re-parses
`layers.json` on a page switch; a migrated chapter passes `None` so a stale `text_images/text_info.json`
cannot resurrect a deleted overlay. `poll_loader` takes the shared doc lock ONLY to `insert_decoded_page` (a cheap move, never a
decode) — so the doc lock is never held across a multi-MB PNG decode and the GUI stays responsive. The
raster PNGs are decoded exactly ONCE (the former double decode — `load_persisted_into_stack` plus the
doc's own decode — is gone; `load_persisted_into_stack` was removed and the stack is built from the
doc by `sync_view_from_doc`). A worker decode failure leaves the page un-inserted; it still opens with
its two base layers. GPU texture creation / `render_cache` / `node_generations` reset stay on the GUI
thread (textures cannot be created off-thread).

The two base layers project existing shared state:
- `Исходник` (source) comes from `CleanOverlaysModel::cached_page_rgba` (worker-decoded, cached) and
  is **read-only** in every respect.
- `Клин` (clean) comes from `CleanOverlaysModel::overlay_rgba` (absent overlay → transparent) and is
  **read-write**: its pixels are editable, and every edit is written straight back to the shared
  model. See «The `Клин` write-back path» below.

Base layers are STRUCTURALLY locked — never deleted, reordered, grouped or transformed, always
page-sized with the identity `LayerTransform` — and both can be hidden. Pixel editability is a
separate axis (`Layer::can_edit_pixels`): `Исходник` is immutable, `Клин` accepts paint, cut and
merge-into. In the panel `Клин` is listed ABOVE `Исходник`, matching the composite. Any number of
user `Raster` layers stack above them. Raster layers may be **smaller than the page** ("incomplete") and carry an
affine `LayerTransform` (center/rotation/uniform scale) so they can be moved, rotated, and scaled.
User raster layers are preserved per page via `saved_raster` (in-memory, session) and persisted to
disk via the shared `models::layer_model` (`{chapter}_unsaved/layers/layers.json` + per-layer PNGs,
merged into `{chapter}/layers/` on "save to project"). They are written when leaving a page
(`persist_current_page`, called from `request_page`), on save and before a page op (`flush_layers`,
also while this tab is NOT drawn), and reloaded on first visit to a page.

**The doc is the persist source.** When the shared `LayerDoc` holds the page, `persist_current_page`
persists it FROM THE DOC (`persist_page_from_doc`: `enqueue_page_save`, or one
`enqueue_page_save_dropping_raster` per uid in `deleted_raster_uids`), never from the stack. Every
committed PS edit was routed into the doc, and the doc also holds what the typing tab or an undo of
either tab changed since this tab last projected; writing the stack would put a stale placement /
stale pixels back on disk or resurrect a raster an undo dropped. The stack-sourced job (owned
`saver::PageSaveJob` with the explicit removed set, sync `save_page_rasters` without a saver, then
`mark_rasters_persisted`) remains only for a page the doc does not hold, where the stack is the only
copy. An open brush stroke is committed (one undo step) at the top of `persist_current_page` and
`flush_layers_if_dirty` (tab leave, exit), so the doc holds it before the doc-sourced persist;
`has_deferred_layer_edits` reports it as unsaved work. Likewise the projection (`sync_view_from_doc`) adopts the doc for every layer and leaves it
locally clean — except the target of an OPEN brush stroke (`brush_stroke_dirty`), whose pixels reach
the doc at the stroke's release; the saver acknowledgement is never waited for.

ASYNC PERSISTENCE: layer writes are OFF-THREAD via the doc's background saver
(`crates/ms-models/src/layer_model/saver.rs`). The per-edit `route_to_doc` flush calls `doc.enqueue_page_save`; text edits call
`doc.enqueue_page_text_save`; the effects poll (`apply_ps_raster_effects_result`) calls
`doc.enqueue_raster_effects`. The just-enqueued bytes are guaranteed on disk by the save-to-project merge-worker
barrier and the app-close drain. `layers_dirty` tracks whether the current page has an edit not yet
enqueued (set on a deferred `edit_doc_node`, cleared on any enqueue/flush); the tab-switch
`flush_layers` (in `studio.rs`) only runs when it is set (conservative — flush when in doubt). It is also
public as `has_deferred_layer_edits()`: until that flush the edit has not reached the autosave gate, so
the single-image session counts it as unsaved work. Base layers
are never part of the LAYER persistence (`persist_current_page` filters to `LayerKind::Raster`);
they project `src/` and `clean_layers/`, and a `Клин` edit is persisted by the shared clean-overlay
model's own autosave / save-to-project path instead. See `crates/ms-models/src/layer_model/` for the on-disk schema.

DISK READS AND STRUCTURAL WRITES: PS reads a page's layers from disk exactly ONCE — the page loader's
off-thread decode, inserted into the doc; every later state (rasters, text, and the PS-owned text pin
meta `LayerNode.text_pinned` / `text_pinned_by_group`) comes from the doc (`materialize_text_runtime_from_doc`
+ `sync_view_from_doc`). Band / grouping / pin writes are saver jobs: `apply_structural_edit` is the single
funnel (used by `move_band_one`, `move_group_block` and `persist_grouping`) and, inside ONE
`edit_doc_node` doc edit, enqueues `enqueue_page_band_order` / `enqueue_page_grouping`, mirrors the model
change and pushes the resulting pin meta via `set_text_pin_meta`. The saver applies a structural job
after the page's earlier raster + text + effects parts (FIFO), so `persist_current_page` before it is
enough — no synchronous `flush_page`, no disk re-read. Without a doc (or with the page not resident)
it falls back to the synchronous `persist::save_page_band_order` / `save_page_grouping`; a saver-less
doc falls back inside the enqueue.

## Files and submodules
- `lib.rs` + its split-out children: `PsEditorTabState` orchestration. `lib.rs` is the crate root and
  holds only the `mod` list, the constants (dock tab ids, panel flags and sizes, marquee limits,
  the pixel-undo tile side), every type of the tab (`PsEditorTabState`, its private aux types such as `RowSel`,
  `GroupOp`, `PanelActions`, the dock context / visibility types, the composite views, `CanvasInput`,
  `DashRun`, `PsRasterEffectsJob`) and `impl Default`. The behaviour lives in sibling files, each an
  `impl PsEditorTabState` block or a group of free functions that reach the root's items through
  `use super::*` (the root `use`s their crate-private free functions back, so siblings and the test
  modules see them unqualified):
  - `frame.rs`: `draw` (the per-frame entry) and the non-layer dock tab contents;
  - `dock_panels.rs`: `ps_editor_default_dock_layout` (re-exported `pub`), the `draw_*_tab_body`
    functions the dock calls, the «Панели…» menu;
  - `doc_sync.rs`: model injection and the doc -> view projection (`sync_view_from_doc`,
    `materialize_text_runtime_from_doc`, `route_to_doc`);
  - `history.rs`: undo/redo (gate, routing by active layer, refresh after a doc step), history
    recording helpers and the doc writers;
  - `page_session.rs`: camera hand-over, page loader, page persistence, tool / selection setters;
  - `layers_panel.rs`: the «Слои» panel (rows, selection rules, active-layer strip, panel actions);
  - `grouping.rs`: band moves, group ops and their structural-edit persistence;
  - `raster_effects.rs`: the effects editor and the off-thread effects render + apply;
  - `canvas_draw.rs`: input gate, `draw_canvas`, tool commits, render cache / composite, and the
    tab-level shortcuts with their displayed list;
  - `selection_ops.rs`: text drag, marquee, selection menu, clip ops, `merge_down`;
  - `composite.rs`: composite plan adapter, the page-rectangle composite and the as-drawn page
    sampler (`PageSampler` / `WarpedLayer`: a layer with a mesh through that mesh);
  - `bound_drag.rs`: `BoundDrag`, the flat-space drag of a layer bound to a transformation layer
    (GUI-free; used by the text drag and the transform-tool commit);
  - `raster_ops.rs`: pure raster / record helpers; `marquee.rs`: marquee decimation and dashing;
  - `tests.rs`: the crate root's unit tests (`composite_plan_tests.rs` pins `composite_steps`).
  Together they cover the seven dock tabs (see «Panels» below), canvas
  input routing, render-cache sync, the dashed selection marquee, the selection right-click
  copy/cut menu (`clip_into_new_layer`), layer/group save+load via `models::layer_model`,
  `merge_down` (`composite_to_page` flattens a raster onto the layer directly beneath it by unified
  BAND-Z — `merge_candidates_by_band_z` / `raster_below_by_band_z` / `raster_below_uid`, NOT the
  layer-stack neighbour, so a manual reorder merges the visually-below pair; the bottom-most raster
  merges INTO `Клин`, while `Исходник` is never a target and no base layer is ever the upper
  participant), and tab-local hotkeys
  (`B`/`M`/`L`/`V`, `Ctrl+D`, and undo/redo — the «Горячие клавиши» tab lists the same set,
  built next to `handle_hotkeys` so the two cannot drift).
  - **Unified layers panel** (the «Слои» dock tab → `layers_panel_body`): a Photoshop-like tree of
    compact rows (visibility eye + name + group indent), built each frame by `tree::build_unified_tree`
    into an owned snapshot so the render loop can mutate `panel_selection` without borrowing the
    stack. Collapsible/movable groups may mix rasters and texts; text overlays are interleaved by Z in
    the same tree (no separate bottom section). Multi-select: plain = replace, Ctrl/Cmd = toggle,
    Shift = range (`select_row`). A right-click menu groups the selection (`GroupOp` → `apply_group_op`
    → `persist_grouping` → structural grouping job): create / move-to-existing / ungroup / delete. Per-row detail
    (opacity, fx, merge, delete, rasterize, ▲▼) lives in the **active-layer controls strip** at the
    bottom (`draw_active_controls`, keyed on `panel_primary`). The body has NO scroll area and no
    hand-computed height reserve of its own: the dock already draws every tab body inside a bounded
    `ScrollArea::both` and sizes the panel from the CONTENT's measured height, so a nested
    fixed-height scroll area would fight that measurement. Reordering routes through the unified
    band order: `build_unified_order` (over `tree::unified_band_order`) produces the panel's own row
    order as a contiguous band order (a grouping edit's members pulled to their group's lowest
    row; every text its own `PinnedText` band), and `move_band_one` (pure core
    `band_order_after_move`) / `move_group_block` swap a band / a whole group block. Group
    visibility/opacity are DOC-level (`write_group_meta` -> `LayerDoc::set_group_meta`), because the
    typing canvas and the export fold the same groups: the eye persists at once (`route_to_doc`), an
    opacity drag writes the doc per value change (persisted on tab-switch / page-leave) and records ONE
    undo step per gesture (`group_opacity_gesture`). The text eye is doc-level too
    (`write_text_visibility` -> `set_visibility` + `flush_text_page`), so a text hidden here is hidden in
    typing and in its export ("what you see is what you save"). Collapse is panel-only VIEW state (no
    undo step) with the doc as its one owner too (`LayerDoc::set_group_collapsed` via `route_to_doc`,
    persisted at once; the stack copy is a projection). An undo / redo entry whose group or text was
    deleted is skipped by the doc history (`TargetGone`), so the keypress reaches the next applicable
    entry. The two grouping axes: `Layer.group`/`group_uid` (unified PS tree) vs typing's
    `layer_idx` text groups — kept independent so the typing tab is untouched.
- `viewport.rs`: `PsViewport` camera (pan/zoom/fit/100%, finger pan/pinch via
  `apply_touch_navigation`) and the per-frame `ViewTransform` (image↔screen mapping). Independent
  of the shared canvas engine.
- `canvas_touch.rs`: the canvas' side of `ms_input::touch` — publishes the canvas as a touch
  surface (owner `ps_editor.canvas`, no holes) and takes the frame's output; decides which of the
  finger selection and the pointer frame reach the active tool; draws the long-press marker. See
  «Finger input» below.
- `text_layers.rs`: `PsTextLayer` — display of the typing tab's overlays, projected from the shared
  `LayerDoc` (the source of truth). `sync_view_from_doc` builds/reconciles one text layer per doc Text
  node (image + geometry + group from the node); `materialize_text_runtime_from_doc` (in `doc_sync.rs`)
  creates / refreshes the runtimes with the doc-owned pin / pinned_by_group / text-group `layer_idx`
  (`PsTextLayer::meta_from_node`). PS reads NO `text_info.json` and no `layers.json` text meta. Rendering mirrors the typing tab: a deformed
  overlay draws its textured `cols`×`rows` mesh (absolute page-pixel control points mapped through the
  viewport), otherwise a plain affine quad. Deformed overlays are skipped by PS affine drag (edit them
  in typing). With the Transform tool the user can drag a text layer (translate); on release the new
  placement routes through the shared doc (`edit_doc_node` → `set_transform`) and is persisted by the
  doc's inline text flush to `layers.json` (`flush_text_page`). Kept out of `LayerStack` so raster
  tools/invariants are untouched.

Cross-tab sync: both tabs hold the shared in-memory `LayerDoc` (`set_layer_doc`, created in `studio.rs`),
the source of truth for per-page layer MODEL state. Raster/text MODEL edits route through it
(`route_to_doc` / `edit_doc_node`). The band-order / grouping / pin ops enqueue their structural edit
(`apply_structural_edit`, see «DISK READS AND STRUCTURAL WRITES») and mirror the same change onto the
doc in-memory — group
create/assign/ungroup/delete via `add_group`/`set_group`/`remove_group`, a single-band intra-group
move via `reorder_node_one`, a group-block move via `reorder_group_block`, and any wider reorder
(ungrouped block-hop, grouping reorder, pin/unpin) via `set_z_order` over the expanded node order
(`expand_order_to_node_uids`). Either way the edited page's `LayerDoc::page_revision` advances (no disk
round-trip needed for cross-tab sync). Each frame `refresh_view_if_doc_version_changed` re-projects the
active page (via `sync_view_from_doc`, preceded by `materialize_text_runtime_from_doc` so a text node
created in the typing tab has a runtime) when `(active page, its page revision)` differs from
`last_projected_revision`; an edit of another page never re-projects it. The edit funnels
(`route_to_doc`, `edit_doc_node`) call `mark_page_changed(page)` only when the edit did not already
advance that page's revision, so one edit is one step. The old disk-revision counter / app bridge are gone. Limitation: editing is
tab-switch-driven (the idle tab isn't mid-edit); the same node is not edited live in both tabs at once.
- `layers.rs`: `LayerStack`, `Layer`, `LayerKind`, `LayerTransform` (center/rotation/scale + local↔
  world helpers); base-layer invariants, add/remove/reorder, `add_raster_layer_image` (paste a
  composited region at a transform), `active_transformable_mut`, and per-page raster stash/restore.
  Also `LayerGroup` and single-level grouping: a raster layer carries an optional `group`; a hidden
  group hides its members and its opacity multiplies theirs (`layer_visible` / `layer_opacity`
  resolve this at composite time). Groups are stashed/restored per page alongside raster layers and
  persisted in `layers.json` (`group_uid` per node + a `groups` list).
- `selection.rs`: `Selection` binary page-sized mask, its tight `bounds`, and the boundary
  `outline_loops` the marquee is drawn from. Rectangle + polygon (lasso) geometry is combined
  through `SelectionOp` (`Replace`/`Add`/`Subtract`/`Intersect`, Photoshop's four modes) by
  `apply_rect` / `apply_polygon`; `set_rect` / `set_polygon` are the `Replace` wrappers. The
  loops are TRACED FROM THE MASK along pixel edges (a staircase on the integer grid, one closed
  loop per connected component and one per hole, collinear runs merged), NOT the raw input path —
  so the marquee states exactly which pixels are selected. Mask writes stay allocation-free: the
  "mask is zero outside `bounds`" invariant lets every op touch only the affected bbox, and
  `Intersect` clears the complement by streaming the spans `fill_polygon_spans` emits in
  increasing `y`/`sx` rather than building a second page-sized buffer.
- `tools/`: `PsTool` trait + context (carries the frame `ViewTransform`, the frame modifiers, the
  Esc / Backspace edges, and — for the brush's Alt + right-drag HUD — the raw `secondary_down` state
  and the frame `pointer_delta`); rectangle + lasso selection, the Photoshop-like round brush
  (paints in layer-local space), `transform.rs` (move/rotate/scale gizmo) and `patch.rs` (the
  «Заплатка» region tool, hosting the shared `crate::tools::patch` core). `PsToolSection` groups
  the tools into the toolbar's Кисти / Выделение / Манипуляция sections at DRAW time — `self.tools`
  is never reordered, because `active_tool_idx` indexes it.
- `tree.rs`: pure builder for the unified layers panel. `build_unified_tree(stack, text_layers,
  surfaces, bands)` joins raster layers + text overlays + transformation layers + groups into one
  `Vec<TreeItem>` (group headers + indented leaves) ordered top-to-bottom by the unified Z. The leaf order is asked from the same
  owner the canvas draws with (`ordering::composite_plan`, every item passed as an order-only item:
  visible, opaque, ungrouped — hidden rows stay listed), so panel order == composite order,
  including unpinned doc texts and equal-Z ties. `ordered_user_rows` is the one builder of that
  order; `unified_band_order` derives the structural band order from it (tests in
  `composite_plan_tests.rs`). The two base leaves close the list (they are the composite's
  bottom) but are emitted in REVERSE stack order, so `Клин` sits above `Исходник` — the `LayerStack`
  vector itself is never reordered, because its raw order is load-bearing for `draw_composite`.
  A base leaf IS keyed (`RowSel::Base`) so it can be the panel's primary row; the structural lock
  that keeps it out of grouping, reordering and deletion is stated per consumer — see «The panel's
  active row» below.
  A group is a maximal contiguous same-`group_uid` run (the
  contiguity invariant is enforced at write time in `persist::save_page_grouping`).
- `layer_render.rs`: `TiledTexture` — per-layer tile grid (sized to the layer image), dirty
  tracking, budgeted upload, and transform-aware mesh draw. Each grid also owns the
  `TextureOptions` its tiles are uploaded with; `set_options` switches it and marks every tile
  dirty ONLY on a real change, so the existing budgeted uploader re-uploads over a few frames. A
  second `TextureHandle` per tile (the canvas' `studio.rs::TextureTile` pattern) is deliberately NOT
  used here: `render_cache` is not registered with `memory_manager`, so dual handles would be
  untracked, unevictable GPU memory (~+122 MB for the two base layers of a tall page).
  Also `draw_page_checkerboard`: the page's transparency board is the studio's
  `ms_theme::checkerboard::CANVAS` preset (one textured quad); no board palette lives here.
- `studio_tab.rs`: `impl ms_studio_tab::StudioTab` — only `default_dock_layout`
  (`ps_editor_default_dock_layout`, the same `fn` item `ensure_default_layout` gets). The other
  hooks stay no-ops: no shared source-page window, no root-driven GPU eviction, no hotkey hook
  (`handle_hotkeys` stays an ordered call from the root's draw arm). Its test owns the dock-builder
  identity + `TabId` coverage assertion.
- `page_loader.rs`: background worker producing the two base-layer images for a page.
- `correction/`: the VIEW-ONLY «Коррекция» panel — its model and maths (`model.rs`, GUI-free and
  GL-free), the `egui-shader-layers` preset layer that renders it (`shader.rs`, no GL of its own)
  and the panel body plus its reusable parameter card (`ui.rs`). Own `MODULE_README.md`; it never writes
  pixels, the doc or the saved project.
- `edit_op.rs`: the PS side of the shared layer history: `raster_pixels_diff` (the region-bounded
  `RasterDiff` a raster pixel edit records, built from `base_image` → `image` before the push),
  `copy_region_premul`, and `layer_edit_kind_label` (the localized caption of every
  `LayerEditKind`, shown in the «Горячие клавиши» tab). The ops themselves live in
  `ms_models::layer_model::history`.

## Panels: seven dock tabs over a full-area canvas
This tab hosts the app-owned panel dock (`crates/ms-widgets/src/panel_dock/`) and is its first NON-canvas
consumer. There are no static `egui::Panel`s: the canvas fills the whole program-tab area as the
BACKGROUND and seven floating dock tabs sit over it.

| tab id (stable, non-localized) | caption key | body |
|---|---|---|
| `ps_editor.main` | `ps_editor.tab.main` | TWO wrapped rows: page switch, «Вписать» / «100%», zoom readout, load / effects spinners, `load_error`; then the «Сглаживание» / «Сетка пикселей» view toggles. Plus the «Панели…» menu |
| `ps_editor.tools` | `ps_editor.tab.tools` | the tool selector grouped by `PsToolSection::ORDER`, plus «Выделить слой полностью» / «Снять выделение» |
| `ps_editor.active_tool` | `ps_editor.tab.active_tool` | the active tool's `options_ui`, or `ps_editor.active_tool.no_options` when `PsTool::has_options` is false |
| `ps_editor.hotkeys` | `ps_editor.tab.hotkeys` | the active tool's `hotkey_rows`, then `ps_editor_common_hotkey_rows` |
| `ps_editor.layers` | `ps_editor.tab.layers` | `layers_panel_body` + `draw_active_controls` |
| `ps_editor.correction` | `ps_editor.tab.correction` | «Коррекция»: the VIEW-ONLY colour correction, `correction::correction_panel_body` (see `correction/MODULE_README.md`) |
| `ps_editor.tool_panel` | the ACTIVE TOOL's own `PsTool::title` | the active tool's `PsTool::draw_main_panel`, shown only while it answers `wants_main_panel` |

The tab ids are PERSISTENCE identities (they key the panel inside `user_config.json` and inside
`PanelDockState`), so they stay non-localized literals — a §A9 i18n exclusion
(`dev-docs/i18n_exclusions.md`).

**Default arrangement** (`ps_editor_default_dock_layout`, registered through
`StudioTab::default_dock_layout` in `studio_tab.rs`): two columns. Left — «PS редактор» on the viewport's left
edge, «Инструменты» below it, «Выбранный инструмент» below that. Right — «Слои» on the viewport's
right edge, then «Горячие клавиши» under it and «Коррекция» under THAT — a chain, not two panels on
one target: `solver::place_outside` is a pure function of the target rect and does no occupancy
check, so two panels sharing a target, edge and align solve to the SAME rect and the second is
buried unreachable (the solver's own «THE SIBLING CONTRACT» test pins that failure).
No size is pinned there; each tab declares its own
`min_size` / `initial_size` per frame. The builder must name EVERY tab this program tab can
declare: `panel_dock::persist` resolves stored tab keys against it.

**Visibility.** Five booleans, all defaulting to `true`, live in the MAIN tab's `TabExtras` bag
under `panels.tools` / `panels.active_tool` / `panels.hotkeys` / `panels.layers` /
`panels.correction`. They are read off
the dock state BEFORE the tabs are declared (`PsEditorPanelVisibility::read`) — reading them from a
body would show a hidden panel for one frame — and written back from the main tab's body, which is
the only one declared with `show_with_extras`. That write is what raises `changed` → `dirty` → the
persistence write; no other machinery is involved. All seven tabs are declared on EVERY frame
regardless: a hidden tab keeps its slot, a skipped declaration would lose it. «PS редактор» is never in
the menu — the menu lives in it, and neither is the TOOL panel: it belongs to whichever tool is
active, so its visibility comes from `PsTool::wants_main_panel` rather than from a stored flag, and
its caption is that tool's own `PsTool::title` (which is why no `ps_editor.tab.*` key backs it). No
shipped tool asks for it, so it is declared but never drawn today.

**Frame order** (`PsEditorTabState::draw`, which takes the app's `&mut PanelDockState` as a lent-in
parameter): `poll_loader` → `poll_tools` (every tool's own worker channels) → resolve ONE
`area_rect` (used as both the `DockArea` rect and the canvas rect) →
`ensure_default_layout` → read the visibility flags and the active tool's `wants_main_panel` →
build `PsEditorDockCx` → declare the seven
tabs → `dock.end` → hand `PanelDockOutput::drawn_panels` rects to the active tool
(`PsTool::set_panel_rects`), store them in `panel_rects` and apply the
deferred `PanelActions` → draw the effects-editor window → draw the canvas LAST over `area_rect` →
`apply_tool_actions`.
The canvas still ends up UNDERNEATH: panels live on `Order::Foreground` areas while the canvas
paints into the `Ui`'s `Order::Background` layer and egui composites by layer order, not by call
order (`egui-docs/06-overlays.md`). Drawing it last is what lets the input gate use THIS frame's
panel rects instead of the previous frame's.

`PsEditorDockCx` lends `&mut PsEditorTabState` as a whole rather than disjoint field borrows: every
body needs the tab state, and the dock's own frame-long borrow is of the LENT-IN `PanelDockState`,
so the two are disjoint by construction. The layers body still defers its mutations through the
tab's existing `PanelActions`, applied after `dock.end`.

**Input gating.** `canvas_pointer_occluded` = an open popup, or `pointer_in_any_panel` over this
frame's `panel_rects`, or anything above `Order::Background` at the pointer; `draw_canvas` ORs in a
fourth term, the ACTIVE TOOL's own `PsTool::captures_canvas_pointer`, for a tool that puts an
interactive surface on the canvas. It gates `hovered`,
and through it the wheel, the zoom anchor and the routing to the active tool. Panning is
deliberately NOT gated: the gate answers where the pointer is right now, and a pan begun on bare
canvas must survive the pointer crossing a panel. Neither is `handle_hotkeys`, which never consults
the gate — so an on-canvas tool surface can never disable undo/redo, and nothing that could may be
added beside it (the cleaning tab's whole-canvas `block_canvas_zoom` is exactly that mistake,
`tabs/cleaning/tools/MODULE_README.md`).

The same gate hides the ACTIVE TOOL'S CURSOR PREVIEW: `overlay_pointer` (pure, unit-tested) drops
`draw_overlay`'s pointer when it is occluded and `PsTool::gesture_in_flight` is false, on top of the
`rect.contains` filter it keeps. Gating input alone left the brush circle painted under a panel over
a canvas that refused the click. The in-flight term is asked of the TOOL and must never be replaced
by `input.primary_down`: a press that BEGINS on a panel holds the button down too and the tools
correctly refuse it, so that substitution reintroduces the bug in exactly the reported case.

**The brush's keys and its eyedropper are the TAB's, not the tool's.** A tool never sees an
`egui::Context`, so `PsEditorTabState::brush_shortcuts` decodes every brush key once per frame and
forwards it to `BrushTool`; `BrushTool::hotkey_rows` publishes the same list to the shortcut panel,
and the two must be edited together. Two rules the dispatch depends on:
- It is suppressed while a widget holds keyboard focus, exactly like `handle_hotkeys`. Without that
  guard, typing into the brush panel's own `WheelSlider` also resized the brush.
- `[` and `Shift+[` must mean different things, so the frame's key EVENTS are scanned and compared
  with `Modifiers::matches_exact` (`collect_brush_key_actions`, pure and unit-tested).
  `InputState::key_pressed` ignores modifiers entirely and `consume_key`/`consume_shortcut` match
  with `matches_logically`, which ignores an extra Shift — neither can separate the two.

Alt + LEFT click/drag is the brush EYEDROPPER and it also lives in the tab
(`sample_visible_composite`): sampling the visible composite needs the unified band Z order
(`self.bands`), which `PsToolContext` does not carry. It takes TWO guards for the eyedropper and a
stroke never to act on the same gesture, because each covers one direction: `BrushTool` stands aside
for the whole button hold whenever Alt was down at the PRESS, and the tab refuses to sample while
`PsTool::gesture_in_flight`, which is Alt pressed in the MIDDLE of a live stroke — without it the
brush colour is resampled every frame while the stroke re-composites with it, and one soft stroke
comes out multi-coloured.

Alt + RIGHT drag is the brush's size/hardness HUD, and it forces one guard on the canvas:
`draw_selection_menu` takes a `hud_gesture_possible` flag and returns early. `Popup::context_menu`
opens itself from `Response::secondary_clicked`, and a short right-drag on this
`Sense::click_and_drag` canvas still registers as a click, so the only way to keep the copy/cut menu
out of the gesture is not to call it that frame. The flag is `alt && the brush is active`, scoped to
the tool that owns the gesture: under the lasso or the transform tool Alt+right-click is an ordinary
right-click and must still open the menu.

**Finger input** (`ms_input::touch`, routed in the shell's raw-input hook). A finger that
starts on bare canvas is CLAIMED by the router and never reaches egui's pointer, so none of the
mouse paths above (tools, wheel, Space/middle pan, the occlusion gate) ever sees it. `draw_canvas`
calls `canvas_touch::publish_and_take` every frame a page is resident and:
- applies `TouchOutput::navigation` through `PsViewport::apply_touch_navigation` AFTER the mouse
  camera input and BEFORE `viewport.transform`, so the frame is drawn with the moved camera;
- routes `TouchOutput::selection` to the active tool's `PsTool::touch_selection` INSTEAD of
  `interact` while `PsTool::accepts_touch_selection` (the rect marquee and the lasso): the finger's
  button is held but invisible, so `interact` would abort the outline. On the frame the selection
  is Cancelled both run (cancel first, outcomes merged with `ToolOutcome::merged`), so the
  mouse/pen press that cancelled it starts its own drag (`canvas_touch::tool_frame_route`). The surface's
  `long_press_selection` is that same answer, so under any other tool a long-press drag pans;
- passes `TouchOutput::long_press_at` to `draw_selection_menu`, which opens the copy/cut menu
  through `ms_input::touch::context_menu_popup` — the one open path for the secondary click
  and the long-press. `hud_gesture_possible` (Alt + brush) suppresses only the mouse path;
- draws `canvas_touch::draw_long_press_marker` at `TouchOutput::long_press_armed_at`.
The surface has no holes: dock panels and popups are `Area`s above `Order::Background`, and the
router never claims a touch there. The patch tool's outline is NOT an `Area` — a bare
`ctx.layer_painter(Order::Middle)` (`ms_tools::patch`) — and `Context::layer_id_at` never reports a
layer without area state, so a finger over the outline is claimed like bare canvas and needs no
capture registration (pinned by the `ms_input::touch` test `bare_layer_painter_does_not_block_a_claim`).
A future tool that opens a real `Area` over the canvas must register it through
`ms_input::touch::publish_capture_layer` under the canvas' owner id (`canvas_touch::owner_id`) to keep
the finger panning there.

**The hint grid is a deliberate local duplicate.** `draw_hotkey_rows_grid` re-implements the
canvas' `CanvasScene::draw_hint_rows_grid` in ~10 lines. That helper is private to the canvas impl,
this tab is not a canvas tab, and lifting it into a shared widget would be a refactor of another
subsystem for no gain here. The duplication is recorded here so it stays deliberate.

## Undo/redo (ONE chronology over the shared layer history and this tab's `Клин` strokes)
- The tab keeps NO undo stack of its own. User layers record into the chapter's ONE layer history
  inside the shared `LayerDoc` (`ms_models::layer_model::history`: `LayerEditOp`, `LAYER_UNDO_LIMIT`
  steps and a byte budget), shared with the typing tab. It is per chapter: a page switch keeps it,
  every op names its page, and an undo may change a page that is not shown. `Клин` strokes (every
  `write_clean_region_to_model`: brush, region tools, cut, merge-into) are recorded by
  `CleanOverlaysModel::replace_region_stamped` in the clean model's history, STAMPED with the layer
  history clock (`LayerDoc::history_clock`) at the time of the stroke.
- **One chronology** (`history.rs` `undo` / `redo`, rule `next_history_source`): a keypress takes
  the most recent action, whatever layer is active. Undo compares the doc's top entry stamp
  (`peek_undo_seq`) with the stamp of this tab's stroke on top of the clean stack
  (`peek_undo_stamp`): a doc entry stamped above the stroke's clock is newer. Redo takes the older
  of the two redo tops (the one undone last). Typing edits are part of the doc history, so a typing
  edit newer than a PS stroke is "most recent" too. A cleaning-tab stroke (unstamped) on top of the
  clean stack is never undone here: the keypress takes the doc step if any, and a notice
  (`history_notice`, «Горячие клавиши») says this tab's strokes beneath it are out of reach until it
  is undone in the cleaning tab. A clean step is applied only while its stamp is still on top
  (re-checked under the model lock); when it changed the shown page the `Клин` layer is refreshed in
  place (`refresh_clean_layer`, whole-page copy, `mark_all_dirty`) and the model revision adopted
  under the write path's rule. A NEW PS edit ends the redo future of BOTH histories (linear
  undo): a doc step recorded from PS (`route_to_doc` / `edit_doc_node` see the history clock move,
  or `record_doc_edit`) drops this tab's stamped strokes from the clean redo
  (`discard_stamped_redo`: the first stamped entry in redo order and everything after it; an
  unstamped cleaning-tab step redone before it stays); a stamped stroke clears the doc redo
  (`LayerDoc::clear_redo`; the clean model's own record already cleared its redo). A typing-side
  doc edit clears only the doc redo, as any record does.
- **Undo gate**: refused while a gesture lives only in this tab — a brush stroke union, a text drag,
  an open layer or group opacity drag, an effects render in flight or queued (`history_blocker`) —
  and at the key dispatch while the pointer button is held (a transform / deform drag; its press
  snapshot is not a reliable gate). An effects render that lands after its raster moved is dropped
  (`doc_placement_matches`), never writing its job-start placement back.
- **A doc step persists itself** (`UndoOutcome::persist`); the tab never persists after one. It
  mirrors a raster drop / re-add into `deleted_raster_uids` and re-projects the shown page
  (`materialize_text_runtime_from_doc` + `sync_view_from_doc`, which adopts the doc).
- **Recording sites** (observer style, inside the same doc lock as the mutation where possible;
  nothing is recorded when the doc did not take the edit or nothing changed):
  - raster pixels: `commit_pixel_region` builds `edit_op::raster_pixels_diff` from `base_image`
    (before) vs `image` (after) over the edit's union BEFORE the push, then records `RasterPixels`;
  - placement: transform / deform tool release (`commit_transform_gesture` /
    `commit_deform_gesture`) and the text drag release settle through `settle_layer_placement`
    (`LayerDoc::set_layer_placement`, the doc's replaced placement is `before`, the resolved one —
    binding included — is `after`) as ONE `Geometry` step; the tool gestures record only when the
    press snapshot shows a change. Never `set_node_geometry` for a gesture: it writes a placement
    verbatim, and a `NodeGeometry::new` value would silently UNBIND a bound layer;
  - adds (`record_node_add`: panel add, copy / cut, rasterize) and deletes (panel delete, the text
    a rasterize removes): `NodeLifecycle` with `node_snapshot` right after the add / right before
    the delete; a cut also records one `RasterPixels` per cut source raster
    (`edit_op::whole_image_diff`). A rasterize is therefore two steps;
  - raster and text eye: `Visibility`; raster opacity drag: ONE `Opacity` per gesture
    (`opacity_gesture`); group eye and group opacity drag: `GroupMeta` (`group_opacity_gesture`).
- **Not undoable here**: merge-down, bake, effects, band / group reorders and grouping (no `ZOrder`
  is recorded by this tab), base-layer visibility and the active row (view state). These edits are
  NOT recorded, so an older entry of a node they removed is skipped as `TargetGone`; one of a node
  they changed applies its delta over the changed state.
- The «Горячие клавиши» tab shows what the keys act on now (`history_status_lines`): the caption of
  the step each key takes under the chronology (`edit_op::layer_edit_kind_label`, or a `Клин`
  stroke) and the last notice. A pixel step has one generic caption (the tool is not recorded).
- Hotkeys (`handle_hotkeys`): Ctrl/Cmd+Z = undo, Ctrl/Cmd+Shift+Z or Ctrl/Cmd+Y = redo, raw input
  (this tab is not input-migrated), after the focus early-return.

## Contracts and invariants
- **The user-layer composite order, visibility and group fold have ONE owner:
  `ms_models::layer_model::ordering`.** `sync_view_from_doc` builds `self.bands` with
  `ordering::doc_page_bands`; `draw_composite` turns the stack's user rasters (stack order, their OWN
  visible/opacity + unified `group_uid`) and `text_layers` (creation order, opacity 1.0) into
  `CompositeItem`s and draws `ordering::composite_plan` through the pure adapter `composite_steps`
  (tests: `composite_plan_tests.rs`). So: band Z first, a raster below a text at equal Z, equal-rank
  ties by input order (newest text on top, never page-Y), text band lookup uid-first, group opacity
  clamped to `[0, 1]`, an unknown group uid folds as visible / 1.0. Every node-keyed band-Z lookup
  (`merge_candidates_by_band_z`) goes through `ordering::band_z`; the layers tree and the
  structural band order (`tree::ordered_user_rows` -> `build_unified_tree` / `unified_band_order`)
  and the eyedropper (`sample_visible_composite`, via `composite_steps` with no texts) take their
  order from the owner too, so ▲▼ and grouping ops act on the neighbour the user sees. A structural order names every text as its own `PinnedText` band, so ▲▼ works for an
  unpinned text too and any move / grouping op persists every text of the page pinned at its
  visible Z (`persist::apply_band_order`); ungroup / group delete only clear `pinned_by_group`.
  There is NO pin toggle: text order is set only by ▲▼. The on-disk `pinned` / doc `text_pinned`
  flags stay readable for compatibility and are rewritten only by those structural edits. The two BASE layers stay outside the plan (drawn first, view-only visibility/opacity via
  `LayerStack::layer_visible` / `layer_opacity`). Do not re-implement ordering or the fold here.
- **The panel's active row: `panel_primary` is always `Some` while a page is loaded, and always
  names a row that exists in the current tree.** The editor's model already guarantees an active
  layer (`LayerStack::active` is a plain `LayerId`, `Клин` on a fresh page); this is the PANEL half
  of it, so the active layer is visibly selected and the controls strip always has a subject.
  - `normalize_panel_primary` is the single enforcer. It re-points a `None`/dangling primary at
    `LayerStack::active_id()` and prunes stale rows out of `panel_selection` / `panel_anchor`. It
    runs at the tail of `sync_view_from_doc` (the choke point every doc-driven row removal passes
    through: raster delete, text rasterize, group delete, undo/redo lifecycle), after the page-load
    projection in `poll_loader` (also correct when a failed worker decode makes that projection
    return early), and after the no-doc removal fallback in `apply_panel_actions`. `merge_down`
    instead assigns `active_row_sel()` directly, because its `set_active` runs AFTER the projection
    that already normalized.
  - The highlight rule is "in the multi-selection OR the primary row" (`row_is_selected`). The
    primary term is load-bearing: a page load seeds `panel_primary` while deliberately leaving
    `panel_selection` empty. A COLLAPSED group header borrows the highlight of a primary row hidden
    inside it (`group_row_is_selected`), since a collapsed group emits no member rows.
  - Base rows are SELECTABLE but STRUCTURALLY LOCKED, and the lock is now explicit at each consumer
    rather than implied by the absence of a `RowSel`: `select_row` makes a base row a solo primary
    and clears the multi-selection whatever the modifiers; `selectable_row_order` keeps base rows
    out of the Shift range; `draw_leaf_row` returns before the grouping context menu; `move_band_one`
    and `apply_group_op` refuse `RowSel::Base`; `draw_active_controls` gives it an arm with no
    delete / merge / bake / fx / ▲▼. `RowSel::is_base` is the one predicate they all ask.
  - The base arm exposes only the name and OPACITY. Opacity is genuinely honoured for base layers by
    `draw_composite` (via `LayerStack::layer_opacity`) and is VIEW-ONLY session state exactly like
    base-layer visibility — base layers are not doc nodes and are not persisted, so nothing routes
    to the doc and nothing is recorded in the history.
  - The primary row is view state: an active-layer change is NOT a history step and is not undoable,
    the same class as base-layer visibility.
- GUI thread never decodes images or holds the model lock across decode: that is `page_loader`'s
  job; the model lock is released before `image::open`.
- **Pixel inspection is MANUAL here and shares its machinery with the canvas tabs.** Cleaning
  switches NEAREST sampling and the pixel grid on automatically above
  `canvas::PIXEL_INSPECTION_MIN_DEVICE_PX`; this tab exposes the same two notions as the
  «Сглаживание» / «Сетка пикселей» checkboxes of «PS редактор». Both are plain `bool`s on
  `PsEditorTabState` (`smoothing_enabled` defaults to `true`, `pixel_grid_enabled` to `false`) and
  are NOT persisted — per-session viewing aids, like everything else in this tab's UI state except
  the dock arrangement and its panel-visibility flags. Three rules hold:
  1. **One sampling mode for the whole tab.** `layer_texture_options()` is the single decision;
     layer tiles (`TiledTexture::set_options`, reconciled for EVERY cache entry before the budgeted
     upload sweep, never inside it) and typing text overlays (`PsTextLayer::draw`) both follow it,
     so a magnified page does not SETTLE with smoothed text over un-smoothed art. It is not
     instantaneous: a text overlay re-uploads in one frame while layer tiles spread over several at
     `TILE_UPLOAD_BUDGET_PER_FRAME`, so a flip is visible as a brief sweep — which is why
     `upload_layers` requests the frames that finish it. `PsTextLayer` stores its `TextureOptions`
     next to its handle, because the handle survives a re-projection by uid.
  2. **The grid is one late overlay pass**, drawn from `draw_canvas` right after the «Коррекция»
     pass — never inside a layer. Same contract as `canvas/scene.rs::draw_visible_pixel_grid_overlay`.
  3. **The grid keeps the zoom gate even under a manual checkbox.** The checkbox states intent;
     `canvas::pixel_inspection_recommended_for` remains as a cost and legibility guard (below the
     threshold the grid is a solid grey field costing tens of thousands of segments). The checkbox
     therefore stays ENABLED at any zoom and simply shows nothing until the zoom suffices.
- **«Коррекция» is VIEW-ONLY and is the project's only GPU shader pass** (`correction/`, own
  `MODULE_README.md`). `CorrectionState` on `PsEditorTabState` is a per-session viewing aid beside
  `smoothing_enabled` / `pixel_grid_enabled` and is likewise NOT persisted; no code path in it
  writes a layer buffer, the shared `LayerDoc`, `layers.json` or `CleanOverlaysModel`.
  - **Draw order.** `draw_correction_pass` runs in `draw_canvas` BETWEEN `draw_composite` and the
    pixel-grid pass, on a painter clipped to `page_rect ∩ canvas rect`. So it corrects the page
    composite and the checkerboard under it, and never the pixel grid, the selection marquee, the
    selection menu or the tool cursor — those are deliberate legibility devices.
  - **Why a shader.** egui's fragment stage is a multiply and its blend stage is fixed
    `(ONE, ONE_MINUS_SRC_ALPHA)`, so every egui-reachable composition is `out = M*c + B` with
    `M >= 0, B >= 0`; contrast pivoted on mid-grey needs a NEGATIVE offset.
  - **Rendered by `egui-shader-layers`** (crates.io, glow backend): a `ShaderLayer` running
    `presets::brightness_contrast`. This crate owns no GL objects; the binary installs the backend
    at window creation and destroys it in the main window's `AppShell::on_exit` (`src/shell/mod.rs`). A missing or failed
    backend makes the panel say the correction is unavailable; it never silently draws nothing.
- **The pixel grid is a PAGE grid, and that is an accepted limitation.** Page px == source px for
  the two base layers, which are permanently identity-transformed (`layers.rs::is_transformable`),
  so the lines coincide with their texels exactly. A user raster layer that is rotated, scaled or
  deformed has its own texel grid and will NOT align to the page grid. Do not compensate: a
  per-layer grid would need non-axis-aligned lines, which `tessellate_path` blurs, and thousands of
  them per layer.
- **Default layer/group names are persisted, so they must stay non-localized literals.** A raster
  layer's `name` and a group's `name` round-trip through `layers.json` (`persist_current_page` →
  `saver::OwnedRasterLayer`/`GroupMeta`; reloaded by `sync_view_from_doc`). The default-name literals
  — `format!("Слой {n}")` (`layers.rs::add_raster_layer`), `format!("Группа {n}")`,
  `format!("Запечён: {name}")`, and the clip names `"Копия"`/`"Вырезка"` — are therefore left as
  stable Russian literals and NOT routed through the `t!`/`tf!` UI catalog (a §A-class i18n exclusion;
  see `dev-docs/i18n_exclusions.md` §A). Base-layer names (`"Исходник"`/`"Клин"`) are display-only —
  `persist_current_page` filters to `LayerKind::Raster` — so they ARE localized.
- Non-destructive raster effects render off the GUI thread. `apply_effects_to_raster` parses the
  chain, clones the pre-effects base ColorImage (dropping the stack borrow first), and spawns
  an owned `PsRasterEffectsJob` whose `run` calls the expensive `apply_effects_to_color_image`. A render
  already in flight stashes the latest request in `pending_raster_effects` (latest-wins).
  `poll_ps_raster_effects_jobs` (called once per frame from `draw`) consumes the result and does the
  cheap GUI-side apply — recenter anchoring, `edit_doc_node` routing (swap base/display/effects +
  bump generation), reversible `persist::update_raster_effects` (base PNG untouched), `render_cache`
  drop — then re-dispatches any stashed request. This mirrors the typing tab's
  `apply_raster_effects_edit` / `render_raster_effects` / `poll_raster_effects_jobs` trio. The base
  PNG is never rewritten by effects; only the `_fx` rendered PNG is, so the chain stays reversible.
- **The `Клин` write-back path.** `LayerKind::Clean` is the ONLY base layer whose pixels change, and
  every such change goes through the single helper `write_clean_region_to_model(page_idx, x, y, w, h)`
  — used by the brush commit, the selection cut and `merge_down`. The model records every accepted
  write in its own undo history, which is what a `Клин` undo steps (see «Undo/redo»). Its obligations:
  1. Push only the given rect via `CleanOverlaysModel::replace_region`. A ribbon page can be
     ~800×19000 px, so the full buffer is never sent; the brush passes the stroke's accumulated
     `brush_stroke_dirty` union, the cut passes the selection bounds, and a merge passes the upper
     layer's page footprint (`page_footprint_rect`) — the only region a merge can change, because
     `composite_to_page` reproduces `Клин` unchanged wherever the upper layer samples transparent.
     That bound matters: the whole-page write it replaces meant two full-page RGBA copies plus a
     tiled zstd diff of both, on the GUI thread and under the model lock the autosave worker shares.
     An upper layer that genuinely covers the page still costs a whole page — inherent to the merge.
  2. The `chunk` is a raw crop of the premultiplied `Layer::image`; the model converts to straight
     RGBA itself.
  3. Write to the model FIRST; commit local state (`base_image` mirror, `pixels_dirty`) only after
     the model accepted. A rejected write must not leave the edit alive only in this tab's stack,
     where the next reload kills it unnoticed. Every failure path logs with page and rect.
  4. Re-establish `base_image == image` over the same rect — the brush reads the pre-stroke pixels
     from `base_image`.
  5. Refuse the write when `CleanOverlaysModel::overlay_size(page_idx)` differs from the stack's
     page size: `replace_region` normalizes to the model's size and SCALES the chunk into it,
     landing a stroke misaligned. That legacy mismatch is the state `page_loader` answers with a
     transparent page-sized `Клин`, so it is reachable. `overlay_size` reports the REMEMBERED size
     rather than a materialized buffer's, so a detached page (no buffer, size still remembered and
     still driving the rescale) is covered too.
  6. Adopt `last_overlay_revision` from the model IN THE SAME LOCK SCOPE, but ONLY when it still
     equals the revision read immediately before our own `replace_region`. `sync_view_from_canvas`
     reloads the page whenever the model revision differs from ours, so adopting our own bump keeps
     a stroke from costing a redundant full-page reload — but adopting UNCONDITIONALLY also swallows
     any foreign bump that landed while this tab was away (the page manager's clean-attach worker
     writes from a thread), permanently suppressing the reload that would surface it. The tab
     resyncs only on tab entry, so that window is the whole session, not one frame — which is why
     `canvas::overlay_runtime::replace_overlay_region` can adopt unconditionally and this cannot.
     Declining to adopt never costs the user's work: the model already holds the write and the
     reload restores it from `overlay_rgba`.
  Disk persistence is NOT this tab's job: the app-level autosave worker and save-to-project own it.
  `Исходник` is never written back under any circumstance.
- Base-layer VISIBILITY is view-only session state: neither base layer is a doc node and neither is
  persisted (`persist_current_page` filters to `LayerKind::Raster`), so `apply_panel_actions` writes
  `Layer::visible` straight onto the stack — no doc route, no history step.
  `draw_composite` honours the flag for base layers, which makes that sufficient.
- **Compositing a page RECTANGLE is `composite_rect`, and there is one copy of it.** The order and
  the per-layer opacity are resolved ONCE by `visible_layers_bottom_to_top`, then the rectangle is a
  pure buffer walk sampling each layer through its transform (`sample_layer_world`); an optional
  `Selection` masks it. Both ROI consumers use it — selection copy/cut and the patch tool's ROI
  composite and backdrop — so neither can drift from the other. Which PART of the stack a composite
  covers is a named `CompositeBound`, never an index computed at the call site: `Below(idx)` is the
  backdrop a pixel written into that layer sits over, `UpTo(idx)` the plane that layer is part of.
  The patch tool needs both, one index apart, and confusing them applies every layer above its
  target twice (`tools/MODULE_README.md`, «The solve plane»). Do NOT reach for `composite_to_page`
  (whole page: unusable on a ~800x19000 ribbon) or for `sample_visible_composite` per pixel (it
  rebuilds a `HashMap` and re-sorts every raster on each call).
  `visible_layers_bottom_to_top` deliberately does NOT consult `self.bands`: the tab projects the
  doc's z-sorted node list onto the stack through `LayerStack::reorder_rasters`, so the plain
  bottom-to-top stack walk already IS the band-Z order `sample_visible_composite` sorts into — and
  unlike `bands`, a `LayerStack` is reachable from a tool's `PsToolContext`.
- Selection copy/cut (`clip_into_new_layer`) composites the chosen layers bottom-to-top within the
  mask into a new raster layer **cropped to the selection bounds** and placed at the matching page
  position (so clip results are "incomplete", movable layers). It goes through `composite_rect` with
  the selection as the mask, at opacity 1.0 per layer: a clip takes the layers the USER picked at
  their own pixels, so visibility and opacity are deliberately not applied. A
  **cut** also clears the selected pixels from every chosen layer **except** `LayerKind::Source`,
  which is immutable and can never be cut from; the `Clean` overlay and raster layers are cuttable.
  Cut-from-`Клин` routes its cleared region through `write_clean_region_to_model`, so it survives a
  page switch and reaches the other tabs — like the merge and unlike the raster path, it is not
  undoable.
- The selection is shown as a thin 1px dashed marquee in alternating black and white, drawn from
  `Selection::outline_loops` (no translucent fill, never blue), matching the in-progress drag
  preview in `tools/select.rs`. Because a traced loop is a pixel staircase whose segments are far
  shorter than one dash, the dash phase is carried along the whole loop by CUMULATIVE ARC LENGTH
  in screen space (`walk_dash_runs`) — dashing each segment on its own restarts the phase every
  pixel and degenerates into a solid line. Dash length is in screen pixels, so it is
  zoom-invariant; the marquee does not animate. "Выделить слой полностью" sets the selection to the active
  layer's footprint (page rect for a base/page-sized layer, transformed quad polygon otherwise);
  when the panel's primary row is a TEXT layer (not in `LayerStack`) it uses that overlay's
  `PsTextLayer::footprint_polygon` instead (a deformed overlay: the AABB of its control points, from
  `ms_models::layer_model::geometry::mesh_bounds`). Clicking any layer row also requests this selection so
  the marquee follows the active/primary layer immediately.
- **Tool-gesture lifecycle is the TAB's job, not the tool's.** A tool cannot see the frames it is
  not routed on, so the tab drives two hooks. `set_active_tool` is the ONLY writer of
  `active_tool_idx` and `reset()`s the outgoing tool; `reset_active_tool` does the same on a page
  switch (next to the selection and gesture-snapshot clear) and on Esc while panning. Without this a pending
  lasso polygon outlives the switch and later commits over unrelated work, with a combination mode
  sampled minutes earlier and, across a page switch, in the previous page's coordinates. The other
  hook is `freeze()`, called on the frames routing is suppressed (space-pan, text drag): it lets the
  next routed frame treat the swallowed release as a finish instead of an interrupted drag, so
  panning mid-lasso keeps the outline. It arms only while a gesture is live and is consumed by the
  single frame that reads it, so a genuine interrupt (focus loss, another widget grabbing the
  button) still aborts. The brush answers it differently — it ENDS the stroke, because its pixels
  are already in `layer.image` and there is nothing to resume — which is what makes the stroke
  commit below reachable on a pan frame.
- **The brush stroke commit hangs off the STROKE's end, never off `input.primary_released`, and it
  runs OUTSIDE the `!pan_active && !text_drag_active` routing gate** (`commit_brush_stroke`, driven
  by `BrushTool::take_stroke_finished`). A release performed while the middle button is held — or
  during a Space-pan — is delivered on a frame the gate diverts, so a commit written inside it never
  runs at all: no undo entry is ever recorded, a `Клин` stroke never reaches `CleanOverlaysModel`
  and vanishes on the next page switch or overlay reload, and a user raster's pixels ride into the
  NEXT stroke's commit, whose undo diff is bounded by that stroke's union. Do not move the commit
  back inside the gate, and do not re-key it on a pointer edge.
- **Abandoning a brush gesture COMMITS its stroke first** (`commit_brush_stroke_before_abandon`,
  called by `set_active_tool`, `reset_active_tool` and `request_page`). `PsTool::reset` means
  "abandon", which is right for a lasso outline and wrong for a brush: the brush's pixels are
  already in `layer.image` and no reset can take them back, so abandoning without committing leaves
  visible pixels with no undo entry and a `Клин` stroke with no write-back. Every pixel the user can
  see must stay undoable. The helper is scoped by the tool's own latch, so Esc under any other tool
  commits nothing, and it goes through the SAME latch as the normal ending, so no stroke commits
  twice. **On a page switch the order is load-bearing**: `request_page` commits at the top, before
  `persist_current_page` and before the stroke-union clear, because the commit reads the resident
  stack and the current `active_page_idx` — both about to become the next page's.
- **A page selection is `Some` only when a pixel is actually set.** `PsToolContext::normalize_selection`
  (tools) and `set_selection` / `non_empty_selection` (tab) enforce it at every write. An all-zero
  mask is not a harmless nuisance: the marquee hides itself (`!any()`) while the brush, which only
  tests `Option::is_some`, silently refuses to paint until Ctrl+D.
- The transform tool (`tools/transform.rs`) mutates only the active raster layer's `LayerTransform`
  (no pixels), so it needs **no** tile re-upload — `draw` re-evaluates the transform each frame.
  Base layers are not transformable (`Layer::is_transformable`) — `Клин` included, even though it is
  paintable: the shared overlay model is page-aligned, so the layer keeps the identity transform.
- Tools mutate the in-memory stack/selection only — no GPU, file, model, or backend access. The tab
  translates `ToolOutcome::dirty` into `TiledTexture::mark_dirty_rect` (in layer-local pixels).
- **A tool ASKS for a durable pixel commit; it never performs one.** The undo entry, the push to the
  shared `LayerDoc` and the `Клин` write-back are all tab-side and a tool reaches none of them, so a
  tool that must commit pixels queues a `tools::PsToolAction::WriteRegion` and the tab performs it
  in `apply_tool_actions` (drained from EVERY tool once per frame, at the end of `draw` — the one
  site reached on every frame, since `draw_canvas` returns early while no page is resident). Three
  rules hold there: a request naming a page that is no longer resident is DROPPED and logged (a
  worker result easily outlives a page switch); the rect is CLIPPED to the active layer, never
  refused, while a coverage buffer of the wrong length IS refused rather than padded; and the write
  itself goes through the SAME `commit_pixel_region` the brush stroke uses, so there is exactly one
  copy of the undo + routing rules. See `tools/MODULE_README.md`, «Deferred tool actions».
- **Both pixel commits share one path.** `commit_pixel_region(page_idx, region, label, project)`
  routes by the edited layer's kind: `Raster` ⇒ the region delta is built FIRST
  (`edit_op::raster_pixels_diff`; the push and the next reprojection sync `base_image` to the edited
  pixels and would erase the "before"), then the doc push records it as one `RasterPixels` step;
  `Clean` ⇒ `write_clean_region_to_model` (the clean model records it); `Source` ⇒ nothing.
  `commit_brush_stroke` is a thin caller of it that supplies `brush_stroke_dirty` and the brush's
  own label.
- **A tool's WORKER results are consumed in `poll_tools`**, called once per frame next to
  `poll_loader` and run for EVERY tool, active or not: a job dispatched before a tool switch still
  finishes, and `PsTool::draw_overlay_ui` — which runs for the active tool only, and only while a
  page is resident — cannot be relied on to drain it. `poll_tools` returning `true` raises the
  frame's repaint request, which is what makes an off-thread result appear with no pointer
  movement.
- `TiledTexture` is sized to each layer's own image; `sync_render_cache` rebuilds a layer's cache
  when its image is resized (e.g. a freshly cropped clip). Base layers stay page-sized.
- This tab is excluded from the canvas source-page residency window in `studio.rs`; it manages its own
  page residency via `page_loader`.
- View sync with `CanvasView` (driven from `studio.rs` on tab transitions, "в доступных пределах"):
  `sync_view_from_canvas` mirrors the canvas's current page, zoom, and page-local camera center on
  entry, and `current_page`/`camera` feed them back so the canvas follows on exit. Zoom is clamped
  to each side's own limits, so the freer PS editor honors a canvas zoom as far as it can.
  - The synced camera is parked in `pending_camera` and applied only once its target page finishes
    its async load, because the load refits the camera (`viewport.invalidate`).
  - Clean-overlay sync is TWO-way. Model → tab: `sync_view_from_canvas` compares
    `CleanOverlaysModel::revision` against `last_overlay_revision` and reloads the page (preserving
    raster layers) when it changed, so the `Клин` base layer reflects edits made on other tabs.
    Tab → model: `write_clean_region_to_model` (see the contracts section) pushes this tab's own
    `Клин` edits. That helper adopts the model's fresh revision in the same lock scope ONLY when no
    foreign bump happened in between (contract 6 above) — adopting it always would hide a background
    writer's edit from the reload for the rest of the session; adopting it never would reload the
    whole page after every stroke.


## Transformation layers (phase 1)
A transformation layer («Слой трансформации», a doc `NodeKind::Surface` node; model owner
`ms_models::layer_model::surface`) is created and edited only in the typing tab. Here:
- **Listed, never drawn.** `sync_view_from_doc` projects each Surface node into `surfaces`
  (`tree::PsSurfaceRow`); the tree lists it at its Z (`LeafKind::Surface`, ranked above text at
  equal Z), with no eye, no `RowSel` (not selectable, never in a PS group) and inline ▲▼ that go
  through the same structural band reorder (`move_band_ref(BandRef::Surface)`), so every band
  order this tab persists carries the surfaces' Z. `composite_steps` builds no item for it.
- **Bound layers need nothing special to draw:** their doc `transform` / `deform` are the
  materialized result of the binding, projected like any placement and drawn through `deform`.
- **Placements go through the doc's rule** (`history::settle_layer_placement` over
  `LayerDoc::set_layer_placement`). An UNBOUND layer is dragged in page space and settled with
  `PlacementIntent::Affine` (`own_deform`: a bound layer's mesh is the materialized cache, never
  passed as an own mesh): dropped on a surface it binds and the warp appears on release.
- **A BOUND layer is dragged like the typing tab drags it** (`bound_drag::BoundDrag`, begun at
  the press from the doc): the pointer's travel is measured in the surface's flat (u, v) space,
  rotation and scale are the binding's, the preview is the binding's materialized placement
  recomputed every frame (`surface::materialize::placement_of`, no re-render; a proposal beyond the horizon is
  not adopted), and the release settles `PlacementIntent::Uv` as ONE `Geometry` step — dragged off
  every surface the doc unbinds it. Text: `handle_text_layer_drag`; raster: the transform tool
  edits the stack transform (`PsToolContext::active_layer_bound` lets it drive the materialized
  mesh) and `preview_bound_raster_drag` turns it into the flat-space proposal. Only a layer with
  its OWN mesh is refused by the transform tool and the text drag.
- **The deform tool makes a mesh the layer's OWN**, which unbinds it (own mesh and binding are
  exclusive); a click that changed nothing writes nothing.
- **Merge-down composites as drawn**: `composite::PageSampler` samples a layer with a mesh through
  that mesh (`WarpedLayer` rasterizes the same `layer_render::DeformPatch` triangles
  `draw_deform` draws), and the merged lower layer is written flat, mesh-free and unbound
  (`set_node_geometry(NodeGeometry::new(identity, None))`). Selection copy / cut, the patch tool's
  `composite_rect` and the eyedropper still sample through the affine transform.
- **No outline clip** in PS (`dev-docs/known_gaps.md` KG-038), and no creation / editing.
## Editing map
- To change the camera (pan/zoom/fit, finger pan/pinch), edit `viewport.rs`.
- To change what a finger does on the canvas, edit `canvas_touch.rs` (surface, marker) and the
  «Finger input» block of `draw_canvas`; the gesture decision itself is `ms_input::touch`.
- To change layer rules (base locking, ordering, add/remove) or the per-layer transform math, edit
  `layers.rs` (`LayerTransform`, `local_to_world`/`world_to_local`/`world_corners`). Which layers
  accept pixel edits is `Layer::can_edit_pixels`; which are structurally locked is
  `LayerKind::is_base` plus `remove_layer` / `reorder_rasters` / `set_layer_group` /
  `is_transformable`.
- To change how a `Клин` edit reaches the shared model (bounds, revision handling, `base_image`
  mirroring), edit the ONE helper `write_clean_region_to_model` in `history.rs`. Its callers are the
  brush stroke commit, `perform_clip`, `merge_down` and `apply_ps_clean_edit`; do not add a fifth
  hand-written copy.
- To change which layer a merge targets, edit `merge_candidates_by_band_z` (it reserves band-Z 0 for
  `Клин` and shifts the rasters up by one) in `layers_panel.rs` and `merge_down` in `selection_ops.rs`.
- To change base-layer visibility handling, edit the `toggle_visible_raster` block in
  `apply_panel_actions`.
- To change move/rotate/scale behavior or the gizmo, edit `tools/transform.rs`.
- To change "select layer fully", edit `select_active_layer_fully` in `layers_panel.rs`.
- To change which panels exist, where they start, or what the «Панели…» menu offers, edit
  `ps_editor_default_dock_layout` / `PsEditorPanelVisibility` / `ps_editor_panels_menu` in `dock_panels.rs` (the visibility type in `lib.rs`)
  (its builder reaches the studio through `StudioTab::default_dock_layout`, `studio_tab.rs`).
- To change what a panel SHOWS, edit its `*_tab_contents` method in `frame.rs` (`layers_panel_body` in `layers_panel.rs`)
  (`main_tab_contents` / `tools_tab_contents` / `active_tool_tab_contents` / `hotkeys_tab_contents`
  / `layers_panel_body`); the «Коррекция» body lives in `correction/ui.rs`.
- To change the view-only colour correction — its maths, its shader, its panel, or which part of the
  canvas it covers — edit `correction/` (see that directory's `MODULE_README.md`) and
  `draw_correction_pass` in `canvas_draw.rs`.
- To change the panel's row ORDER (including the `Клин`-above-`Исходник` base tail), edit
  `build_unified_tree` in `tree.rs` — never the `LayerStack` vector order.
- To change the layers tree (rows, indent, collapse), edit `tree.rs` + `layers_panel_body` /
  `draw_group_row` / `draw_leaf_row` in `layers_panel.rs`. To change grouping ops, edit `apply_group_op` (`grouping.rs`) +
  `persist::save_page_grouping`. To change reorder behavior, edit `build_unified_order` /
  `move_band_one` / `move_group_block`. To change how a structural edit is persisted or mirrored
  (saver job, doc mirror, text pin meta), edit `apply_structural_edit` / `text_pin_meta_after`. To change multi-select, edit `select_row`.
- To change which row is the active one, or how it is highlighted, edit `normalize_panel_primary` /
  `active_row_sel` / `row_exists` and the pure `row_is_selected` / `group_row_is_selected` /
  `selectable_row_order` helpers in `layers_panel.rs`. To change what the strip offers a base layer, edit the
  `RowSel::Base` arm of `draw_active_controls`.
- To add a tool, implement `PsTool` in `tools/` and register it in `PsEditorTabState::default`.
  A REGION tool (worker thread, on-canvas surface, own dock panel) implements the defaulted hook
  block on top of that — see `tools/MODULE_README.md`, «Region-tool hooks»; every call site already
  exists here. `PatchTool` is the worked example.
- To change how a page RECTANGLE is composited, edit `composite_rect` / `visible_layers_bottom_to_top`
  in `composite.rs`; both the clip and the patch tool read them, so a change moves both.
- To change how a tool-requested pixel write is performed, edit `apply_tool_actions` /
  `apply_tool_region_write` (`canvas_draw.rs`) and the pure `blend_premul_region` (`raster_ops.rs`). To change what such a
  write records or where it is pushed, edit `commit_pixel_region` and `edit_op::raster_pixels_diff`
  — the brush stroke goes through the same two, so a change moves both.
- To change when the active tool's own dock panel appears, edit the pure `tool_panel_visible` and
  `PsTool::wants_main_panel`; its body is `draw_tool_panel_tab_body` → `PsTool::draw_main_panel`.
- To change brush painting or selection geometry, edit `tools/brush.rs` / `tools/select.rs` and
  `selection.rs`.
- To change the marquee look, edit `walk_dash_runs` / `decimate_to_screen` /
  `draw_selection_marquee` (`marquee.rs`, `selection_ops.rs`) and `draw_dashed_preview` (`tools/select.rs`); the boundary
  loops come from `Selection::outline_loops`. `walk_dash_runs` is shared with the brush's
  pixel-exact cursor outline (`tools/brush.rs`), so a change there moves both.
- To change the selection combination modes or the boundary tracer, edit `selection.rs`
  (`SelectionOp`, `apply_rect` / `apply_polygon`, the pixel-edge tracer). To change the lasso
  gesture (Photoshop modes at press, Alt straight segments, Esc / Backspace), edit
  `SelectTool::step` in `tools/select.rs`. To change the tool sections, edit `PsToolSection` /
  `PsToolId::section` (`tools/mod.rs`) and `tools_tab_contents` (`frame.rs`).
- To change a TAB-LEVEL shortcut, edit `handle_hotkeys` AND `ps_editor_common_hotkey_rows` next to
  it in `canvas_draw.rs` — they are deliberately adjacent so the dispatched keys and the displayed list
  cannot drift. A TOOL's shortcuts belong to its own `PsTool::hotkey_rows`.
- To change the copy/cut menu or its compositing/cut rules, edit `draw_selection_menu`,
  `clip_op_submenu`, `clip_layer_picker` (`selection_ops.rs`) and `clip_into_new_layer` (`raster_ops.rs`).
- To change the raster effects pipeline (off-thread render, recenter, persist), edit
  `apply_effects_to_raster`, `PsRasterEffectsJob::run`, `poll_ps_raster_effects_jobs`, and
  `apply_ps_raster_effects_result` in `raster_effects.rs`.
- To change GPU upload/compositing, edit `layer_render.rs` and `canvas_draw.rs::draw_canvas`.
- To change the sampling mode («Сглаживание»), edit `PsEditorTabState::layer_texture_options` in
  `canvas_draw.rs` — it is the ONE place the mode is decided, consumed by `upload_layers`
  (`TiledTexture::set_options`) and by `draw_composite` (`PsTextLayer::draw`).
- To change the pixel grid, edit the SHARED painter `canvas::pixel_grid::draw_pixel_grid`; only
  the gate (`pixel_grid_enabled` + `canvas::pixel_inspection_recommended_for`) and the page rect
  live here, in `canvas_draw.rs::draw_canvas` right after `draw_composite`.
- To change how base layers are sourced, edit `page_loader.rs`.
