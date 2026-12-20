# Module: crates/ms-launcher/src/new_project

## Purpose
Content of the launcher's "New Project" window. This module gathers source pages, prepares ribbon images,
downloads or imports external chapter content, and saves the resulting project without blocking the
main launcher UI.

## Architecture
UI-facing state lives in `window/` (`NewProjectWindowState`, split by area into child files; see
`window/MODULE_README.md`). The launcher hosts it in an `ms_widgets::EmbeddedWindow`
(which alone decides separate OS window vs embedded) and calls three entry points per pass:
`poll` (every worker; on every pass the window is open, also while covered or collapsed),
`show_content` (form, ribbon preview, crop/manual-cut UI and the window's own dialogs; only while
the window is visible) and `show_children` (the batch-processing child `EmbeddedWindow`). On a
user close the launcher calls `on_window_closed`, which also closes batch processing and cancels the
quick download together with its test-chapter check (`cancel_quick_download_slot`). Long-running behavior is split into controller
modules that expose `begin`/`poll` style APIs over channels: source import, project catalog/save,
quick download, advanced Selenium download, stitching, waifu2x, clipboard/screen capture, and
batch processing.

Image import normalizes external files into `ImportedImage` and `RibbonPage` values from
`ribbon.rs`. File image formats are detected from file signatures before decoding; extensions are
used only for picker filters, archive type selection, and lightweight name ordering where bytes are
not yet available.

The ribbon model is the in-memory handoff between acquisition and save/export. Import/download
modules produce decoded images, `ribbon.rs` builds tiled previews while preserving source pixels and
crop metadata, and `project_io.rs` writes selected images to `src`, `alt_vers`, or an arbitrary
folder. Browser automation no longer spawns its own Python helper: the Selenium/CloakBrowser session
runs inside the app-global AI backend and is driven over framed IPC (`backend_ipc`, method
`browser.command`). `advanced_download.rs` translates each legacy command into one streaming IPC call
(progress frames + a terminal event); if the backend is not running it asks the supervisor
(`ai_backend_supervisor::global_handle`) to start it before issuing commands.

## Files and submodules
- `mod.rs`: public module map for the new-project window.
- `window/`: `NewProjectWindowState` (`poll` / `show_content` / `show_children` /
  `on_window_closed` in `window/mod.rs`), the batch child window and its one close path
  `close_batch_window`, left-panel modes, ribbon preview, crop/manual cut UI, save forms,
  controller polling, and open-project handoff after save; one child file per area (see
  `window/MODULE_README.md`). The ribbon preview's on-screen geometry is decided by two persisted
  preferences (`NewProjectWindow/RibbonUniformWidth`, `NewProjectWindow/RibbonWidthFraction`)
  resolved through the pure helpers `ribbon_scale_base_px` / `ribbon_page_display_size` /
  `clamp_ribbon_width_fraction` (`window/ribbon_view.rs`).
- `intake_decode.rs`: the intake admission: one process-wide memory budget shared by every
  source-image decode (`admit_reserved`, a reservation held across the decode;
  `intake_memory_budget` for the clipboard paste) and the localized refusal
  (`exceeds_memory_message`).
- `open_source.rs`: source picker and workers for folders, saved HTML, archives, and single image
  files; includes byte-signature image detection, natural ordering, filtering, and progress events.
- `project_io.rs`: projects-root catalog scan, target resolution, parallel PNG save pipeline, and
  save result mapping back to `OpenProjectSelection` where applicable.
- `quick_download/`: direct chapter downloader for supported sites — controller/worker, host
  dispatch, one module per site under `sites/`, and the shared HTTP/URL/HTML/base64 primitives.
  Site knowledge is confined to `sites/`. See `quick_download/MODULE_README.md`.
- `advanced_download.rs`: advanced browser bridge over the unified backend's `browser.command` IPC
  (Selenium or CloakBrowser, selected via `set_backend`), backend start-gate, helper version checks,
  backend selection, pattern link collection, cancellable auto link candidate grouping/review,
  responsive candidate-card layout, direct fetch, canvas snapshot, canvas intercept workflows, and
  Cloak-only deep capture that returns byte-classified candidates through the same auto-review path.
- `stitching.rs`: the width-mismatch decision of every stitch entry (`resolve_widths`), vertical
  stitch (plain stack) and split heuristics, heterogeneous-bottom adjacent-page merge,
  cut-like-reference, manual cut apply, the bounded cut planner (`plan_cuts`), the page-fit
  decision (`classify_page_size`, `max_page_height_for_width`) and the oversized-page cut,
  progress events, and synchronous helpers reused by batch execution.
