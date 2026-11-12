# Module: crates/ms-tab-cleaning/src/tools/ai_editor/engines

## Purpose
The AI engines the «ИИ-редактор области» tool hosts, one module per engine, each implementing
`region_edit_v2::engine::AiEngine`. An engine owns everything model-specific — its parameters and
their persistence, its wire protocol, its worker threads, its own progress bar — and nothing about
the canvas: the rectangle, the painted mask, the pending result and the apply path belong to the
generic host and the frame (`../../region_edit_v2/MODULE_README.md`).

An engine is NOT a `CleaningTool`. It has no selection, no editor window, no canvas hooks and no
entry in `tab.rs`; it reaches the user only through the host's panels.

## Architecture
```
mod.rs::all_engines()      -> one instance of every engine, in catalog order
AiEngine::constraints()    -> the frame's size rules
AiEngine::mask_layers()    -> the frame's mask stack (tint + name key per layer)
AiEngine::draw_progress    -> the pinned top of «Редактор области» (progress bars, model downloads)
AiEngine::draw_parameters  -> the scrolled body (host marks facts in, a marks mode / colour request out)
AiEngine::draw_run_options -> per-run options pinned under «Обработать» (the shared variant count, …)
AiEngine::variant_count    -> how many runs one «Обработать» makes; `start` reads `variant_index` only for a pinned seed
AiEngine::start(request)   -> region + masks in, worker thread out
AiEngine::poll(ctx)        -> Idle / Running / Done(ColorImage) / DoneRaw(RawRegionResult) / Failed(message)
```
Adding an engine is a module plus one line in `all_engines`. The picker's two sections («Без
промпта» / «С промптом») come from `AiEngine::section`, not from the order of that list.

Two catalog shapes are both correct, and the line between them is what the user is choosing:
- ONE MODULE, SEVERAL ENTRIES when the difference changes what the engine IS (its model
  directory, settings file, download): `flux2_klein/` contributes one entry per
  `config::Flux2Variant` (9B, 4B); `reference_edit/` and `mask_inpaint/` one per descriptor.
  Duplicating a module for a second checkpoint is wrong; parameterizing it is the pattern.
- ONE ENTRY, SEVERAL CHOICES INSIDE when the difference only changes how one engine runs: `lama/`
  offers four checkpoints behind two backend methods, `sdxl/` two channel modes behind one method,
  chosen in the engine's own panel — which keeps the sections from being lists of near-identical
  buttons.

An engine's panel body owns its own structure; FLUX.2 klein's is the reference for a big one
(prompt block -> the creative dial -> ONE readiness line -> three SIBLING collapsible sections
«Установка модели» / «Память и скорость» / «Для экспертов» -> the mask note): what is touched per
edit is never behind a fold, what is set once per machine always is, no section nests another,
and the decisions the lines report are pure, unit-tested functions.

## Files and submodules
- `mod.rs`: the catalog, `all_engines()` = `HostSpec::catalog` of `../mod.rs`. Index 0 is the
  engine selected when the tool is created, so FLUX.2 klein 9B stays at the head; then FLUX.2
  klein 4B, the `reference_edit` entries (`FLUX3`, `FIBO2_EDIT`, `QWEN_IMAGE21`), the
  `mask_inpaint` entry `AOT`, `lama`, the `mask_inpaint` entries `ZITS` and `ZITS_PP`, then `sdxl`.
  Each section keeps catalog order, so «Без промпта» reads AOT, Lama, ZITS, ZITS++ (pinned by a
  test), and the picker draws «Без промпта» before «С промптом».
- `run_job.rs`: `EngineRunJob` — the run of an engine that may download an app-managed model before
  its backend call (`mask_inpaint`, `lama`, `sdxl` through its LaMa prefill): worker thread,
  message channel (`ModelDownload` events, then `Finished`) and a cancel flag the job's DROP sets,
  so `AiEngine::cancel` and the engine's drop stop the download. It keeps the latest download
  event, drawn in `draw_progress` through `ms_tab_translation::model_download_status`.
- `flux2_klein/`: the FLUX.2 klein engine (two entries, 9B and 4B; PyTorch or sd.cpp runtime; the
  user paints what the model MAY change, an empty layer regenerates the whole region; prompt
  library, memory steps, catalog download, per-component residency). IPC `inpaint.flux2_klein`
  (streaming, `begin_call`), `.status`, `.unload`, `.component_action`, the four
  `.prompt_cache.*`; the forecast `large_models.profiles`. Own `MODULE_README.md` (plus `engine/`,
  `ui/`), where every FLUX.2 contract lives.
