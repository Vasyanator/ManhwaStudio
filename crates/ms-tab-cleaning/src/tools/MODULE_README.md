# Module: crates/ms-tab-cleaning/src/tools

## Purpose
The concrete tools of the Cleaning tab and the shared bases that connect tool input, preview
state, region editing, mask editing and the final clean-overlay commits.

## Architecture
`base.rs` defines the `CleaningTool` trait consumed by `CleaningTabState`. The tab owns tool
selection and hands the active tool its input (`ms-input`, `../input.rs`): the tool publishes its
contexts (`input_contexts`, read before the router's frame), takes this frame's commands, axes and
shared brush actions in `apply_input` (before `canvas.draw`), receives its canvas gestures from
the tab's stroke driver (`../canvas_input.rs`: `stroke_begin` / `stroke_update` / `stroke_end` /
`stroke_cancel`, `on_page_press`, `wants_primary_stroke` as a state veto), reads its own
surfaces' targeted gestures from the `InputFrame` of `draw_overlay_ui`, and names the current
bindings in its hints (`set_input_labels`). No tool reads a key, a modifier or the wheel. The tab
also dispatches floating-window drawing, cursor painting and backend availability.

Four shapes of tool, from the bases up:
- **Brush tools** (`BrushToolBase`) draw into a local tiled scratch overlay committed to
  `CanvasView` only at stroke boundaries; the committed stroke stays on screen as a
  `RetiringPreview` until the canvas shows the written pixels (the page is named in
  `overlay_suppressed_pages` meanwhile).
- **Region tools** (`RegionEditToolBase`) select an overlay rectangle, load the composited source
  page plus current clean overlay on the shared loader worker, show a detached region-editor
  window and insert the accepted result. **Mask-inpaint tools** (`RegionMaskInpaintToolBase`) add
  editable binary masks, an optional sample mask, «Сгенерировать маску» and worker-thread run
  closures. A tool with no painted mask builds on `RegionEditToolBase` ALONE and then owns the run
  channel, undo, result preview and Escape itself (`watermark_removal/`).
- **On-canvas region tools** use `region_edit_v2/` instead of a window: a FRAME that lives on the
  canvas for the whole session, driven from `draw_overlay_ui`, plus the generic host
  `RegionEditHost` (compact part in «Выбранный инструмент», main part in its own dock panel) over
  an engine catalog behind `AiEngine`. A consumer is a `HostSpec` plus a catalog: the local-model
  `ai_editor/` and the cloud `ai_api_editor/`.
- **On-canvas gesture tools** built directly on `CleaningTool` (`patch/`).

Mask generation is HOST-NEUTRAL and lives in `mask_generation.rs`: the four sources (the text
detectors ComicTextDetector, PaddleOCR, Surya through the translation module's typed helpers, and
the streamed watermark detector), their availability rule, the detection worker and the two
shared controls. Both hosts read it and neither may fork it: `RegionMaskInpaintToolBase` writes
the answer into its editor mask, `region_edit_v2/host.rs` into the selected layer of its frame.

AI-backed tools and engines send region and mask as raw PNG bytes in the IPC request blob,
encoded by `region_png.rs` (the localized face of `ms_tools::png_wire`); the plain call, the
two-image blob, the strict answer decode and the `CallError` mapping are `backend_call.rs`, whose
header also lists the three transport shapes (`call`, `call_streaming`, `begin_call` +
`wait_streaming`). App-managed models are ensured through `ms_sysprobe::ai_models`; those
downloads are cancellable because the run's JOB object owns the `EnsureCtx` flag
(`ai_editor/engines/run_job.rs::EngineRunJob`, `mask_generation::MaskGenerationJob`); no run of
`base.rs`'s mask-inpaint editor downloads a model.

## Files and submodules
- `mod.rs`: module exports for the cleaning tab.
- `base.rs`: `CleaningTool`, stroke / cursor types, the brush scratch pipeline and
  `RetiringPreview`, `RegionEditToolBase` (selection, diversion, loader, editor window),
  `RegionMaskInpaintToolBase`, the region loader worker, and the shared `pub(super)` coordinate
  and colour helpers. Its header holds the selection, refusal, loader, editor-view and
  trait-extension contracts.