- `waifu2x.rs`: the runtime over `ms_sysprobe::ai_models::waifu2x` (which owns the pinned package,
  probe, install and delete): the launcher's texts for those answers, dynamic shared-library
  loading, cached model/context lifetime, cancellation, worker processing, and synchronous helpers
  reused by batch execution.
- `reline.rs`: worker bridge to the already running Python AI backend's `reline.process`; it
  writes temporary PNG inputs/outputs, converts processed images back into ribbon pages, lists the
  models on a worker (`ai_models::reline`: the installed files, plus the live catalog when it can
  be read), and turns the chosen model into the absolute `params.upscale.model_path`: a model that
  is not on disk is downloaded first through `ms_model_store::jobs` (`resolve_upscale_model`,
  `download_model_job`), shown as the `download_reline_model` stage.
- `reline_code_gate.rs`: the gate in front of `reline.process` for a checkpoint that can run code
  when loaded: hashes it, reads and writes the trust list, asks through a callback.
- `reline_models.rs`: pure, offline classification of catalog model names into gallery categories
  with friendly titles, capability descriptions, and recommendations (curated table plus a
  name-derived heuristic fallback). No UI, no network; consumed by the simplified Reline gallery in
  `window/processing_ui.rs`.
- `ribbon.rs`: `RibbonState`, `RibbonPage`, `RibbonTiles`, `RibbonCrop`, `ImportedImage`, tiled
  preview generation and painting (`build_ribbon_tiles`, `paint_ribbon_tiles`,
  `ribbon_upload_budget` over the `egui-large-image` crate), adjacent page merge, non-destructive
  crop state, and original-page restoration.
- `batch_processing/`: standalone visual graph editor and executor for repeated import/download,
  browser, stitch, waifu2x, and save pipelines. See `batch_processing/MODULE_README.md`.
- `tutorial.rs`: branching onboarding tour (`TutorialId::NewProject`). `window/mod.rs` owns a
  `TutorialController<NpTutorialCtx>` rendered over THIS window's content. Because the pipeline triggers are
  private `&mut self` methods, the tutorial drives them via a command/snapshot context: `on_enter`
  pushes `NpTutorialCommand`s that `show_content()` drains into `apply_tutorial_command` after `sync`, and
  gates read `tutorial_snapshot()` (busy / ribbon-has-pages / waifu-available). The visual branch
  triggers a real test-download → stitch → waifu2x, each step waiting on `!busy`; the explain branch
  only switches the panel mode and highlights sections.

## Contracts and invariants
- GUI code must only poll worker state. Decoding, filesystem traversal, archive extraction,
  downloads, Selenium calls, image processing, screen/clipboard capture work, waifu2x runtime
  loading, and PNG saving stay off the main thread.
- Unsupported or unreadable sources must return user-facing errors plus detailed log messages; do
  not add fake pages or placeholder outputs.
- Imported pages preserve stable natural ordering before ribbon construction: `compare_import_names`
  (all-numeric `X` / `X_Y` stems by number, everything else by `crate::natural_sort::natural_name_cmp`).
- Source images are decoded from real bytes, not from filename labels.
- Source intake has no page limit: source files, folders, saved HTML and archives
  (`open_source.rs`), quick and advanced downloads and Reline outputs decode through the intake
  decoder (`ms_page_ops::page_decode::{open_intake_image, decode_intake_image,
  decode_intake_reader}`) admitted by `intake_decode.rs` `admit_reserved`: ONE process-wide
  budget (rule `ms_memory::decode_budget`), each decode reserving its import peak bytes (native +
  2 x RGBA8) until it finishes, so parallel decodes share it; an image over it is refused with
  `launcher.new_project.open.image_exceeds_memory_error`. The window's clipboard paste uses
  `ms_sysprobe::paste_image::read_image_from_clipboard_within_budget` with
  `intake_memory_budget`; other tabs keep the plain paste.
