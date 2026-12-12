# Module: crates/ms-canvas/src (crate `ms-canvas`)

## Purpose
The one shared egui page + bubble canvas used by Translation, Cleaning and Typing: page strip
layout, viewport navigation, bubble editing (aside / on-top cards, image and hint bubbles, undo,
clipboard, merge), clean-overlay display and editing, and the canvas' own controls («Лента» dock
tab, bottom hint, Hangul keyboard). Tabs customize it only through `CanvasHooks`.

## Crate boundary
- `ms-canvas` sits ABOVE `ms-models` / `ms-project` / `ms-widgets` / `ms-input` and BELOW the tabs.
  `CanvasHooks` is DECLARED here and IMPLEMENTED by the tabs, so this crate never names a tab, the
  studio or the launcher. The binary re-exports it as `crate::canvas`.
- The public surface the tabs consume: `CanvasView`, `CanvasHooks`, the DTOs of `types.rs`,
  `ViewTransform`, `pixel_grid` (the PS editor paints the same grid), `input` (zoom laws and
  `ZoomDrag` shared with other viewers), `pixel_inspection_recommended_for`,
  `parse_image_text_areas` / `ImageTextArea`, the ordered (and only) settings writers
  `save_newest_canvas_settings_to_{user,project}_file` + `newest_shared_canvas_settings` (every
  shared-canvas-settings saver; lock order on their declarations), the
  settings conversions, `declare_ribbon_tab` / `dock_area_rect` / `CANVAS_RIBBON_TAB*`, the overlay
  autosave worker. Keep additions deliberate.

## Architecture
`CanvasView` (`lib.rs`) is the facade; its state is split into runtime buckets: bubbles
(`bubble_runtime.rs`), clean overlays (`overlay_runtime.rs`), settings (`settings.rs`) and the
scene (`scene.rs`). `draw` runs: pull shared models by revision -> apply the frame's input ->
scene pass (page strip, base layers, overlays, hook passes, aside / on-top bubbles) -> pending
actions (merge, deletes) -> lingering-drag commit -> scrollbar marks -> Hangul panel -> publish
settings, view surface and touch surface. Overlay tiling, PNG autosave and settings writes run on
workers (`workers.rs`), image-bubble preview decode on its own worker (`image_bubble_preview.rs`); GPU upload is budgeted per frame on the GUI thread. Clean-overlay GPU caches
report memory snapshots and may be evicted; CPU overlay images stay owned by the runtime.

## Files
- `lib.rs` — facade, `CanvasHooks`, constants, the draw orchestration, input-frame application,
  class conversion, Hangul panel, scrollbar marks, ribbon tab declaration. Header has the method map.
- `scene.rs` — page strip layout, coordinate spaces, centering / strip compensation, viewport
  snapshot and focus, page interactions and menus, wheel forwarding, bottom hint, ribbon tab body,
  pixel-grid gate.
- `bubble_runtime.rs` — `BubbleRuntimeState`: model sync, flushes, undo / redo, clipboard, hint
  creation, hidden-hint gate, Hangul target and insert (its header documents each).
- `bubble_action.rs` — `BubbleSnapshotOp`, the full-snapshot `ms-actions` op behind bubble undo.
- `bubble_merge.rs` — "merge with previous / next": neighbour rule, join rule, menu section, drain.
- `bubble_aside_ui.rs` — aside columns (measure -> pure pack -> draw, optional two columns), the
  card shapes (text, image areas, hint), aside drags and hit-testing.
- `bubble_on_top_ui.rs` — on-page bubble widgets, focus controls, move and resize handles.
- `bubble_index.rs` — frame-scoped `id -> position in ProjectData::bubbles` index, rebuilt every
  frame (the bubbles `Arc` is mutated in place); `BubblePositions::resolve` never returns another id.
- `overlay_runtime.rs` — clean-overlay CPU / GPU state, model delta sync, prepare, upload, eviction,
  render suppression and the settled / generation queries tools wait on.
- `settings.rs` — canvas settings runtime, the project -> `CanvasState` -> `SharedCanvasSettings`
  conversions and the title / user persistence split.