- `tiled_layer.rs`: the GPU side of every image a tool shows that may exceed one texture —
  `TiledLayer` (a `ms_widgets::tiled_image::TiledImage` under the crate's layer policy: edit tile
  side, unlimited budget, untinted paint, `cleaning: the` log names), `TintedMaskLayer` (a mask as
  tinted tiles built per tile) and the ONE mask tint rule (`tinted_mask_pixel`).
- `mask_generation.rs`: the host-neutral core of «Сгенерировать маску» (sources, availability,
  worker, watermark model catalog and downloads, shared controls).
- `backend_call.rs`: the one owner of the plain backend call shared by tools and engines.
- `region_png.rs`: the cleaning face of `ms_tools::png_wire`; the only PNG codec of backend payloads
  in this crate.
- `zamazka.rs`: the primary paint / erase / eyedropper / rectangle tool for direct overlay edits.
- `stamp.rs`: the stamp tool — from `project/alt_vers/<name>` or the current page with a
  Photoshop-like source point; dense current-page commit.
- `gradient.rs`: local mask fill by Lab scanline estimation and screened-Poisson consolidation.
- `texture_synthesis.rs`: local inpaint through the `texture-synthesis` crate, optional sample mask.
- `flux_fill.rs`: the FLUX.1-Fill-dev tool (`inpaint.flux_fill` streaming, `.unload`), modes
  object removal (default) and inpaint.
- `watermark_removal/`: the «Удаление водяных знаков» tool — `MaskOnly`, `Clean` (experimental)
  and the chapter mode «По главе (точное вычитание)»; own `MODULE_README.md`.
- `watermark_library.rs`: the on-disk library of measured watermarks (one directory per entry,
  atomic staged writes, export / import). Pure I/O and serde.
- `watermark_entry.rs`: the bridge between the engine (`../watermark_chapter/`) and the library:
  stored <-> engine mapping, reference-crop intake, joint footprint and trim, auto-match ranking,
  card material. GUI-free.
- `watermark_library_window.rs`: the body of the «Библиотека знаков» dock tab (card list and one
  entry screen), every job on a worker.
- `patch/`: this tab's host of the «Заплатка» tool (the core is `ms_tools::patch`); own
  `MODULE_README.md`.
- `region_edit_v2/`: the on-canvas region-editing framework and the generic host; own
  `MODULE_README.md`.
- `ai_editor/`: the «ИИ-редактор области» tool — `AI_EDITOR_SPEC` plus its engine catalog
  `engines/`; a model is an engine of this tool, never a `CleaningTool`. Own `MODULE_README.md`.
- `ai_api_editor/`: the «ИИ редактирование (API)» tool — `AI_API_EDITOR_SPEC` with ONE cloud
  engine over `ms_ai_api::image_edit`; needs neither backend nor Torch. Own `MODULE_README.md`.

## Contracts and invariants
- Source pages decoded by the tools (`stamp.rs`, `zamazka.rs`, the watermark chapter run
  `watermark_removal/chapter_state.rs`) go through `ms_page_ops::page_decode` (page limits); an
  oversized page is logged and, where the tool has an error path, refused with
  `ms_project::page_too_large_message`. Region-sized inputs (watermark reference crops, backend
  answers) stay on `image`'s defaults.
- Tools mutate clean overlays only through `CanvasView` APIs (`replace_overlay_region*`,
  `commit_overlay_page_to_model`), never `CleanOverlaysModel` storage directly.
- Region, mask and output sizes must match before processing or applying. Empty images or masks
  return the original region or a clear user-facing error. The empty-mask WORKING MODE of the
  "you may change it" engines is no exception on the wire: `mask_for_run`
  (`region_edit_v2/engine.rs`) sends a solid all-`255` mask, never an empty one.
- `RegionEditToolBase` cannot guarantee a size contract; a consumer with one re-validates the
  loaded region on its run path (`base.rs` header).
- File decode, page loading, AI calls, model scans / downloads and CPU-heavy inpaint run off the
  GUI thread; GUI code polls channels, updates textures and applies prepared patches. Shared model
  locks are held only to snapshot or apply, never across decode, detection, IPC or texture builds.