- `reference_edit/`: the engine of the models that take the region as reference #0 — one entry per
  `EngineDescriptor` (`models/`: FLUX.3 klein `flux3_klein`, Fibo 2.0 Edit Turbo `fibo2_edit`,
  Qwen Image 2.1 Turbo `qwen_image21`, all «С промптом»; a new model is a descriptor, never a
  branch). Painted mask = permission to change (`mask_for_run`), up to nine extra session
  references, FLUX.3's catalog block like FLUX.2's. Own `MODULE_README.md`.
- `shared/`: the MODEL-AGNOSTIC building blocks of the large-model engines, re-exported flat
  (streamed progress with its generation guard and `stream_call`, the HF token row, catalog-download
  decisions, the settings-file rules of `region_edit_v2::engine_settings_file`, `mask_for_run`,
  the prompt library and prompt-cache controller, the Stable-Diffusion.cpp runtime pieces).
  Nothing there names a model. Own `MODULE_README.md`.
- `mask_inpaint/`: the descriptor-driven NO-PROMPT engine — one implementation, one entry per
  `MaskInpaintDescriptor` (AOT `aot`, ZITS `zits`, ZITS++ `zits_pp`). The mask is mandatory and
  means REMOVE; the answer is final pixels. Own `MODULE_README.md`.
- `lama/`: the «Lama» engine — ONE entry, FOUR checkpoints behind `inpaint.lama_v2` and
  `inpaint.lama_mpe` (plain request / response: no progress bar, no backend-side cancel); mask
  mandatory, means REMOVE; multiple of 8, no area or aspect limit. Own `MODULE_README.md`.
- `sdxl/`: the «SDXL Inpaint» engine — ONE entry, TWO channel modes (`nine_channel`,
  `four_channel` over a LaMa prefill) behind the streaming `inpaint.sdxl`; mask mandatory, means
  REGENERATE; multiple of 8; the checkpoint is a typed path or repo id (no catalog). Own
  `MODULE_README.md`.

## Contracts and invariants
- **An engine never touches the canvas.** No `CanvasView`, no `ProjectData`, no frame, no
  `egui::Context` outside `poll`; its UI surface is a plain `&mut Ui`, and its answer is final
  pixels (`Done`) or the raw output (`DoneRaw`) of exactly the frame rectangle — merging and the
  post-process are the host's.