- `workers.rs` — overlay prepare, settings saver and overlay autosave threads
  (`OverlayAutosaveControl`). Settings savers (one per canvas) write the shared model's NEWEST
  canvas snapshot read under each document's lock, so the file never ends older than the last
  publish of any canvas.
- `input.rs` — the canvas' side of `ms-input`: declarations, targets and priorities, contexts, view
  id, chip labels, zoom laws, `ZoomDrag`; its header documents how a frame is applied.
- `touch.rs` — the canvas side of finger gestures (surface + holes, navigation, tap, long-press,
  drag regions).
- `view_transform.rs` — `ViewTransform`, the per-frame world <-> screen affine map of the strip.
- `pixel_grid.rs` — the ONE per-source-pixel grid painter, gate-free.
- `image_bubble_preview.rs` — image-bubble previews: the pure source spec (`preview_spec`), the
  per-bubble GUI state (`ImageBubblePreviews`: loading / ready / failed) and the lazily spawned,
  detached decode worker.
- `helpers.rs` — stateless geometry, image, text, image-area (de)serialization and char-splice helpers.
- `types.rs` — passive DTOs (`CanvasState`, `RuntimeBubble`, menu / hint / viewport types) and the
  canvas-defaults mirror test.

## CanvasHooks
Declared in `lib.rs`; every method has a no-op / `false` / empty default. The ONLY extension point.