- AI tools that need Torch honor the backend availability the tab supplies and fail visibly when
  the backend or a model is missing. Mask generation's availability rule lives ONLY in
  `MaskSource::is_available`; a host adds its own block reasons beside it, never instead.
- A unit test never starts a real detection (`MaskGenerationSpawner` stub; `mask_generation.rs`).
- Tool registration is FOUR steps, none optional: the `mod.rs` export, the `use` list in
  `../tab.rs`, the `CleaningTabState::default` vector, and the matching index group array
  (`BRUSH_*`, `MASK_REMOVAL_*`, `AREA_EDIT_TOOL_INDICES`); an index missing from the groups is
  registered but never drawn.
- `CleaningTool` extension hooks (`set_panel_rects`, the `wants_main_panel` / `draw_main_panel`
  and `wants_library_panel` / `draw_library_panel` pairs) run their bodies inside
  `CanvasView::draw` and may mutate only the tool; each `wants_*` is re-asked every frame (`base.rs`).
- Session capabilities, tool side: `CleaningTool::set_session_capabilities`
  (`ms_models::SessionCapabilities`, defaulted no-op) is pushed every frame BEFORE `canvas.draw`.
  Two tools react, both off in a single-image session: without `series_watermark_library` the
  watermark tool never runs or offers «По главе» and hides the library panel
  (`effective_watermark_mode`, `start_chapter_request` refuses; the chapter mode would key the
  GLOBAL library by the scratch root); without `alt_versions` the stamp tool forces `CurrentImage`
  and hides its mode row (`stamp_mode_for_session`). A persisted mode is rewritten only by a real
  pick.
- An on-canvas tool never publishes `cleaning.editor_window` (it also switches off the
  clean-overlay undo, acceptable only for a modal window): `region_edit_v2` publishes
  `cleaning.region_frame`, `patch/` `cleaning.tool.patch`, both pinned by tests. A surface of its
  own is not the canvas view for the router, so the tab's strokes and cursor stop over it; its
  gestures are targeted ones resolved from its own `Response`s (`InputFrame::gesture_for`).
- A surface that must stay visible while the pointer is elsewhere is painted from
  `draw_overlay_ui` through `ctx.layer_painter(LayerId::new(Order::Middle, …))`, never from the
  pointer-gated `draw_cursor`; a bare layer painter registers no `Area`, so it neither occludes
  canvas input nor trips the tab's z-order check.
- On-canvas geometry is stored in PAGE pixels and re-projected every frame (a stored screen rect
  drifts on scroll or zoom): `region_edit_v2`'s frame, `patch/`'s polygon.
- Stroke-preview retirement is display only and released at the top of a frame (`STATE.md`
  S-096; rule and known limit in the `base.rs` header).
