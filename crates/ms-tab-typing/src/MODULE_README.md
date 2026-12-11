# Module: crates/ms-tab-typing/src (crate `ms-tab-typing`)

## Purpose
The «Текст» (typing) tab: a read-only `CanvasView` with text / image / raster layer placement, the
text renderer boundary, layer deformation, clipping masks, auto-typing, export (PNG, PSD, lossless
PDF, image-set flatten), custom fonts and the dock panels that create and edit text. The binary
re-exports it from `src/tabs/mod.rs` as `crate::tabs::typing`.

It is the TOP of the library stack (above canvas, models, widgets and every leaf crate; below only
`studio.rs`, which calls `TypingTabState::draw`). It never names `studio`, `launcher` or another tab:
the settings tab reaches the font model only through `font_admin`, settings deep links go through
`ms_config::settings_deep_link`. Long rendering, file I/O, decode, export, mask fill and
auto-detection never run on the GUI thread.

## Terminology
- **Text layer** («текстовый слой») is the user-facing name of what the code calls a **text overlay**
  (`TypingTextOverlayLayer`, `TypingOverlayRuntime`, `self.overlays`); the two are synonyms. Image
  overlays are the same object kind carrying a picture.
- **Raster layer** («растровый слой», `TypingRasterLayer`): an imported / painted raster node of the
  shared `LayerDoc`, NOT an overlay. «Слои» lists text, image and raster layers as one band-Z list.

## Architecture
`TypingTabState` (`tab.rs`) owns the runtime and extends the canvas through `TypingHooks`
(`CanvasHooks`). `panel.rs` + `panel/` own the panel state and emit typed requests (they never mutate
layer storage); `mask.rs` owns the binary clip masks; `auto_typing.rs` the bubble-centre analysis;
`render_next` is the `ms-text-render` crate (public contract: `render_next::types::*` +
`render_text_to_image(&params, &dyn FontProvider, cancel)`; everything else is renderer internals);
`segmentation` comes from `ms-text-util`.