| Area | Methods |
|---|---|
| Page overlays | `draw_canvas_mask_overlay_on_page`, `draw_canvas_overlay_on_page`, `draw_canvas_overlay_top_left` (tab panels + panel dock) |
| Bubble cards | `has_bubble_header`, `build_bubble_header`, `readonly_aside_header_width_hint`, `build_bubble_footer`, `on_bubble_action`, `on_bubble_merge_refused`, `flush_bubble_text_drafts` |
| Bubble visibility / status | `should_hide_on_top_bubble`, `should_hide_aside_bubble_line`, `bubble_status_style` |
| Page context menu | `draw_canvas_page_context_menu`, `suppress_canvas_page_context_menu`, `page_menu_create_bubble_shortcut` (the tab's create-bubble binding text; the canvas names no tab action) |
| Gestures / scrollbar | `on_page_click`, `canvas_scrollbar_marks` |

- Hooks stay lightweight and never mutate shared models while canvas locks are held; heavier work
  goes through typed canvas APIs or tab-owned worker / event channels.
- Hook passes paint through the canvas `Ui`'s painter (paint-only, no hitbox).
- Scrollbar marks are tab-owned content on canvas-owned geometry. The hook runs every frame the bar
  exists, so the tab caches what it derives: `CanvasScrollbarContext` gives `bubbles_key()`
  (`HookBubblesKey`: the `ProjectData::bubbles` allocation compared by `Arc::ptr_eq` plus
  `hook_bubbles_revision`; a revision alone is not enough, the model can move before the studio
  hands the canvas the new `ProjectData`), `page_layout_key()` (every page's world top and height)
  and the zoom-independent `world_y` + `content_y_from_world`. Marks (`FnOnce`) are rebuilt per frame.
- Bubble status borders: rules in `SharedCanvasSettings` (edited only in the studio settings «Лента»
  pane), evaluated by `ms_config::bubble_status`, reaching the canvas through `bubble_status_style`,
  painted by `ms_widgets::bubble_status`.

## Bubble classes and `extra`
`ARCHITECTURE.md` §4 delegates the semantics of the flattened `Bubble.extra` map here.
- `BubbleClass` (`Text` / `Image` / `Hint`, wire token `bubble_class`). Only text bubbles have a
  display type (aside / on-top / default); `displayed_bubble_type_for_runtime` forces
  `BubbleType::Aside` for `Image` and `Hint`, and `lib.rs::set_bubble_class_for_bid` (the one owner
  of class conversion and its normalization) pins `bubble_type = Aside` when converting into them.
  Class-specific metadata lives in `extra`.
- `extra` keys the canvas owns: `rect_coords` (the bubble rect / an image bubble's red image rect,
  `helpers::upsert_rect_coords_into_extra`); `crop_rect` (page-crop image bubbles, kept equal to
  `rect_coords`); `text_areas` (image bubbles: a group of text areas inside the red rect, see the
  `bubble_aside_ui.rs` header) with the area-0 mirrors such as `description`;
  `hint_show_outside_translation` (hint only, bool, absent == false; REMOVED by the flush whenever
  the class is not `Hint`).
- A hint is a one-line author note (`Bubble.text`) anchored to a page point, reusing the ordinary
  aside geometry verbatim; its attachment to a replica is the Translation tab's contract.
- `bubble_fingerprint_with_hasher` must cover the class and every class-specific `extra` key the
  canvas renders or edits; a change invisible to it does not propagate to other tabs.
- HIDDEN HINTS ARE GATED IN ONE PREDICATE: `bubble_runtime.rs::is_runtime_bubble_hidden(&rt)` =
  `class == Hint && !editable && !hint_show_outside` (`editable` is the tab discriminator:
  Translation `true`, Cleaning / Typing `false`). A hidden bubble does not exist for this canvas:
  not bucketed, drawn, hit-testable, focusable or COUNTED FOR LAYOUT. Every scan of
  `runtime_bubbles` that feeds drawing, hit-testing or layout calls it. Call sites:
  `page_bubbles_bucketed` (the sole bubble-column scanner: one pass per page fills the four
  `(side, type)` columns; also `focus_candidate_at_scene_pos`),
  `lib.rs::refresh_page_aside_presence` (else a page whose only aside bubble is a hidden hint
  reserves an empty gutter) and `bubble_aside_ui.rs::aside_hit_test` (its `mounted` flag stays
  `true` with stale geometry after a shown hint is switched off).

## Bubble sync and persistence
- Bubble persistence goes through `BubblesModel` saver tasks; unsaved runtime edits stay explicit
  (`pending_upsert` / `pending_delete` / `pending_text_upsert`) until flushed to the model.
- `runtime_fingerprints` = "the model record this runtime already reflects". The history apply and
  the pull skip a bubble whose fingerprint matches, so EVERY direct model write of runtime state
  records it through `BubbleRuntimeState::note_model_write` (flush, paste, `extra` patches, MT
  results, merge); a path that skips it lets undo revert the model while the runtime keeps the new
  text, which the next flush writes back. Undo tests therefore assert the RUNTIME too.
- `runtime_bubble_record` is the ONE serialization of a runtime bubble into a model record (image
  areas, area-0 mirrors, page-crop rect, hint key), shared by the flush and
  `patch_bubble_extra_fields`; the patch mirrors its keys into a copy of the runtime bubble first,
  so pending edits are written with it. Both adopt the post-write model revision only when the
  canvas had pulled every earlier change.
- The pull is gated by the model revision ONLY, then reconciles bubble by bubble; the whole-list
  `bubbles_stamp` gate belongs to the model-less fallback (`sync_runtime_from_project_bubbles`).
- Text writes wait `TEXT_UPSERT_DEBOUNCE_SECS`, and the per-frame flush skips locally locked
  (focused / debounced / pasting) bubbles. A persistence point calls `flush_all_bubble_edits_now`:
  it promotes every debounced upsert and writes focused bubbles too (only a pending paste and an
  active drag wait), one undo snapshot, no file I/O, adopting the post-write revision only when
  fully synced. Canvases write whole records last-writer-wins, so the studio calls it on every
  inactive canvas each frame and on all three — the active one LAST — before save-to-project, a
  page op and the non-discard teardown; DISCARD never flushes. Tab-internal calls use
  `flush_pending_bubble_upserts_now`.
- A canvas whose tab is not drawn pulls only through `sync_shared_models_while_hidden(project)`
  (clean overlays, bubbles, canvas settings, deferred remote updates). Its tab calls it before
  applying background results through that canvas, only when it was not drawn the previous frame;
  it clears stale per-draw focus marks first (a bubble focused before the switch would otherwise
  defer remote updates and a later upsert would carry stale fields). It never scrolls.
  `has_pending_bubble_edits()` feeds the studio's close-time dirty check (the model cannot see those
  edits yet).
- Undo / redo: `ActionHistory<BubbleSnapshotOp>`, full `Arc<Vec<Bubble>>` before / after snapshots
  reversed by `BubblesModel::reset`, one op per gesture; positional writes of a drag are held until
  release. An undo / redo first takes the tab's own debounced drafts
  (`flush_bubble_text_drafts`, scope `All`) and commits the canvas' not-yet-written edits as their
  own entry, so undo reverts exactly the just-typed edit; only a running drag's bubble and a
  pending paste are dropped (and reset from the snapshot). No disk write is forced. Mechanics:
  `bubble_runtime.rs` header.
- Merge (`bubble_merge.rs`): an editable canvas' menu offers, for a `Text` bubble, the nearest
  `Text` bubble before / after it in `CanvasState::bubble_order_mode` order (`ms_project::bubble_order`,
  pages crossed). A transient conflict (`merge_conflict`) disables it. Each text field joins on a
  new line; the kept bubble keeps id, geometry, type and `extra`. The menu only queues
  `pending_merge`; `apply_pending_actions` drains it after the scene pass, re-validates, pulls the
  tab's debounced drafts (`flush_bubble_text_drafts`), takes ONE history capture,
  writes one `BubblesModel::merge_into` and reports `Delete` for the absorbed id; a refusal goes to
  `on_bubble_merge_refused`. One undo restores both. Why not upsert + delete: its file header.

## Clean overlays
- Pixels enter only through `CleanOverlaysModel`. A tool writing several rects of one page as one
  undo step uses `CanvasView::replace_overlay_regions_px` (one `CleanOverlaysModel::replace_regions`
  call); a page without an overlay is materialized at `overlay_size` or else `page_layout_size`,
  TRANSPARENT in the canvas even when the model holds the page (the canvas loads a page from the
  model lazily, when it draws it): a writer of pages the canvas may never have drawn calls
  `load_overlay_from_model(page)` first, and `release_overlay_copy(page)` after the write for a
  page it does not show (the copy would otherwise stay cached; the model keeps the write). Normal visibility is the model's shared flag; a
  canvas-local override (typing) stays inside that `CanvasView` and never mutates the model.
- `synced_overlays_revision` never jumps past a change the canvas has not applied: it becomes
  `delta.revision` after a delta, or moves through `overlay_runtime::write_own_change` after an own
  write. A direct `= locked.revision()` hides foreign edits (PS editor, undo, the other canvas).
- Pending GPU work progresses only while its page is drawn, so the canvas requests a repaint only
  for pages drawn THIS frame (`drawn_pages`).
- Render suppression is PER PAGE (`set_overlay_render_suppressed_pages`) and suppresses painting
  only. A tool preview standing in for a page retires when `overlay_page_settled(page)` or
  `overlay_page_generation(page)` moved; "settled" means the textures show `overlay_images`.
- Eviction drops only reconstructable GPU textures (never `overlay_images`, a pinned page's
  prepare, or model state). Detail: `overlay_runtime.rs` header.
- Overlay tile geometry belongs to `ms_widgets::tiled_image::TileGrid` (the one tiling owner);
  the runtime keeps its own prepare / supersede / throttle state machine on top and ONE tile side
  (`OVERLAY_TILE_SIDE` capped at the backend's `max_texture_side`, read on the GUI thread and sent
  with each prepare). A side change rebuilds every page's GPU tiles from `overlay_images`.
- Overlay autosave (`workers.rs`): paced by the project's `AutosaveGate` (else 30 s) and controlled
  by `OverlayAutosaveControl` (pause / flush-and-stop / stop-now). The owner joins it before page
  ops, the discard delete and teardown; never block on it from the GUI.
- Overlay buffers and masks validate width, height and buffer length before use.

## Viewport, layout and the controls tab
- Layout is in world coordinates (unscaled page sizes, from `PageImageInfo`, so hit testing survives
  GPU eviction); zoom is a camera transform. Keep page pixels, scene, screen and UV coordinates
  explicit. Mechanics: `scene.rs` header.
- Current page (`current_page_idx`) = the laid-out page under the viewport center line; a gap
  belongs to the page above; above the first page -> the first page.
- Cross-tab viewport sync goes only through `CanvasViewportSnapshot` (never shared `ScrollArea`
  memory; scroll areas have per-instance ids). `StudioApp` publishes it from the active canvas after
  it is drawn and applies it only to the canvas being entered; inactive canvases are never scrolled.
  `scroll_x_from_center` is strip-independent; `laid_out == false` transfers the zoom only.
  `focus_page` is deferred until the page is laid out.
- `CANVAS_RIBBON_TAB` (`"canvas.ribbon"`) is the ONE identity of the «Лента» dock tab; the canvas
  owns its title (`ribbon_tab_title`), size constants, body (`scene.rs::draw_ribbon_tab_body`) and
  declaration (`declare_ribbon_tab`, called by all three tabs from
  `draw_canvas_overlay_top_left`, i.e. inside `draw` and BEFORE `publish_canvas_settings`, so an edit
  lands the same frame). It owns no panel and no default arrangement: each tab builds its own
  default layout (`translation_default_dock_layout`, `cleaning_default_dock_layout`,
  `typing_default_dock_layout`) with the same ribbon panel id and left-edge anchor. `dock_area_rect`
  = `canvas_rect` minus `CANVAS_DOCK_AREA_SCROLLBAR_RESERVE_PX` on the right.
- Floating UI placed under that panel asks the dock (`PanelDockOutput::tab_rect(CANVAS_RIBBON_TAB)`):
  `None` while hidden or detached into a sub-window — both "not on screen", never approximated.
  A surface drawn earlier in the same hook uses the PREVIOUS frame's rect.
- The canvas never touches `PanelDockState`; it only carries the app's borrow
  (`CanvasDrawParams::panel_dock`) into `draw_canvas_overlay_top_left`, where every canvas tab runs
  `PanelDock::begin … end`. Z-order is not decided by creation order (egui keeps a persistent,
  stably re-sorted layer list per `Order`; `egui-docs/06-overlays.md` §1.1). The canvas' capture area
  is `Order::Background`, always below the dock's `Order::Foreground` panels.
- Pixel inspection: one DPI-correct trigger (`zoom * pixels_per_point` vs
  `PIXEL_INSPECTION_MIN_DEVICE_PX`, `pixel_inspection_recommended`) drives NEAREST sampling of
  source, overlay and text mask and the grid; NEAREST source textures exist only while inspection is
  active and inside the active page window. Anything that magnifies page pixels reuses `pixel_grid`.

## Input and touch
- The canvas reads NO key, modifier or wheel binding itself: the studio's
  `InputRouter::begin_frame` decides, and `CanvasDrawParams::{input, input_registry}` hand the frame
  to `draw`. The canvas declares its actions in `input.rs` (registered once by the studio), asks its
  tab to publish `canvas.editable`, reads the shared `view.*` set, locks zoom and wheel scrolling
  while another claim runs on its view, and publishes a view surface whose holes are the bottom
  hint, the Hangul window and the scrollbars. Sole wheel exception: the capture-area wheel replay
  (`scene.rs` header). Full contract: `input.rs` header.
- The finger decision is `ms_input::touch`'s; the canvas publishes its surface, applies navigation
  and hands taps / long-presses / drag regions to the tab. Its one own tap action is the bare-page
  bubble deselect, which shares the mouse page click's rule
  (`scene.rs::deselect_bubble_at_page_point`) and runs only where that click would have reached a
  page row; `CanvasHooks::on_page_click` is never asked for a tap. Contract: `touch.rs` header.
- Bubble text fields (aside and on-top, every field that opens the bubble menu): a finger long
  press on an UNFOCUSED field opens the bubble menu (`touch_select_when_unfocused(false)`), on a
  FOCUSED one it is the egui fork's Android text selection. Contract: `input.rs` header.

## Other contracts
- Never block the GUI thread (decode, disk I/O, long computation, worker waits); never hold a shared
  model lock while rendering, calling hooks or doing heavy work.
- The canvas loads no fonts: bubble text uses `helpers::BUBBLE_TEXT_FONT_FAMILY_NAME` (an alias of
  `ms_widgets::ui_fonts::BUBBLE_TEXT_FAMILY_NAME`), degrading to the default family until bound. The
  bubble UI triggers the extended font tier through `ms_widgets::ui_fonts::ensure_covers` only where
  chapter text is drawn.
- Per-bubble image caches are evicted only by `remove_runtime_bubble`, the single full-removal path.
- Image-bubble previews (`image_bubble_preview.rs`): the GUI thread does no file I/O for them
  (no decode, stat or path existence check); the worker decodes, crops and downscales to a long
  side <= `IMAGE_BUBBLE_PREVIEW_MAX_SIDE` capped at `max_texture_side`, and the GUI uploads one
  bounded texture. `size_px` stays the SOURCE (crop) size, so layout is independent of the
  downscale. One awaited job per bubble; a superseded or removed bubble's answer is dropped; an
  external file is revalidated by the worker at most once per second (`len:mtime` fingerprint).
  The downscale size is `ms_widgets::tiled_image::fit_within`. A worker that dies (decoder panic)
  is never fed the same jobs again: the bubbles still awaiting it become `Failed`, and only a new
  key spawns a fresh worker.

## Known gaps
- The Hangul keyboard cannot type into an image bubble's per-area fields, and focusing one leaves
  the previous field as the (sticky) target. Why and what a fix needs: `bubble_runtime.rs` header.

## Editing map
- Overlay visibility, upload, tiling, editing: `overlay_runtime.rs` + facade methods in `lib.rs`.
- Page layout, scrolling, zooming, centering, page menus, bottom hint: `scene.rs`.
- Declarations, targets, priorities, contexts, chip labels: `input.rs` (+ the studio golden test
  `input_registry_golden`); how a frame is applied: `lib.rs::apply_input_frame` /
  `draw_capture_area` / `publish_view_surface`.
- Finger navigation, touch surface and holes, long-press feedback: `touch.rs` (gesture rules are
  `ms_input::touch`'s).
- What the «Лента» tab shows: `scene.rs::draw_ribbon_tab_body`; its size bounds: the
  `CANVAS_RIBBON_TAB_*_SIZE_PX` constants; its declaration: `lib.rs::declare_ribbon_tab`; its default
  position: the three tabs' default-layout builders.
- Source-page GPU residency / NEAREST inspection: `scene.rs`, `lib.rs`, and the texture owner
  `src/studio/residency/`.
- Pixel-grid look: `pixel_grid.rs` (shared with the PS editor); when the canvas shows it:
  `scene.rs::draw_pixel_grid_on_page`; the threshold: `PIXEL_INSPECTION_MIN_DEVICE_PX` in `lib.rs`.
- Bubble editing: `bubble_runtime.rs` + the relevant UI module; merge: `bubble_merge.rs`.
- Image-bubble preview source, decode, bound, revalidation: `image_bubble_preview.rs`; its size on
  screen: `lib.rs::image_bubble_preview_size`; the layout pre-load: `bubble_aside_ui.rs`.
- Hint bubbles: `bubble_runtime.rs` (creation, `is_runtime_bubble_hidden` and its call sites, flush
  write-back), `helpers.rs::hint_show_outside_from_extra`, `lib.rs::set_bubble_class_for_bid`; the
  card: `bubble_aside_ui.rs` (`aside_visible_groups` and `estimate_aside_body_height` change
  together); the footer: `crates/ms-tab-translation/src/tab/canvas_hooks.rs::build_bubble_footer`;
  the default for new hints: `CanvasState::hint_show_outside_default`, edited in
  `src/tabs/settings/canvas_ribbon.rs`.
- Hangul keyboard wiring: `bubble_runtime.rs` (session, insert, splice, eviction); the window:
  `lib.rs::draw_hangul_keyboard_panel`; the keyboard widget: `crates/ms-widgets/src/hangul_keyboard.rs`.
- Hook contracts, public DTOs, persisted canvas settings: `types.rs`, `lib.rs`, `settings.rs`.
- Background preparation or settings-save threading: `workers.rs` + the owning runtime module.