- Page-sized decodes (stitch reference pages, batch folder / URL inputs) go
  through `ms_page_ops::page_decode` (page limits; an oversized image is refused with
  `ms_project::page_too_large_message`), and the stitch `Hmax` is clamped to
  `MAX_PAGE_SIDE_PX`. Every automatic cut is planned by ONE planner, `stitching.rs` `plan_cuts`,
  whose final pass (`cap_cut_spans`) guarantees that every piece, the last included, is at most
  the requested height (uniform-band rows preferred, else a balanced hard cut). Per segment the
  cut height is `min(Hmax, max_page_height_for_width(width))` (the tallest valid page for the
  width), so a wide ribbon is cut lower instead of refused; only a segment wider than
  `MAX_PAGE_SIDE_PX` is refused (`launcher.new_project.stitch.page_too_wide_error`), and the
  heterogeneous-bottoms mode checks each merged page (`check_stitch_page_size`). The stitch-only
  and manual-cut-preview tapes (one page per segment, height = the sum of its pages) are NOT
  bounded and may exceed the limit in the ribbon, as may imported pages; the gate is the save:
  `project_io.rs` `check_project_page_sizes` refuses a save into a project (`src` / `alt_vers`)
  holding any page the page-size owner rejects, before writing anything, naming the pages
  (`ProjectSaveEvent::RefusedOversizedPages`); a save into a picked folder (plain image export)
  is not gated. So every page saved into a project reopens. Whether an invalid page can be fixed
  by cutting is one decision, `stitching::classify_page_size` (`Cuttable`: width within the side
  limit; `Uncuttable`: wider): the refusal names the cut button for cuttable pages, and that
  button (`StitchRequest::CutOversizedPages`, on the stitch worker) replaces each cuttable ribbon
  page in place by valid pieces; too-wide pages stay refused.
- Page widths are never changed silently. Every stitch path (stitch ribbon, automatic and manual
  cuts, cut like reference, heterogeneous-bottoms merge, batch stitch/split) passes its pages
  through ONE decision, `stitching.rs` `resolve_widths`, driven by the request's
  `WidthMismatchPolicy`: equal widths go through unchanged; different widths under `Refuse` stop
  the run with a typed `WidthMismatch` (off-width pages = those not of the most common width, ties
  to the larger) — the window asks the user (`window/width_mismatch.rs`) and re-runs the same
  entry with the chosen policy, the batch node fails with an error naming the pages; `Scale`
  resamples every page proportionally (never crops) to the most common / widest / narrowest
  width; `Split` cuts the sequence at every width change and each mode processes every
  same-width segment on its own, outputs concatenated in page order; a requested part count is
  for the whole chapter, shared among the segments by height (at least one each,
  `distribute_parts`). Cut like a reference takes `ReferenceWidthPolicy` (refuse or scale, no
  split: one reference height sequence cannot be restarted per segment), so its question offers
  no split. No mode re-implements this choice.
- Stitching never detects overlaps, trims or blends: within a segment the pages are stacked edge
  to edge through the one primitive `concat_vertical`, so a tape is exactly the sum of the page
  heights and every tape row is a source row. Cuts and the reference alignment work on that tape.
- Ribbon pages retain original pixels and crop metadata so crop/restore operations are
  non-destructive.
- Ribbon and crop-editor previews are tiled ONLY through `ribbon.rs` (`paint_ribbon_tiles`, backed
  by `egui-large-image`): 2048-px tiles (a fixed side — changing it moves seams and pixels), split
  where the page is built (worker for imports; GUI thread for crop/merge/crop-editor, pre-existing),
  uploads culled to the clip rect + 128 pt and budgeted to 4 tiles / 24 MiB per frame per surface
  (one budget shared by all ribbon pages). A visible tile still waiting for its texture shows a
  `faint_bg_color` placeholder for a frame or two while scrolling fast; no GPU eviction. A repaint
  is requested only while the budget defers tiles (`UploadReport::wants_repaint`). Cloning
  `RibbonTiles` (original-page snapshot / restore) shares the CPU tiles but not the textures: the
  clone re-uploads lazily on its first paint.
- Browser automation must go through the unified AI backend over `backend_ipc` (method
  `browser.command`); the live browser session lifecycle is owned by the backend's `BrowserService`,
  not by spawning a Python child here. The backend process itself is owned app-globally by
  `ai_backend_supervisor`; `new_project` only requests a start (start-gate) if it is not running.
- Cloak deep capture is a review-mode acquisition path: Rust only starts/stops/status-polls the
  session and must keep decoded results behind the existing auto-review window before adding them to
  the ribbon. Cloak + deep capture is the default backend/mode. The simple-mode "Автоматический
  перехват картинок" section is a thin entry point into this same path: it shares the advanced
  download state (`advanced_page_url`, `advanced_intercept_*`) and reuses the advanced wrappers, but
  first calls `prepare_simple_deep_capture` to force Cloak + `DeepCapture` since it has no
  backend/mode selectors.
- Every waifu2x runtime is made through `Waifu2xSharedRuntime::registered`, so the model manager's
  delete reaches it: `release_for_delete` refuses while a run holds `state` and otherwise drops the
  context and the `Library`.