- **The size guarantees of `EngineRunRequest` are checked, not trusted.** `start` refuses a region
  or mask buffer that does not match `rect_px` (the user gets the localized "invalid region size"
  line, the log the page index, the rectangle and every buffer length), and re-checks the size
  against `constraints()`: `mask_inpaint/`, `lama/`, `sdxl/` and `reference_edit/` through the
  shared `region_size_refusal` (`region_edit_v2/engine.rs`, which reads `geometry::check_size` and
  answers in the host's `violation_text`); `flux2_klein/` through its own `region_block_reason`,
  whose agreement with `check_size` is pinned by a test.
- **Nothing blocks the GUI thread.** Settings I/O, every IPC call, the native file pickers, the
  prompt translation and the cancel write run on `ms_thread::spawn` workers; `poll` only drains
  channels and is called every frame whether the panel is drawn or not, so a finished run lands
  with the panel closed.
- **`poll` is the only writer of the settings file.** Every engine's saver runs inside `poll`; a
  host that stopped polling would silently discard every path, step, prompt and parameter on exit.
  The arming rule is the ONE `settings_save_due` (`region_edit_v2/engine_settings.rs`), applied by
  the ONE `SettingsSaver` (`region_edit_v2/engine_settings_file.rs`: 700 ms quiet-time debounce,
  atomic writes, retry with backoff, teardown flush through `AiEngine::flush_settings_blocking`).
  A write before the initial load lands would overwrite the user's file with defaults, so `dirty`
  stays pending instead, and at most one writer touches the path.
- **A user edit outranks a settings load that lands after it** (`mask_inpaint/`, `lama/`, `sdxl/`):
  the panel body is drawn earlier in a frame than the engine is polled, so `poll_settings_load`
  applies the file only while `dirty` is clear and drops the loaded document otherwise.
- **The memory forecast of a large-model engine is armed by a SETTLED SIZE change and nothing
  else geometric** (`flux2_klein/`, `reference_edit/`). `set_region` arrives every frame with
  `geometry_settled`; the rectangle is stored unconditionally (the status keeps printing the size
  being dragged), but the round trip is armed only when the SIZE changed AND no frame gesture is in
  flight, held in `region_resize_pending` because the size rarely changes on the release frame
  itself. A pure position change costs nothing (scrolling moves the rectangle through the clamp)
  and a resize drag costs one request, on release. Everything that is not geometry (a parameter,
  the memory steps, a built prompt cache, a finished run, the settings load) arms it directly, and
  events that change the MACHINE (a finished run, a component action, a cap or floor change, a
  reconnect, a download) invalidate the held answer (`invalidate_forecast`); a test pins it.
- **Marks modes differ per engine.** FLUX.2 klein declares
  `MarksSupport::new(SeparateReference).with(OverlayOnRegion)` (a region-sized reference beside a
  clean region, never a transparent layer, which the pipeline would flatten). FLUX.3 klein does the
  same while its reference list leaves a slot and `OVERLAY_ONLY` once nine references are taken
  (`marks_support()` is re-read every frame, so the host switches the mode itself; `run_input`
  still refuses more than nine). Lama and SDXL keep the trait default `OVERLAY_ONLY`.
- **The LaMa catalog is the only cross-engine dependency here, and it is one-directional**:
  `sdxl/` reads its LaMa-v2 VIEW (`lama_v2_model_catalog`) for the 4-channel prefill picker, which
  is why those items are visible to `engines`; `lama/` knows nothing of `sdxl/`, and the view keeps
  the MPE entry off that picker (rules in `lama/MODULE_README.md`). Never duplicate the catalog.
- **Both FLUX.2 klein variants and FLUX.3 klein download through the app's catalog**
  (`ms_sysprobe::ai_models::external_catalog`); the backend's `.download.*` pairs were retired, and
  the backend fetches no file. The HF token is the process-wide `ms_sysprobe::hf_token`; an engine
  only edits it through the shared token row.
- i18n namespaces: FLUX.2 klein `cleaning.tools.flux2_klein.*` (downloads `….download.*`); the
  `reference_edit` host `cleaning.tools.reference_edit.*` (stages `….stage_<id>`), each model
  `cleaning.tools.{flux3_klein,fibo2_edit,qwen_image21}.*`; `shared/` `cleaning.tools.engine_progress.*`,
  `cleaning.tools.hf_download.*`, `cleaning.tools.catalog_download.*`; the catalog block
  `translation.ocr_model.*`; the run / cancel wording shared with the older editors
  `cleaning.mask_editor.*`; the token's own `hf_token.*`.

## Editing map
- To add an engine: a module here plus one line in `mod.rs::all_engines`; the trait is
  `../../region_edit_v2/engine.rs`. A large-model engine composes `shared/` and
  `../large_model_resources/` (`ResourcesController` + the widget) instead of copying FLUX.2
  klein's.
- The progress bar, the HF token row, the catalog-download decisions, the settings-file quarantine
  or save backoff of every large-model engine: `shared/`.
- A reference-edit model: a descriptor in `reference_edit/models/` and a `push` in `mod.rs`; to
  change one (Fibo, Qwen): its file there. FLUX.3 klein's parameters, references, weight formats,
  catalog block or panel: `reference_edit/` (facts `models/flux3.rs`, files per format
  `ms_sysprobe::ai_models::external_catalog::flux3_klein`; its size contract is the `frame` of
  `models/flux3.rs`, pinned against the backend's `validate_region_size` by a test).
- A no-prompt mask-inpaint model: a descriptor in `mask_inpaint/models/` and a `push` in `mod.rs`;
  to change one (range, method, frame): its file there.
- FLUX.2 klein (parameters, prompt block, prompt library, memory steps, download block, paths,
  size contract, sentences): `flux2_klein/MODULE_README.md` says which file owns which. The
  model-agnostic half of the prompt library is `shared/prompt_library*`, its controller
  `shared/prompt_cache*`.
- The LaMa checkpoints, which method one runs, or whether it refines: `lama/catalog.rs` only. A LaMa
  parameter or its range: `lama/engine.rs` (`draw_method_parameters`) and `lama/mod.rs`; what
  travels: `lama/wire.rs` (`lama_run_header`, `effective_refine`).
- An SDXL parameter or its range: `sdxl/engine.rs` (`draw_mode_parameters`) and `sdxl/mod.rs`;
  what travels: `sdxl/wire.rs` (`sdxl_run_header`, `lama_model_for_run`); the persisted document:
  `sdxl/settings.rs`.
- Wire names of every method: `ms_backend_ipc::protocol`.
- What the host does with an engine (the picker, the panels, the frame): `../../region_edit_v2/`
  (`host.rs`, `host_panels.rs`), never here.
