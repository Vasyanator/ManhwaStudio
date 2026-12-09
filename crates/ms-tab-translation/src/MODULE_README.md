# Module: crates/ms-tab-translation/src

## Purpose
Translation tab runtime: OCR, text detection, machine translation, translation-focused bubble
editing, composed text export and the translation-specific canvas hooks.

Crate root of `ms-tab-translation`, re-exported by the binary from `src/tabs/mod.rs` as
`crate::tabs::translation`, so every `crate::tabs::translation::…` path stays valid. Layer: above
`ms-canvas` / `ms-models` / `ms-widgets` / `ms-tools`, `ms-local-ai` (backend health, local-AI
availability) and `ms-tabs-simple` (character and term entries feed the MT glossary); below
`studio.rs` and the `cleaning` tab. It must never name `studio`, `launcher`, `ms-settings-ui` or a
tab above it. Items reachable from outside the crate
(`machine_translation::translate_texts_via_translator`, `text_detector`'s mask helpers,
`panels::machine_translation::{MtLanguage, MT_SOURCE_LANGUAGES}`) are `pub` for that reason and
carry a note saying so.

## Architecture
- `TranslationTab` (`host.rs`) is the program tab the studio root holds: it owns the tab's
  `CanvasView` and its `TranslationTabState` (so the split borrow `(&mut canvas, &mut state)`
  stays inside this crate), draws them inside the root's `CentralPanel` and implements
  `ms_studio_tab::StudioTab` (input declarations and contexts, dock builder, GPU eviction,
  source-page window, NEAREST sampling, hidden-tab drain, exit-only
  `Canvas.translation_hint_collapsed`).
- `TranslationTabState` (`tab.rs` + `tab/`, map in `tab/MODULE_README.md`) is the orchestrator
  and the `CanvasHooks` implementation: panel state, controllers, footer caches, detection
  storage, OCR selection state, debounced settings persistence. Its per-frame orchestrator is
  `draw_canvas_overlay_top_left`, which ends by running the panel dock.
- Long work lives in controllers with worker threads; the tab only polls them:
  - `ocr.rs` (+ `ocr/`): `TranslationOcrController` — eight engines (MangaOCR, EasyOCR, PaddleOCR,
    PaddleOCR-VL, Surya, Baberu over backend IPC `ocr.*`, MangaOCR / PaddleOCR / Baberu also
    native ONNX; AI API over `genai`; NeuroLate cloud), route selection, external-model gate,
    post-OCR processing.
  - `text_detector/`: `TranslationTextDetectorController` — page boxes + editable 0/255 masks
    (Classic, PaddleOCR native or backend, CTD, Surya, NeuroLate); the plan / tile / stitch /
    postprocess pipeline is `ms_text_detect`, the runners only run the forward pass. Its region
    helpers are reused by Cleaning's mask tools.
  - `machine_translation.rs`: `TranslationMtController` — plain runs (Google / Yandex / DeepL
    through `machine_translators/`, built-in HTTP or the browser extension per
    `mt_transport`) paced by `mt_limits/`, and AI API runs (batched chat with context pruning,
    answers read by `ai_mt_response.rs`).
  - `ms_model_store::controller` (compatibility path `ocr_model_download.rs`) and
    `ms_model_store::status_view` (path `model_download_status.rs`): explicit downloads of the
    EXTERNAL model bundles and how a download reads; also used by `ms-tab-cleaning`.
- `panels/` hold side-panel UI that returns typed options / actions and owns no worker; the tab
  turns actions into controller requests, canvas changes, settings or storage jobs.