- Waifu2x must keep the application usable when the shared library is absent; the worker either
  downloads/extracts the real runtime or returns a clear error. Whether a platform has waifu2x at all
  is `ms_platform::PlatformFeature::Waifu2xUpscaler` (Linux and Windows; macOS has no release
  package): elsewhere the probe reports the localized "not on this platform" text, the run button is
  disabled and nothing is downloaded. A run installs a missing package implicitly, by the same
  `ms_sysprobe::ai_models::waifu2x::install` the model manager calls (a retry shows as the
  `download_waifu2x_retry` progress stage, the window close cancels it via `shutdown`), and reads
  the disk first, because the manager can install or delete the package while this window is open.
  A delete cannot reach a library this window holds loaded: on Windows it answers `InUse`.
- The backend downloads no Reline model and lists none: `RelineModelChoice` (name, URL) never
  reaches the wire, and `params.upscale.model_path` is absolute whenever upscaling is on (a typed
  relative or `~` path is refused before the request).
- A Reline checkpoint that can run code when loaded (`ai_models::reline::model_runs_code_on_load`,
  today `.pt`) reaches the backend only through `reline_code_gate::ensure_model_allowed`, which
  `run_reline` calls after the model is resolved (only then is the final file known, whether a
  catalog model, a typed URL or a typed path) and before the first temp file. Trust is the file's
  sha256 in `user_config` (`Reline.trusted_code_models`), never its name. The worker sends
  `RelineEvent::CodeModelQuestion` and blocks on a reply channel; the window shows a cautious
  `ConfirmModal` (`window/jobs.rs`) and answers with `RelineController::answer_code_model`. A cancel
  is `RelineEvent::Declined`, a status and not an error; a dropped controller answers `NoDialog`,
  so a closed window ends the wait. `process_one_image` is the only sender of `reline.process`,
  and a flow without a dialog (`CodeModelAnswer::NoDialog`) gets a typed refusal, never a run and
  never a dialog from its worker. `batch_processing/` has no Reline node today.
- Reline processing depends on an externally running AI backend reached through
  `ms_backend_ipc::shared_client()` (framed IPC). The launcher must not start that backend from `new_project`; it should report connectivity
  or backend errors clearly.

## Editing map
- To change source picking or image import, edit `open_source.rs`.
- To change direct supported-site downloading, edit `quick_download/`: a site's URL/markup handling
  lives in `quick_download/sites/<site>.rs` (a new site also needs one arm in
  `quick_download/plan.rs` and its host in `quick_download/sites/mod.rs` `SUPPORTED_SITE_HOSTS`), threading/progress in `quick_download/controller.rs`.
- To change Selenium/browser download, link collection, or canvas capture, edit
  `advanced_download.rs`.
- To change save/export behavior or project catalog scanning, edit `project_io.rs`.
- To change ribbon page state, tiling, adjacent page merge, crop metadata, or original-page restoration, edit
  `ribbon.rs`.
- To change stitch/split, heterogeneous-bottom merge, cut behavior or what happens to pages of
  different widths, edit `stitching.rs` (`resolve_widths`; cut rows: `plan_cuts`; which invalid
  pages cutting can fix: `classify_page_size`); the question to the user is
  `window/width_mismatch.rs`, the batch node's choice `batch_processing/` (`graph.rs` ids).
- To change waifu2x library loading, cancellation, processing or how a delete releases the library
  (`LIVE_RUNTIMES`, `release_for_delete`), edit `waifu2x.rs`; the pin, probe,
  install and delete are `ms-sysprobe`'s `ai_models/waifu2x.rs`.
- To change Reline backend request shape, temporary file handoff, model-catalog loading, or
  response parsing, edit `reline.rs`.
- To change which file counts as running code, edit `ai_models/reline.rs`; how trust is stored or
  when the question is asked, `reline_code_gate.rs`; the question's text, `window/jobs.rs`.
- The Reline section in `window/processing_ui.rs` has two modes behind a persisted toggle (simplified by
  default, full/expert behind it). To change model categories, descriptions, or recommendations
  shown in the simplified gallery, edit `reline_models.rs`; to change the simplified controls or
  preset-to-pipeline mapping, edit `show_reline_simple` (`window/processing_ui.rs`) and
  `build_reline_simple_options` (`window/options.rs`).
- To change the window's UI flow, controller wiring or the batch child window, edit `window/` (map in its
  `MODULE_README.md`);
  how it is hosted (title, size, collapse, close) is in `crates/ms-launcher/src/app.rs`.
- To change how ribbon pages are scaled or how wide the ribbon container is, edit
  `show_ribbon`/`apply_ribbon_resize` in `window/ribbon_view.rs`. Every page rect derives from one
  `(width_scale, image_size)` pair, so downstream tile painting, manual-cut guides, page-boundary
  markers and the gutter arrows follow any scale change without their own math.
- To change batch graph editing or execution, edit `batch_processing/`. A Reline node added there
  calls the gate with `CodeModelAnswer::NoDialog`: an untrusted `.pt` is its typed refusal.