Every floating panel is a tab of the shared panel dock; the `PanelDockState` is app-owned and lent
per frame (dock contract, visibility rule and default layout: `tab.rs` header). Eleven tabs in nine
default panels (`typing_default_dock_layout`, the dictionary of this tab's tab keys):

| tab id | caption | body |
|---|---|---|
| `canvas.ribbon` | «Лента» | `CanvasView::draw_ribbon_tab_body` (the canvas' own tab) |
| `typing.preview` | «Превью текста» | `TypingTopPanelState::draw_preview_tab_body` |
| `typing.params` / `typing.effects` | «Параметры» / «Эффекты» | `…::draw_params_tab_body` / `draw_effects_tab_body` |
| `typing.actions` / `typing.layers` | «Действия» / «Слои» | `…::draw_actions_tab_body` / `TypingTextOverlayLayer::draw_layers_tab_body` |
| `typing.mask` | «Маска обрезки» | `TypingMaskLayer::draw_mask_tab_body` |
| `typing.deform` / `typing.layout_editor` | «Режим деформации» / «Редактирование раскладки» | `TypingTextOverlayLayer::draw_deformation_tab_body` / `draw_layout_editor_tab_body` |
| `typing.hybrid_font` | «Гибридный шрифт» | `TypingTopPanelState::draw_hybrid_font_tab_body` |
| `typing.transform_layer` | «Слой трансформации» | `TypingTextOverlayLayer::draw_transform_layer_tab_body` |

Scene-anchored hints, toasts, handles and guides stay `egui::Area`s / canvas painting, never dock tabs.

Main data flow:
1. **Persistence** is the shared `LayerDoc`: text layers are inline v3 text nodes of the chapter
   `layers.json` with their rendered PNGs in `layers/` (staged in `{chapter}_unsaved/layers/`). A legacy
   `text_info.json` (in `layers/` or `text_images/`) is READ-ONLY input, normalized in memory and
   migrated once (`tab/render_jobs.rs` -> `ms_models::layer_model::migrate`).
2. **Projection**: `tab/doc_layers.rs::sync_from_doc` projects each doc page into runtimes
   (reconcile-or-create), re-run whenever that page's `LayerDoc::page_revision` moves; edits route back
   through `route_to_doc`. Order is fully manual on ONE band-Z axis with rasters; the ORDER RULE belongs
   to `ms_models::layer_model::ordering` (band Z, composite plan, PS group fold) and both the canvas
   (`tab/draw_page.rs`) and the export flatten (`tab/export.rs`) draw in plan order through the one
   item mapping in `doc_layers.rs`. An item the plan omits is neither drawn, nor interactive, nor
   exported.
3. **Residency**: pages load lazily on one background worker per chapter (`tab/page_residency.rs`);
   whole-chapter operations use the async preloader (`doc_layers.rs`).
4. **Rendering**: panel changes become `TextRenderParams` and render on workers
   (`tab/render_jobs.rs` / `render_store.rs`); pixels reach the doc through `doc.set_text_render`.
5. **Export**: workers compose page + клин + layers + meshes + masks (`resolve_flatten_input` +
   pure `flatten_page_rgba`), shared by PNG, PSD, PDF and the image-set flatten. The клин snapshot
   comes from `ms_models::clean_assign::page_clean_snapshot`, and every straight-RGBA source-over
   here (export, auto-typing, mask fill source) is `ms_raster::straight_over_pixel` /
   `straight_rgba_over_rgba`; neither rule is restated in this crate.

GPU textures (mask tiles, layer display textures) are reconstructable caches; `source_rgba`,
placement, deform meshes and mask data stay resident for editing, saving and export.
Any image that can exceed the GPU's maximum texture side — raster layers, text / image overlays
(a text render has no height cap, an imported image is never resized), the vector-transform base,
«Векторный» products and the text-render previews (create panel, shape variants, hybrid font) — is
held as `crate::gpu_tiles::GpuTiles` (over `ms_widgets::tiled_image`) and drawn through
`paint_scene_mesh` (control-point meshes, `ControlLines`: one tile reproduces the former
single-texture mesh exactly), `paint_scene_quad` (affine rasters, corners from
`geometry::affine_footprint_quad`, the same corners as the hit-test `raster_quad_scene`) or, for
UI previews, the owner's own `TiledImage::paint_fitted_clipped` / `show` (`GpuTiles::image_mut`).
Never upload such an image as one texture; a single texture is kept only where the size is
provably bounded (the local-preset row preview, <= 320 px x one row). Grid errors follow the
owner's logged policy (`sync_logged` / `sync_with_logged`, also for the page-mask overlay): no
latch or log-once flag of this crate's own.

## Files and submodules
- `lib.rs` — crate root, re-exports (`TypingTabState`, `TypingDrawParams`, `TypingTopPanelState`,
  `typing_default_dock_layout`, the flatten-to-file types, `render_next`, `segmentation`,
  `rotation_ctrl_wheel` from `ms-config`).
- `tab.rs` — the tab's data model, the `TypingTabState` facade, `impl CanvasHooks`, the dock
  declaration and the per-frame orchestration; behaviour in `tab/` (map: `tab/MODULE_README.md`).
- `panel.rs` — panel data model and export-block rules; behaviour in `panel/` (map:
  `panel/MODULE_README.md`; character table: `panel/char_table/MODULE_README.md`).
- `font_admin.rs` — the ONE `pub(crate)` facade for non-typing code into the font model (settings
  «Тайп» pane, `src/tabs/settings/typesetting/`); add a wrapper there rather than widening an internal.
- `custom_fonts/` — runtime of custom (hybrid) fonts: identity namespace, compile service with memory
  LRU and `fonts/custom_cache/` disk cache, ad-hoc recipe interner (`custom_fonts/MODULE_README.md`).
- `gpu_tiles.rs` — `GpuTiles`, the crate's one holder of possibly oversized GPU images (above).
- `hybrid_editor/` — the shared hybrid-font editor widget hosted by the typing dock and Settings › Тайп;
  persists nothing (`hybrid_editor/MODULE_README.md`).
- `mask.rs` — per-page binary clip masks (`mask_page_{idx}.png` in committed `text_images/`), brush /
  fill, async load / save, export snapshots; the yellow overlay is a `ms_widgets::tiled_image::TiledImage`
  (empty tiles hold no texture, edits re-upload only the tiles they touch).
- `auto_typing.rs` — optical centre of a rendered layer and region-growing bubble detection
  (prototype: `../examples/test_center_find`, `../examples/MODULE_README.md`).
- `psd_export.rs` — PSD writer (`ag-psd`); `psd_size.rs` — pure owner of the PSD / PSB / refuse
  decision (`.psb` above 30000 px per side or an estimated ~2 GiB, refused at 4 GiB in any written
  length or above 300000 px, because the `ag-psd` port writes 32-bit PSB lengths);
  `pdf_export.rs` — lossless one-raster-per-page PDF;
  `export_repaginate.rs` — pure «перенарезка» engine; `image_encode.rs` — pure PNG / JPEG / WebP
  encoding (format side limits refused as a typed error before encoding) and the single owner of the
  image-set in-place writability rule.

## Input
The tab reads NO key, modifier or wheel itself: the studio's `InputRouter::begin_frame` runs first and
`TypingDrawParams::{input, input_registry}` hand the frame over. Everything is declared in
`tab/input.rs` (ids are persistence keys; the action table, contexts, priorities and the remaining raw
reads are in its header): the Tab scope (clean / centering toggles, undo / redo, create rectangle,
font-size axis, layer gestures, page menu) and the sub-contexts `typing.layer_selected`,
`typing.layout_editor.editing`, `typing.mask_edit`, `typing.transform_layers`. Commands and axes act
once per frame in `run_input_frame` (before `canvas.draw`), on the selected layer of the page the
canvas drew last frame. Deselect has one decision (`tab/selection_rasters.rs`). Hint text comes from
registry labels (`TypingInputLabelCache`). `typing.layer.rotate` shadows only the Ctrl alternative of
`view.zoom`, so the tab never blocks canvas zoom.

## Undo
The tab has NO history of its own: every layer edit is one step of the chapter's shared history in
`LayerDoc` (`ms_models::layer_model::history`, shared with the PS editor; survives page switches).
`tab/undo.rs` owns the recording helpers, the coalesced wheel gesture, the gate (`undo_blocker`) and
`undo_layer_edit` (what is and is not recorded: its header). The doc applies and persists a step
itself; the tab only re-projects. Text content and render-parameter edits are not recorded.

## Contracts and invariants
- Source pages, clean overlays and picture files placed as layers are decoded through
  `ms_page_ops::page_decode` (page limits of `ms_raster::page_limits`: `tab/export.rs`
  `resolve_flatten_input` and the clean read, `psd_export.rs`, `tab/helpers.rs`
  `read_image_rgba_from_file`; layer sources and raster PNGs in `tab/render_store.rs`, legacy
  overlays in `tab/codec.rs`, page masks in `mask.rs`); an oversized file is logged and, where a
  user-facing error exists, refused with `ms_project::page_too_large_message` (the Option-returning
  loaders skip it like an undecodable file).
**Deferred text writes** (the typing half of ARCHITECTURE "Staging and autosave"; detail in the
`tab/persist.rs` header):
- A text-layer EDIT (placement, geometry, mask clip, render data) only calls
  `mark_placement_save_dirty` and writes nothing; the write happens at a FLUSH POINT — selection change,
  page change, idle debounce (1.5 s, armed by `request_repaint_after`, driven at the END of `draw`
  after `canvas.draw`), tab leave / app exit (`flush_text_layers_if_dirty`, called by `studio.rs`,
  which must run BEFORE `on_exit`'s layer-saver barrier and enqueues INLINE so the barrier covers it).
  Durability comes from the saver barriers, never from individual writes.
- STRUCTURAL writes stay EAGER: delete (overlay and raster), the band-order save, duplicate, the parked
  re-fire, leaving the layout editor.
- A flush point retires its dirty state ONLY once a write is genuinely dispatched:
  `request_overlay_placement_save` -> `PlacementSaveDispatch` (`Started` / `Parked` own the write,
  `NotWired` wrote nothing); `flush_text_layers` -> `Result<TypingTextFlushOutcome,
  TypingTextFlushError>` (an `Err` could not run; `Ok` with empty `owned_pages` ran with nothing
  resident). Both eager `studio.rs` callers (save-to-project, page op) ABORT on an unverified set; the
  page-op gate treats `NoLayersDir` / `NoLayerDoc` (store never wired: the tab was never drawn) as
  quiesced unless an edit is pending. `has_pending_placement_save` covers placement dirty, render-data
  dirty and a parked save behind an in-flight render.
- `flush_text_layers` settles an open layer move FIRST and returns the owned (resident) pages, which
  makes the merge authoritative for them; an unvisited page's committed text is kept verbatim.
- DISCARD (`discard_pending_text_edits`) DROPS everything unwritten, the parked re-fire and an open move
  session included — never a flush.
- Every typing `layers.json` write is a job of the doc's coalescing saver while a doc + saver exist;
  raster geometry writes are deferred the same way (`persist_raster_*_deferred`); no move writes
  `layers.json` on the GUI thread.

**Layers**
- ONE move primitive for both layer kinds and all input sources (`tab/move_layer.rs`): the delta is
  applied to the session BASE, one settle site per frame, one deferred write and one undo step per
  gesture; a layer never changes page by being dragged.
- A structural change requested during the page draw is **applied after the paint pass**, never by
  returning early (`tab/draw_page.rs::draw_page_overlays`; an early return skipped the unified fill
  pass and blanked the page for a frame).
- No re-projection while a runtime holds text geometry the doc lacks
  (`doc_layers.rs::reconcile_page_text_geometry_into_doc`); a stale projection is re-projected first
  (the doc wins, ARCHITECTURE §12).
- Text duplication is a CREATE with a fresh uid (`selection_rasters.rs::duplicate_overlay`). The typing
  render never writes the text PNG; the doc's flush does (`tab/render_store.rs`).
- Transformation layers (`tab/transform_layer/MODULE_README.md`): every settled placement goes through
  `LayerDoc::set_layer_placement` with `transform_layer::placement_intent`; a bound, warp-enabled layer
  moves in flat space and is clipped by the layer's outline on canvas and in PNG / PSD export.
- Clips never fall back to the unclipped layer: nothing inside the page mask (mask clip on) or the
  transformation outline draws and exports EMPTY; a page mask with no painted pixel clips nothing.
- Mesh density is an edit-mode property; the two transform kinds (raster mesh, vector warp baked into
  the PNG) compose (`tab/create_upload.rs`, `tab/vector_transform.rs` headers).
- Colors in `render_data` and every `source_rgba` are STRAIGHT alpha (`tab/export.rs` header).
- Export never loses a page silently: a worker that panics fails the run (one-to-one:
  `typing.export.worker_failed_error`; collecting: `typing.errors.export_page_panic`), with the panic
  payload in the log. A PSD page is written as `<stem>.psb` when `psd_size` chooses PSB.

**Whole-chapter operations** (export, project save, image-set flatten) need every page resident:
- They use the async preloader and gate on its PASS COMPLETION, never on residency, so a page whose
  decode fails cannot hang them (both consumers tolerate a non-resident page). Export also waits for
  the clip-mask loader and for every page's projection to be current; клин is not gated (disk fallback).
  Export and save / flatten are mutually exclusive through `save_busy` (`tab.rs` header).
- Project save (`studio.rs`) gates on layers only: `StudioApp::request_save_to_project` (toolbar and
  both exit-dialog «save chapter» buttons) saves at once when `all_pages_loaded`, else starts
  `begin_preload_all_pages` and sets `pending_save_after_preload`; `drive_pending_save_preload` (every
  frame, before the tab draw, any active tab) advances it, shows `app.save.preparing_pages` and dispatches
  once `deferred_save_ready(preload_active)`. Save-on-exit keeps the app alive until the deferred save
  completes; `on_exit` never triggers a save. Pinned in `studio.rs` (`save_trigger_decision`,
  `deferred_save_does_not_hang_on_decode_error_giving_up`) and here
  (`export_dispatch_gate_pass_completion_masks_and_mutual_exclusion`).
- FLATTEN TO FILE (image-set «Сохранить», `tab/flatten_to_file.rs`): the session controller calls
  `prepare_flatten_to_file` every frame from any tab until `Ready`, then `request_flatten_to_file`, and
  collects with `poll_flatten_to_file`; the composite is the export's, the digest skips an unchanged
  page, the write is atomic and symlink-preserving. Without `project_export` the actions tab hides the
  export controls and file dialogs default to `ProjectData::user_facing_dir()`.

**Text rendering and fonts** (ARCHITECTURE §8; the font model's contracts are in
`panel/MODULE_README.md`):
- Fonts reach the renderer BY IDENTITY through `panel::TabFontProvider`: the identity is the
  representative face's PostScript name, `%{16 hex content hash}`-suffixed only when another file
  claims the name with different bytes (byte-identical claimants merge). Display names are for showing
  only. Persisted `render_data.text_params` is schema 2 with the identity under `font`; legacy blobs
  resolve through read-only aliases and are converted on load (`tab/codec.rs`, schema owner
  `panel/text_params_schema.rs`), never when the font is not installed or only its path matches.
- Each panel holds an `Arc<dyn FontProvider>` rebuilt on every font-list (re)assignment; the tab copies
  it each frame and captures it into every render request. The advanced-form metric resolves through the
  same provider. Custom fonts are recipes compiled by `custom_fonts/` and served by the same provider.
- Every surface showing CHAPTER TEXT with an egui font offers it to `ui_fonts::ensure_covers` first
  (`create_upload.rs::draw_text_editor`, `panel/create_advanced.rs::draw_text_accordion`,
  `tab/panels.rs::draw_layers_tab_body`); the preview panel shows an image and needs none.
- An egui resource this tab registers is NAMED BY ITS CONTENT, never by a counter (a reload rebuilds
  `StudioApp` in the same `egui::Context`, and `add_font` keeps a name's first bytes).

**General**
- Do not hold shared-model `Mutex`es during analysis, rendering, composition, I/O or callbacks; snapshot
  and release. Worker and serialization errors are surfaced (status line + log), never ignored.
- Keep page px, scene, UV and screen coordinates explicit; buffer sizes are checked (`width * height *
  4` RGBA, `width * height` masks) and rejected, never panicked on.
- UI strings go through `t!` / `tf!` (keys `typing.*`). Data literals stay Russian
  (`dev-docs/i18n_exclusions.md`): built-in formula-preset names (`panel/presets_io.rs`, §A1), PSD layer
  names (`psd_export.rs`, §A5), the bundled-font identities (§A7). Widget ids of localized labels get a
  stable `id_salt` (`egui::ComboBox` has none: use `ComboBox::new(id_salt, label)`).
- Section expansion of the «Параметры» tab is durable through the tab's `TabExtras` (key
  `section_flag_key` = `"{id_salt}#create|#edit"`; `panel/create_main_text.rs` header).
- `BubbleClass::Hint` bubbles are never a text source (`tab/helpers.rs` header); any new bubble -> text
  path adds the same class check.
- New runtime logic needs focused tests or a documented reason.

## Storage and external boundaries
- Chapter: `layers.json` (payload codec `ms_models::layer_model::text_payload`) + PNGs under
  `ProjectPaths::layers_dir`; `ProjectPaths::text_images_dir` keeps page masks and legacy
  `text_info.json`.
- App fonts dir: `fonts/fonts_data.json` (per-font settings, imports, virtual groups, saved custom fonts;
  version 4), `fonts/presets.json` (create presets; version 3), `fonts/custom_cache/`. Title:
  `color_presets.json`, `char_favorites.json`. `user_config` `TextTab` keys owned by `panel/presets_io.rs`,
  `panel/advanced_form_params.rs` and the exit-only keys of `tab/studio_tab.rs`.
- Shared models enter through `set_bubbles_model`, `set_overlays_model`, `set_layer_doc`.
- Known gap (accepted): the PSD writer lists every text layer as visible regardless of doc / PS-group
  visibility (`psd_export.rs` header).

## Editing map
- New field of the tab: `tab.rs`; logic in the matching `tab/` file (`tab/MODULE_README.md` map).
- Selection, non-move drags, raster menu, duplication: `tab/selection_rasters.rs` (duplication's
  command in `tab/input.rs`, menu item in `tab/draw_page.rs`, Z placement in `tab/doc_layers.rs`).
- Moving a layer (any source, either kind): `tab/move_layer.rs`; pure math `tab/mesh_geometry.rs`.
- Per-page drawing: `tab/draw_page.rs` (follow "applied after the paint pass").
- When an edit is written: `tab/persist.rs`; render / save jobs: `tab/render_jobs.rs`.
- A binding, context, hint or command: `tab/input.rs` (+ the widget's gesture site).
- A studio-root hook or exit-only key: `tab/studio_tab.rs` (keys and defaults are persisted user data).
- Vector transform: `tab/vector_transform.rs`; deform / hit-test math: `tab/mesh_geometry.rs`.
- Persisted overlay schema: `tab/codec.rs` (parse / normalize), `tab/persist.rs` / `tab/doc_layers.rs`
  (write), `tab/export.rs` (export), schema owner `panel/text_params_schema.rs`.
- Export composition or routes: `tab/export.rs`; image-set flatten: `tab/flatten_to_file.rs`;
  PSD container limits: `psd_size.rs`; format side limits: `image_encode.rs` (`ImageSaveFormat::max_side`);
  re-pagination / PDF bytes: `export_repaginate.rs` / `pdf_export.rs` (pure; I/O stays in `tab/export.rs`).
- Panel UI, presets, font loading, inline tags, effect cards: `panel/` (its editing map).
- Clip masks: `mask.rs`; bubble centering: `auto_typing.rs` + `tab/autotype.rs`.
- Text layout / raster / effects: the `render_next` public contract first, then
  `crates/ms-text-render/src/MODULE_README.md`.