- Shared helpers have one owner, and a copy in a tool is a defect: the `base.rs` coordinate pair
  and chunk helpers plus `overlay_pixel_for_final_color` (re-exported from `ms_tools`); the PNG
  codec (`region_png.rs` over `ms_tools::png_wire`); the plain backend call (`backend_call.rs`);
  gradient-domain / Laplace maths (`ms_tools::red_black_sor_sweeps`: build `lam` / `denom` / `u0`
  around it, `lam = 0` inside the region, a large `lam` to pin known values, and pad the region by
  at least one pixel because the kernel never writes its border); polygon / lasso rasterization
  (`ms_tools::fill_polygon_spans`, shared with the PS editor; a tool that also tests "inside the
  selection" must use the same even-odd rule or the answers disagree at the edges).
- **No selection- or page-sized single texture.** A selection, a visible page part, a mark preview
  or an SDXL latent preview can exceed the backend's `max_texture_side` (egui_glow asserts it), so
  each is a `tiled_layer::TiledLayer` / `TintedMaskLayer` (tile side `EDIT_TILE_SIDE`, capped by
  the backend), uploaded with an unlimited budget; an edit marks only its tiles dirty
  (`mark_dirty` + sync) or patches resident tiles (`patch`). A tiling error follows the owner's
  log-once policy (`TiledImage::sync_logged` & co.: one line per failed geometry, that layer shows
  nothing, a new geometry is retried); no crate-local latch, no single-texture fallback. The pixel
  box a brush segment can touch (dirty marking, the Zamazka patch) is the `ms_tools` owner
  (`LineSegmentPx::footprint` / `brush_segment_footprint`), never a local copy. Direct `load_texture`
  stays only where the size is proven small: the stamp cursor (brush patch, radius at most the
  `MaskBrush` maximum) and the watermark library window (`thumbnail`, at most 128 px).
- Watermark tool, library and intake contracts: `watermark_removal/MODULE_README.md` and the
  headers of `watermark_library.rs`, `watermark_entry.rs`, `watermark_library_window.rs`. Honest
  reporting is a contract (`dev-docs/watermark_chapter_decomposition_plan.md`, corrections), and a
  stored FOOTPRINT is the mark's own extent plus a safety border (`../MODULE_README.md`).

## Editing map
- A new cleaning tool: implement `CleaningTool`, then the four registration steps above.
- How an editor image, mask, scratch or preview reaches the GPU (tiles, dirty marking, the mask
  tint): `tiled_layer.rs`; tile size, upload mechanics and the error latch: `ms_widgets::tiled_image`;
  the brush-segment dirty box: `ms_tools::brush_segment_footprint`.
- Brush radius, scratch preview, stroke commit, dirty tiles: `BrushToolBase` in `base.rs`; the
  retirement of a committed preview: `RetiringPreview` / `release_retiring_preview` there (shared
  with `stamp.rs`).
- Region selection, composited-region loading, editor zoom / scroll, apply: `RegionEditToolBase`
  in `base.rs`. A tool that wants a finished selection WITHOUT the editor arms
  `set_selection_diverted` and collects the rect with `take_diverted_selection`; the parked rect is
  dropped whenever the diversion is turned off or the selection is cancelled, so the flag must
  track the tool's own reason every frame.
- Mask editor controls, sample-mask handling, worker-run lifecycle: `RegionMaskInpaintToolBase`
  in `base.rs`.
- Mask generation (a source, its parameters or availability rule, the watermark model catalog,
  the streaming progress, the detection call, the source picker): `mask_generation.rs`; edit a host
  only for where the answer is written (`base.rs` or `region_edit_v2/host.rs`) or for a block
  reason of that host's own.
- Direct paint: `zamazka.rs`; alt-version or current-page stamping: `stamp.rs`.
- The patch tool: its selection gesture and ROI / refusal geometry `ms_tools::patch`; the
  seamless-cloning maths `ms_tools::patch::membrane`; how a patch is STORED or its region loaded:
  `patch/mod.rs` here. Read both `MODULE_README.md`s first.
- Local fill / inpaint algorithms: `gradient.rs` (its dilation is `ms_raster::dilate_square`
  behind a `bool` adapter) or `texture_synthesis.rs`.
- How request PNGs are encoded: `ms_tools::png_wire` (bytes) or `region_png.rs` (error texts).
  The two-image blob, the plain call / unload, the strict result decode or the wording of a failed
  call: `backend_call.rs`.
- The watermark tool, its chapter mode, the library, its screen and the reference intake:
  `watermark_removal/MODULE_README.md` (editing map); the maths behind them `../watermark_chapter/`.
- The on-canvas region frame: `region_edit_v2/` (read its `MODULE_README.md` first); what a
  hosted tool DOES with it: `region_edit_v2/host.rs` / `host_panels.rs`; where its main panel sits:
  `cleaning_default_dock_layout` in `../tab.rs`. Which engines the «ИИ-редактор области» offers:
  `ai_editor/engines/` (its id, title, salts, log tag: `AI_EDITOR_SPEC` in `ai_editor/mod.rs`).
  The cloud tool's engine, settings and run worker: `ai_api_editor/`; providers, models, size
  rules, keys and HTTP: `ms_ai_api::image_edit`.
- FLUX.2 klein, LaMa, SDXL and the other engines are engines of «ИИ-редактор области», not tools:
  `ai_editor/engines/MODULE_README.md`. The LaMa catalog (shared with SDXL's prefill picker through
  `lama_v2_model_catalog`) is `ai_editor/engines/lama/catalog.rs`. Backend method names live in
  `ms_backend_ipc::protocol`.