- The tab hosts the shared panel dock (`crates/ms-widgets/src/panel_dock`): «Лента» (the
  canvas'), «Последние персонажи», the «Инструменты» toolbar and five independently switchable
  tools (Bubbles, OCR, Composition, MT, Text detector) — `tab/dock.rs`, `tab/tool_panels.rs`.
- Backend health (`ms_local_ai::backend_health`) and the local-AI availability rule
  (`ms_local_ai::local_ai`) are read, never owned, here.

## Input
The tab reads no key, modifier, wheel or raw pointer button: the studio's
`InputRouter::begin_frame` decides before any tab draws, and this crate reads the resulting
`InputFrame` (`TranslationDrawParams::input`). `input.rs` is the one owner of what does what
(commands, modes, canvas-wide `Drag` gestures on `ms_input::view::SURFACE`, the lines / mask /
advanced-window sub-scopes, contexts, binding labels); commands execute in `host/hotkeys.rs`, the
canvas pointer drivers are `tab/canvas_input.rs`, the advanced window's gestures `adv_rec.rs`.

## Files and submodules
- `lib.rs`: module wiring; re-exports `TranslationTab` (+ `TranslationDrawParams`) and
  `TranslationTabState`; everything else reaches the studio through `StudioTab`.
- `host.rs` (+ `host/hotkeys.rs`, `host/tests.rs`): `TranslationTab`, its draw and `StudioTab` impl.
- `input.rs` (+ `input/tests.rs`, the declarations golden): every input action, contexts,
  `recent_char_rank`, `TranslationInputLabels`.
- `tab.rs` + `tab/`: `TranslationTabState`, shared runtime types and the behaviour split by
  concern (own `MODULE_README.md`).
- `ocr.rs` + `ocr/` (own `MODULE_README.md`): OCR controller and worker, IPC via
  `ms_backend_ipc::shared_client()` (`begin_call` / `CallHandle` for cancel), AI API OCR, native
  routing, crops (`crop_image_with_placement`), page image LRU, external-model gate.
- `ocr_case_fix.rs`: pure post-OCR ALL-CAPS -> sentence-case normalization.
- `page_crop.rs`: the one uv selection -> page pixel rect rule (`uv_rect_to_pixel_rect`), shared
  by the OCR crop and the detector's region detection.
- `text_detector/` (own `MODULE_README.md`): detector controller, runners, classic detector,
  NeuroLate detector, region detection, storage format.
- `machine_translation.rs`: MT controller, run threads, AI API batching, plain-MT run loop
  (`PlainMtRun`), `translate_texts_via_translator` (the Cleaning tab's String-typed entry).
- `ai_mt_response.rs` (native): pure reading / validation / merging of AI MT answers
  (`BatchCollector`), content warnings, strict-output schema.
- `machine_translators/` (own `MODULE_README.md`): Google / Yandex / DeepL providers behind
  `MachineTranslatorBackend`, plus `browser.rs` (the same services through the extension).
- `mt_transport.rs`: the live per-service transport (`current` / `set` /
  `seed_from_user_settings`); the persisted value and writer are `ms_config::mt_transport`.
- `mt_limits/` (own `MODULE_README.md`): the process-wide MT request limiter; its static registry
  is a documented exception to global §5.
- `neurolate.rs` + `neurolate/` (own `MODULE_README.md`): per-title `NeurolateSettings`
  (`OCR.params.neurolate`), the one owner of their "Auto" rules and of `request_params`.
- `panels/` (own `MODULE_README.md`): OCR, bubbles / footer, MT, text detector, composition and
  composition presets, OCR language catalogs.
- `adv_rec.rs`: the advanced-recognition window (async crop preparation, brush overlay, rotation,
  zoom, local selection OCR); its brush and the detector mask brush take the shared
  `ms_tools::mask_brush` actions (`brush_input_active` / `apply_brush_input`). The preview and
  its overlay are `ms_widgets::tiled_image::TiledImage`s (a selection or its rotated box may
  exceed one texture); strokes patch only the reachable preview pixels (reach: the brush owner's
  `ms_tools::LineSegmentPx::footprint`, rotated locally). Tiling failures use the owner's logged
  family (`TiledImage::*_logged`); no private latch. Tests: `adv_rec/tests.rs`.
- `ocr_model_download.rs`, `model_download_status.rs` (`pub`): compatibility paths only
  (nothing lives there; `ms-tab-cleaning` imports them).

## Contracts and invariants
- Page-sized decodes (`adv_rec.rs` page load, `ocr.rs` page cache and the advanced-recognition
  override PNG, `machine_translation.rs` external image / page crop and the preview re-decodes)
  go through `ms_page_ops::page_decode` (page limits of `ms_raster::page_limits`); an oversized
  file is logged and refused with `ms_project::page_too_large_message`.
- Input action ids are persistence keys (`user_config` -> `Hotkeys`): never rename one. Every
  declared command has an execute arm (`host/tests.rs`); `input/tests.rs` pins the set; the
  root's `input_registry_golden` only checks the merged registry.
- Only `TranslationTab` touches the Translation canvas for the root (`canvas()` / `canvas_mut()`
  and the `StudioTab` hooks). Canvas integration stays behind `CanvasHooks` / typed `CanvasView`
  APIs; never duplicate canvas bubble or viewport state machines here.
- OCR, detector, MT, storage load / save, crop preparation and backend health never block the GUI
  thread. Shared model locks are released before image decoding, HTTP, composition / export,
  storage I/O or callbacks.
- Background results reach the shared models whether or not the tab is active: the hidden-tab
  drain (`tab/background.rs`) and the draw call the SAME consuming poll methods, so a result is
  applied once. A new background job that writes a shared model is added to `BackgroundWork` and
  drained in both places. Toasts and the OCR clipboard copy may fire while hidden (accepted).
- `draw_canvas_overlay_top_left` reaches its dock block on EVERY active frame (detached dock
  windows exist only while `PanelDock::end` shows them). `translation_default_dock_layout` is the
  dictionary of this tab's dock tabs and is registered both through
  `StudioTab::default_dock_layout` and `ensure_default_layout`; a dock tab missing from it is
  dropped from the stored arrangement.
- A tool is open iff its `ToolToggles` flag is on; nothing reads that from the dock output. The
  `tool.<name>` flag keys and `translation.tool*` tab ids are persistence keys.
- Every request ends in exactly one terminal event (OCR: `Recognized` / `RecognizeFailed` /
  `RecognizeCancelled`; detector: `DetectCancelled` among others), so the tab's pending targets
  (`pending_ocr_regions`, bubble inserts, the detector batch) are always released. A stopped or
  cancelled request is never an error toast.
- MT worker events are accepted only for the active run id; detached run output never mutates
  canvas state. AI MT results are matched by bubble id (the per-ImageBubble mode alone accepts a
  wrong id for its single target).
- Post-OCR processing is ONE helper, `ocr::apply_post_ocr_processing`, called by all three
  recognize routes (AI API, native ONNX, backend IPC): engine parity of published text.
- App-managed OCR / detector models resolve through `ms_sysprobe::ai_models`; EXTERNAL bundles
  are never downloaded implicitly (`ocr::gate_external_models` refuses naming the panel's
  button; `ocr::external_model_specs` owns engine -> bundle). Missing models, backend failures,
  unavailable credential stores, AI API failures and unsupported engines surface clear errors.
- AI API keys live only in the OS credential store (`ms_ai_api::keys`), never in settings.
- Status colours are never hand-typed: toasts and the detector status line take an
  `ms_theme::Severity` by meaning; panel labels use `ms_theme::status::*`; the selection
  rectangles `ms_theme::canvas::SELECTION`.
- Local-AI gating: `--no-ai` means "no LOCAL runtimes" (backend, native ONNX). Cloud AI API OCR /
  MT, NeuroLate and the plain translators are never gated by it or the platform; only a route
  needing an off runtime is refused (`LocalAiOff::user_message`). Every route decision goes
  through `AiRouteKind::availability` (OCR: `ocr::ocr_route_availability`; detection:
  `TextDetectorAlgorithm::availability` + `DetectorRoute::route_kind`), the runtime through
  `local_ai::effective_ai_runtime`. Native ORT is published as armed only when
  `local_ai.native_onnx` is `Ok`.
- NeuroLate (cloud, paid): ONE `NeurolateSettings` store and ONE `NeurolateKeyPanel` per tab;
  language and comic type always from `neurolate::request_params`; the key is read on workers
  only and never logged; a paid request is never retried (block OCR skips its automatic retry:
  `OcrEngine::retries_failed_block_request`).
- Single-image session: the tab never asks the project for its session kind; it reads
  `ms_models::SessionCapabilities` pushed by the root (`set_session_capabilities`, copied into
  `AiMtOptions::session_caps`). No title document is read (empty roster, MT notes / characters /
  terms toggles hidden AND ignored, persisted values untouched), no detection storage. Every file
  dialog that sets a starting directory uses `ProjectData::user_facing_dir`, never the scratch.
- HINT ATTACHMENT: a `BubbleClass::Hint` is an author note to the translator, bound FORWARD in
  the canvas bubble order to the next ordinary replica, emitted only with it (a trailing hint is
  force-emitted at the end). The full rule is documented once, in `panels/MODULE_README.md`; do
  not restate it. Hints never enter MT and are exempt from the status border and scrollbar marks.

## Editing map
- Input action, default binding, conditions, hint text from bindings: `input.rs` (+ golden);
  what a command does: `host/hotkeys.rs`; canvas selections, lines editor, mask brush:
  `tab/canvas_input.rs`; per-frame canvas configuration or evicted caches: `host.rs`.
- What `--no-ai` or a platform switches off: `crates/ms-local-ai/src/local_ai.rs`; which OCR
  selection runs on what: `ocr::ocr_route_kind` / `ocr_route`.
- Canvas hooks, OCR selection flow, detector storage, footer sync, settings: the matching
  `tab/` child (`canvas_hooks.rs`, `ocr_flow.rs`, `detection_storage.rs`, `characters.rs`,
  `settings_io.rs`). Toolbar and tools: `tab/tool_panels.rs`; dock layout, recent-character
  cards: `tab/dock.rs`; the «Лента» tab itself: `crates/ms-canvas/src/`.
- Character list content / order / rebuild: `tab/characters.rs`.
- OCR engines, requests, IPC methods, crops, page cache: `ocr.rs` + `panels/ocr.rs`; external
  model specs and gate: `ocr.rs` (the Surya detector's: `text_detector/backend.rs`); probing and
  downloading: `crates/ms-model-store/src/controller.rs`.
- Detector algorithms, masks, region helpers: `text_detector/` + `panels/text_detector.rs`
  (block order / cap and mask normalization: `ms-text-detect`).
- MT runs, providers, cancellation: `machine_translation.rs`, `machine_translators/`,
  `panels/machine_translation.rs`; through the browser: `machine_translators/browser.rs`, the
  extension block and workers `tab/browser_extension.rs`; pacing and long-text split:
  `mt_limits/` (numbers only in `mt_limits/table.rs`).
- Bubble list and footer fields: `panels/bubbles.rs` + `tab/characters.rs`; composed text:
  `panels/composition.rs` (bubble order rule: `ms_project::bubble_order`).
- Advanced manual OCR window: `adv_rec.rs` (dispatch stays in `tab/ocr_flow.rs`).
- NeuroLate settings and "Auto" rules: `neurolate.rs` / `neurolate/view.rs`; key panel and
  request params: `tab/neurolate.rs`; detector answer -> mask + blocks:
  `text_detector/neurolate.rs`; OCR engine step: `ocr/neurolate.rs`; when a selection rides on
  its OCR answer: `text_detector/region_detect.rs` + `tab/detector_region.rs`.
