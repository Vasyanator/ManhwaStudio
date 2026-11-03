# Module: crates/ms-tab-cleaning/src/tools/ai_editor/engines

## Purpose
The AI engines the «ИИ-редактор области» tool hosts, one module per engine, each implementing
`region_edit_v2::engine::AiEngine`. An engine owns everything model-specific — its parameters and their
persistence, its wire protocol, its worker threads, its own progress bar — and nothing about the
canvas: the rectangle, the painted mask, the pending result and the apply path belong to the
generic host and the frame (`../../region_edit_v2/MODULE_README.md`).

An engine is NOT a `CleaningTool`. It has no selection, no editor window, no canvas hooks and no
entry in `tab.rs`; it reaches the user only through the host's panels.

## Architecture
```
mod.rs::all_engines()      -> one instance of every engine, in picker order
AiEngine::constraints()    -> the frame's size rules
AiEngine::mask_layers()    -> the frame's mask stack (tint + name key per layer)
AiEngine::draw_progress    -> the pinned top of «Редактор области» (FLUX.2 / SDXL bar; mask_inpaint / LaMa / SDXL model download)
AiEngine::draw_parameters  -> the scrolled body of «Редактор области» (host marks facts in, a marks mode / colour request out: FLUX.2 klein 4B's object-removal LoRA)
AiEngine::draw_run_options -> per-run options pinned under «Обработать» (the shared variant count, FLUX.2 klein's attention option)
AiEngine::variant_count    -> how many runs one «Обработать» makes (LaMa: the default one); `start` reads `variant_index` only for a pinned seed
AiEngine::start(request)   -> region + masks in, worker thread out
AiEngine::poll(ctx)        -> Idle / Running / Done(ColorImage) / Failed(message)
```
Adding an engine is a module plus one line in `all_engines`. The picker's two sections come from
`AiEngine::section`, not from the order of that list.

ONE MODULE MAY CONTRIBUTE SEVERAL ENTRIES when the difference between them is a parameter and not
an implementation. `flux2_klein/` contributes one per `config::Flux2Variant` — FLUX.2 klein 9B and
FLUX.2 klein 4B — and the variant keys the engine id, the picker caption, the settings FILE, the
model directory and the catalog bundle the app downloads for it (both variants come from the Rust
model catalog). Duplicating the module
for a second checkpoint is the wrong answer; parameterizing it is the pattern.

THE OPPOSITE SHAPE IS ALSO CORRECT, and `lama/` and `sdxl/` are it: ONE picker entry offering four
checkpoints behind TWO backend methods (`lama/`), and ONE picker entry offering two channel modes
behind ONE backend method (`sdxl/`), chosen inside the engine's own panel. The line between the two
shapes is what the user is choosing. A FLUX.2 klein variant changes what the engine IS — its model
directory, its settings file, its download — so it is a picker entry. A LaMa checkpoint or an SDXL
channel mode changes only how one engine runs, so it is a parameter, and folding them into one entry
each is what keeps the sections from being lists of near-identical buttons.

An engine's panel body owns its own structure, and FLUX.2 klein's is the reference for a big one:
prompt block (field, the one cache line, the «Перевод» / «Библиотека промптов» toggles) → the one
creative dial → the ONE readiness line with its «Установить» / «Обновить» buttons → three SIBLING
collapsible sections («Установка модели», «Память и скорость», «Для экспертов») → the mask note.
The rule the layout follows: what is touched per edit is never behind a fold, what is set once per
machine always is, and no section wraps or nests another. The decisions the lines report are pure
functions with unit tests, not conditionals inside the drawing code.

## Files and submodules
- `mod.rs`: the catalog — `all_engines()`, the `HostSpec::catalog` of `../mod.rs`. It also decides ONE
  thing beyond the list: the engine at index 0 is the one selected when the tool is created, which
  is why FLUX.2 klein 9B stays at the head and the `reference_edit` entries (`FLUX3`, `FIBO2_EDIT`,
  `QWEN_IMAGE21`), the `mask_inpaint` entry `AOT`, `lama`, the `mask_inpaint` entries `ZITS` and
  `ZITS_PP`, then `sdxl` are appended after the FLUX.2 entries. Each section keeps catalog order, so
  «Без промпта» reads AOT, Lama, ZITS, ZITS++ (pinned by a test); the picker draws «Без промпта» before «С промптом», so those appear first regardless.
- `run_job.rs`: `EngineRunJob` — the run in flight of an engine whose run may download an
  app-managed model before its backend call (`mask_inpaint`, `lama`, `sdxl` through its LaMa prefill): worker
  thread, message channel (`ModelDownload` events, then `Finished`) and a cancel flag the job's
  DROP sets, so `AiEngine::cancel` and the engine's own drop stop the download. It keeps the
  latest download event (`download()`), which `mask_inpaint` / `lama` / `sdxl` draw in `draw_progress` through
  `ms_tab_translation::model_download_status` (the one owner of that text and bar).
- `flux2_klein/`: the FLUX.2 klein engine — a DIRECTORY, because it outgrew one file, and the
  source of TWO picker entries (9B and 4B, one per `config::Flux2Variant`); its own
  `MODULE_README.md` is the map of the split and is where to look before editing it (IPC methods
  `inpaint.flux2_klein` streaming,
  `.status`, `.unload`, `.component_action` streaming, the four
  `.prompt_cache.*` methods; the model download is the app's catalog, not a backend method). The user paints the
  area the model is ALLOWED to change, writes a prompt and gets that area regenerated; everything
  outside the painted mask must survive untouched, which is why the engine declares exactly ONE
  mask layer and puts its bytes on the wire verbatim. Leaving that layer EMPTY is the other
  working mode — the whole region is regenerated — and it is derived, not chosen; see the
  contracts below. Size contract:
  multiple of 16, shortest side >= 128 px, area <= 1 MP, aspect not steeper than 8:1, declared
  through `constraints()` AND re-checked against the actual region size on the run path. The prompt
  field is doubled: an optional user-language field with a «Перевести ↑» button on its row, plus a
  Google/Yandex/DeepL picker, which together fill in the ENGLISH field that is the only one sent, reusing the translation tab's own
  `translate_texts_via_translator` on a worker thread. That English field is never empty:
  `FLUX2_DEFAULT_PROMPT` is substituted both for a new settings file and for one whose prompt is
  missing or blank, because an empty prompt blocks the run gate. Under it sit the preset NAME
  field with «Кэшировать» / «Переименовать», then ONE compact line about the PROMPT CACHE: whether
  the prompt is served (`.status.prompt_cached`, three-state, shown only while that answer still
  describes the field; or a preset of the typed text in the listing) and the encoder of the entry
  in use; which fact takes that line is the pure shared `prompt_cache_line`, and an unknown state
  draws NOTHING. The cached prompts form ONE LIBRARY PER MODEL (protocol 23, backend-side, named
  presets; any encoder variant of the model may serve an entry): a run uses an entry
  automatically when the typed text matches it exactly, choosing by the request's encoder source,
  then precision, the other source as a fallback — the BACKEND's selection, rendered and never
  re-derived here. «Кэшировать» runs the streaming `.prompt_cache.build` on the SAME progress bar
  as a generation and is closed when the new entry would never be used (the current encoder's
  own entry exists — a different name then offers «Переименовать» — or a strictly more precise
  one of the same source). The «Библиотека промптов» toggle (session state) unfolds the shared
  preset picker (`../shared/prompt_library_ui.rs`, a `SearchableComboBox`: row «Нет» = the last
  uncached text, persisted as `uncached_prompt`; choosing a preset writes its TEXT into the
  field) and «Экспорт» / «Импорт», which carry one entry through a `.msprompt` file with the
  same non-blocking picker the model paths use. `.status` and `.prompt_cache.list` are
  re-armed through the same one-shot flags as the memory forecast, so editing the prompt cannot
  turn a keystroke into a request. GENERATION WITHOUT A LOCAL TEXT ENCODER is supported — see the
  contracts below. Model paths (Qwen3 text encoder folder, transformer file or diffusers folder,
  VAE) are entered by hand or through a non-blocking native picker and persist to the VARIANT's own
  settings file (`config::flux2_klein_settings_path`; 9B keeps `flux2_klein_settings.json`
  unchanged, 4B gets `flux2_klein_4b_settings.json`). WHERE THE MODEL LIVES IN MEMORY is two
  persisted STEPS, «Видеопамять» (`vram_step`: auto / max / phase / half / min) and «Оперативная
  память» (`ram_step`: auto / keep / run / min), whose semantics are the backend's
  (`runtime/large_models/tiers.py`); the backend's large-model manager plans the pipeline AND the
  text encoder under them (the encoder may compute on the GPU under max / phase), keeps or frees
  the encoder by the RAM step, and learns a FLOOR after a memory failure instead of rewriting the
  user's steps. A settings file from the placement era migrates once (`legacy_memory_steps`, which
  owns the placement table; an untouched default file goes to «Авто» / «Авто»). What reaches memory is
  LESS than what sits on disk: the encoder is loaded as a `Qwen3Model` truncated to the decoder
  layers the pipeline actually reads, which on the shipped 4B encoder leaves about a fifth of its
  tensors unread, so `status.components[*].size_bytes` (disk) and the memory forecast (RAM)
  deliberately disagree for this one component. `text_encoder_fp8` stays off because quantizing
  costs embedding quality and is the user's decision alone. Whether a negative prompt exists is
  decided by the CHECKPOINT, not assumed: the backend reads `is_distilled` from `model_index.json`
  and reports `guidance_supported` in `.status` (absent means supported). Both shipped klein
  checkpoints are distilled, so guidance is inert there, the negative prompt is never encoded, and
  the UI greys the control out (4 steps, guidance 1.0). The RAM/VRAM forecast is
  COMPUTED BY THE BACKEND (`large_models.profiles`: one row per step of each axis, the selected
  plan, the encoder's own plan, the learned floor, the probed limits), asked through the
  latest-wins `ms_local_ai::large_models::ProfilesQuery` and drawn by the shared
  `../large_model_resources/` widget; this side only formats it. `.status` and the forecast both
  carry the normalized `params`: the
  backend answers about the paths in the REQUEST, falling back to those of its last successful
  generation when they are absent, so a query without them reports "nothing is configured" for the
  paths the user has just entered. The single progress bar is shared by every run of the engine and
  is claimed by GENERATION, so a cancelled run cannot move or clear the bar of the run that
  replaced it; cancelling also stops the backend through `CallHandle::cancel` instead of only
  dropping the answer.

- `reference_edit/`: the engine of the models that take the region as a reference — a DIRECTORY
  with FLUX.2 klein's three layers (`ui/` draws, `decisions.rs` decides, `engine/` owns the state)
  and ONE picker entry per `EngineDescriptor` (`models/`; a new model is a descriptor, no branch in
  the engine). The descriptors are FLUX.3 klein (`FLUX3`, entry `flux3_klein`), Fibo 2.0 Edit Turbo
  (`FIBO2_EDIT`, `fibo2_edit`) and Qwen Image 2.1 Turbo (`QWEN_IMAGE21`, `qwen_image21`), all «С
  промптом». What follows describes FLUX.3; `reference_edit/MODULE_README.md` is the map and says
  where the other two differ. IPC methods
  `inpaint.flux3_klein` (streaming, cancelled MID-RUN through `CallHandle::cancel`), `.status`,
  `.unload`, plus the forecast `large_models.profiles` with `model: "flux3_klein"`. FLUX.3 has no mask input: the REGION is
  reference #0 and the output is the region's size; the painted mask is permission to change
  (the backend composites inside it) and an empty one is the whole-region mode (`mask_for_run`).
  Up to nine extra reference images (session state) follow as #1 and up, the marks reference is
  one more of them. Size contract: multiple of 16, shortest side >= 128 px, area <= 4 MP, aspect
  not steeper than 4:1 — declared through `constraints()` and re-checked on the run path through
  the shared `region_size_refusal` (validity is `region_edit_v2::geometry::check_size`). The DiT
  format (BF16 / FP8 / NVFP4 / GGUF Q8_0..Q4_K_M, default FP8) and the text-encoder format (BF16
  / GGUF Q8_0 / Q4_K_M; `ms_config::{Flux3DitFormat, Flux3EncoderFormat}`) are parameters of the
  one entry; the model comes from a manual package folder or the app's model catalog
  (`flux3_klein_package_specs`, into `config::flux3_klein_dir`), the same controller pattern as
  FLUX.2 klein below.

- `shared/`: the MODEL-AGNOSTIC building blocks of the large-model engines (FLUX.2 klein and
  FLUX.3 klein), re-exported flat: the streamed progress bar with its generation guard,
  rate window, frame parser and `stream_call`; the Hugging Face token field (`HfTokenControl`)
  and its row (`draw_hf_token_row`, `gated_button`); the catalog-download decisions
  (`catalog_gated_repos_missing`, `catalog_bundle_missing`, `catalog_job_running`,
  `catalog_switch_block_reason`); the settings-file rules re-exported from `region_edit_v2::engine_settings_file`
  (`read_settings_file` quarantines a damaged file, `SettingsSaver` debounces, retries with
  backoff and flushes at teardown); `mask_for_run` (re-exported from `region_edit_v2::engine`); the Stable-Diffusion.cpp runtime pieces
  (`SdCppRunOptions`, `SdCppRunJob`, the runtime switch, readiness line, options and unload
  widgets). Nothing there names a model. Own `MODULE_README.md`.
- `mask_inpaint/`: the descriptor-driven NO-PROMPT engine — ONE implementation and one picker entry
  per `MaskInpaintDescriptor` (`models/`; a new model is a descriptor, never a branch). Today: AOT
  (`AOT`, entry `aot`; `inpaint.aot` / `.unload`, plain request/response, main-repo checkpoint
  ensured — and downloaded on first use — on the run's worker), ZITS (`ZITS`, entry `zits`;
  `inpaint.zits`) and ZITS++ (`ZITS_PP`, entry `zits_pp`; `inpaint.zits_pp`), whose pinned catalog
  files download only from the block in their panel (a run with missing files is refused naming its
  button; a job on the own bundle closes the picker) and travel by role in `model_files`. The mask is mandatory and means
  REMOVE; the answer is final pixels (the backend composites inside the mask). Parameters are
  descriptor-declared integers persisted in one file per descriptor. Size contract per descriptor
  (all three: multiple of 8, shortest side >= 8 px, no area or aspect limit). Its own `MODULE_README.md`
  is the map.
- `lama/`: the «Lama» engine — a DIRECTORY for the same reason `flux2_klein/` is one, and the source
  of exactly ONE picker entry offering FOUR checkpoints. Its own `MODULE_README.md` is the map. The
  user paints what must be REMOVED and gets the background restored under it; there is no prompt and
  no creative dial, so it sits in the «Без промпта» section. IPC methods `inpaint.lama_v2` /
  `.unload` and `inpaint.lama_mpe` / `.unload`, both plain request/response (no streaming, therefore
  no progress bar and no backend-side cancel). Size contract: multiple of 8, shortest side >= 8 px,
  no area and no aspect limit. Its three engine-specific contracts are in the section below: the
  mandatory mask, the per-entry method dispatch and the refine rule.

- `sdxl/`: the «SDXL Inpaint» engine — a DIRECTORY for the same reason, and the source of exactly
  ONE picker entry offering TWO channel modes. Its own `MODULE_README.md` is the map. The user
  paints what must be REGENERATED, writes a positive and a negative prompt and gets that area
  redrawn, so it sits in the «С промптом» section beside FLUX.2 klein. IPC methods `inpaint.sdxl`
  (STREAMING — one `progress` frame per diffusion step, carrying `step` / `total` and an optional
  latent preview PNG in the frame blob) and `inpaint.sdxl.unload`. Size contract: multiple of 8
  (the SDXL VAE's downscale factor), shortest side >= 8 px, no area and no aspect limit. The two
  modes are
  `nine_channel` (a dedicated 9-channel inpainting UNet, full denoise, no prefill) and
  `four_channel` (an ordinary SDXL checkpoint over a LaMa prefill, moderate denoise); each owns a
  COMPLETE parameter set, both are persisted, and only the 4-channel one puts `lama_model` on the
  wire. There is no model catalog and no presence scan: the checkpoint is a path or a Hugging Face
  repo id the user types, which is why the run gate closes on an empty one. Its engine-specific
  contracts are in the section below: the mandatory mask, the per-mode parameter sets and the
  progress generation.

## Contracts and invariants
- **An engine never touches the canvas.** No `CanvasView`, no `ProjectData`, no frame, and no
  `egui::Context` outside `poll`. Its whole UI surface is a plain `&mut Ui`, and its answer is a
  `ColorImage` of exactly the frame rectangle — merging it is the host's job.
- **The size guarantees of `EngineRunRequest` are checked, not trusted.** `start` refuses a region
  or a mask buffer that does not match `rect_px`: the user gets the localized "invalid region size"
  line and the log gets the page index, the rectangle and every buffer length.
- **Nothing blocks the GUI thread.** Settings I/O, every IPC call, the native file pickers, the
  prompt translation and even the one-frame cancel write run on `ms_thread::spawn` workers; `poll`
  only drains channels. `poll` is called every frame whether the parameter panel is drawn or not,
  so a finished run lands with the panel closed.
- **`poll` is also the only writer of the settings file, and losing it loses data silently.**
  Every engine's saver runs inside `poll`; a host that stops polling keeps the tool working and
  quietly discards every model path, memory step, prompt and parameter on exit. The arming rule
  is the pure `settings_save_due(dirty, settings_loaded, save_in_flight)`, ONE copy for every
  engine in `../../region_edit_v2/engine_settings.rs`, applied by the ONE saver every engine
  uses (`SettingsSaver`, `../../region_edit_v2/engine_settings_file.rs`: a 700 ms quiet-time
  debounce, atomic writes, retry with backoff, the teardown flush through
  `AiEngine::flush_settings_blocking`): a write before the initial load lands would overwrite
  the user's file with the in-memory defaults, so `dirty` is kept pending instead of dropped,
  and at most one writer touches the path at a time.
- **A user edit outranks a settings load that lands after it** (`mask_inpaint/`, `lama/`, `sdxl/`). The host draws an
  engine's panel body earlier in a frame than it polls that engine, so a value changed before the
  load landed would be replaced silently; `poll_settings_load` therefore applies the file only while
  `dirty` is clear, and drops the whole loaded document otherwise.
- **The run path re-checks the size against `constraints()`, it does not trust the host.** The frame
  snaps and validates a rectangle against the same constraints, but the rectangle and the region an
  engine is handed can disagree, so `AiEngine::start` refuses a violating size instead of encoding
  it onto the wire. `mask_inpaint/`, `lama/` and `sdxl/` do it through the shared `region_size_refusal` in
  `../../region_edit_v2/engine.rs`, which reads `region_edit_v2::geometry::check_size` — the one
  authority on what a valid size is — and answers in the host's own violation wording
  (`violation_text`); `flux2_klein/` does it through its own
  `region_block_reason`, whose message set is engine-specific and whose agreement with `check_size`
  is pinned by a unit test.
- **The memory forecast is armed by a SETTLED SIZE change and by nothing else geometric.**
  `set_region` is pushed every frame and carries `geometry_settled`; the rectangle is stored
  unconditionally, so the status line keeps printing the size the user is dragging, but the
  forecast round trip is armed only when the region's SIZE changed AND no frame gesture is in
  flight. A pure position change costs nothing — scrolling moves the rectangle through the frame's
  keep-in-view clamp — and a resize drag costs exactly one request, on release, rather than one per
  rendered frame. The size change is held in `region_resize_pending` because the rectangle usually
  does not change on the release frame itself. Everything that is NOT the geometry (a parameter,
  the memory steps, a built prompt cache, a finished run, the settings load) still arms the
  forecast directly, and a test pins that. Events that change the MACHINE rather than the
  question (a finished run, a component action, a cap or floor change, a backend reconnect, a
  download) INVALIDATE the held answer (`Flux2KleinEngine::invalidate_forecast`).
- FLUX.2 klein's `whole_region` is a WORKING MODE that is DERIVED FROM THE PAINTED MASK and is not a
  setting: there is no switch, no persisted field and no `MemoryPresetValues` entry for it, and
  `mask_for_run` (`region_edit_v2/engine.rs`, re-exported through `shared`) is the ONLY place the decision is made — it returns the wire buffer and the flag
  together, so the two can never disagree. An empty layer means "edit the whole region" and yields a
  SOLID mask (every byte `255`) with `whole_region = true`, because the backend refuses that flag
  unless the mask really is uniform; anything painted means "edit only what is under it" and travels
  verbatim with `whole_region = false`. The threshold is "any byte above zero": one painted pixel is
  already a mask, so a stray dot can never become permission to regenerate everything. The host's
  painted layer is never overwritten — the solid buffer is built BESIDE it — and `allows_empty_mask()`
  is therefore unconditionally `true`, which is what stops the frame demanding a non-empty mask. It
  is the HOST that tells the user an empty mask is legal (`RegionEditHost::draw_empty_mask_hint`), not
  this engine. `whole_region` also travels as `false` on every path that only ASKS the backend
  something (`.status`, the forecast, the prompt-cache calls): no mask exists there, which is why
  `to_params` takes the flag instead of reading it. Backend-side `mask_dilate_px` is ignored when
  nothing is painted; the slider is not faded for that (the engine cannot see the host's mask
  stack, so the state is unknowable while the panel is drawn) and its hover text names the condition
  instead. `mask_feather_px` keeps working either way and softens the join between the region and the
  page.
- **Marks modes differ per engine.** FLUX.2 klein (both variants) declares
  `MarksSupport::new(SeparateReference).with(OverlayOnRegion)`: the marks preferably travel as a
  region-sized reference beside a clean region (diffusers' `image_reference`), and never as a
  transparent layer, which the pipeline would flatten to RGB. Lama and SDXL keep the trait default
  `OVERLAY_ONLY` — neither pipeline has a reference input — so their run requests never carry
  separate marks. See `flux2_klein/MODULE_README.md`.
- **FLUX.3 klein's marks mode follows its reference list.** It declares
  `MarksSupport::new(SeparateReference).with(OverlayOnRegion)` while the user's extra references
  leave a slot (the marks reference is one more extra reference, nine at most), and
  `OVERLAY_ONLY` once the list is full — `marks_support()` is re-read every frame, so the host
  switches the mode itself. `run_input` still refuses a request whose references would exceed
  nine. See `reference_edit/MODULE_README.md`.
- **Lama's mask is MANDATORY and means the OPPOSITE of FLUX.2 klein's.** `allows_empty_mask()` is
  unconditionally `false`: the mask says WHAT TO REMOVE, so an empty one describes no work at all,
  and the host disables «Обработать» rather than sending a request whose only possible answer is the
  region it was given. Nothing in the panel can change that answer, so the host's per-frame re-read
  simply keeps agreeing with it, and `draw_empty_mask_hint` draws nothing. The single layer carries
  the inpaint yellow the mask-inpaint editor uses (`../../base.rs`), because the engines share one
  frame and one brush and the colour is what tells the user which meaning is in force.
- **A Lama catalog entry carries its METHOD and its refine support as constants; nothing re-derives
  them.** `inpaint.lama_v2` and `inpaint.lama_mpe` are different architectures — different
  generator, different forward arity, different weight layout, different model directory — so the
  backend keeps both methods and `LamaModelSpec::method` dispatches. The user still sees one run
  button and one unload button; which method they reach is the selected entry's business. The
  parameter panel follows the same field: a v2 entry draws refine plus `n_iters` / `max_scales` /
  `px_budget`, the MPE entry draws `inpaint_size`, and neither shows a parameter its method ignores.
  Both methods are the backend's contract and travel under `PROTOCOL_VERSION`: changing either
  request shape is a protocol change, not an engine-local one.
- **`refine: true` can only ever reach the wire for an entry that declares `supports_refine`.** The
  backend refuses its refine pass on a TorchScript `.pt` outright and LaMa-MPE has no refine pass at
  all, so a leftover checkbox would turn into a failed run. The flag is decided in exactly one
  place, `effective_refine(spec, settings)`, which the header builder itself calls — no call site can
  bypass it — and the UI closes the control with a tooltip that says why instead of leaving it
  merely grey. It is a CONSTANT of the catalog entry, never re-guessed from the file extension: a
  second copy of that rule at a call site is a copy that drifts.
- **The Lama model catalog is the only cross-engine dependency in this subtree, and it is
  one-directional.** `sdxl/` reads its LaMa-v2 VIEW (`lama_v2_model_catalog`) for the 4-channel
  prefill picker, which is why those items are `pub(in crate::tabs::cleaning::tools::ai_editor::engines)`
  rather than private to `lama/`. Nothing outside `engines` sees them, and `lama/` knows nothing
  about `sdxl/`. That view exists so the MPE entry can never be offered there: the SDXL request
  sends a checkpoint FILE NAME the backend resolves inside `Torch/LaMa/models`, a directory the MPE
  checkpoint is not in, and `ensure_lama_model_for_external` refuses any name outside the v2 subset
  for the same reason. Duplicating the catalog on the SDXL side is the wrong answer — a second copy
  is a copy that drifts.
- **SDXL's mask is MANDATORY too, and means REGENERATE.** `allows_empty_mask()` is unconditionally
  `false`: SDXL inpainting has no whole-region mode the way FLUX.2 klein does, so an empty mask
  describes no work at all. The single layer carries the same inpaint yellow `lama/` uses, because
  the meaning is the inpainting hole in both and the colour is what tells the user which meaning is
  in force.
- **An SDXL channel mode owns a COMPLETE parameter set, and both are persisted.** Switching mode
  switches the whole set; it never merges the two, and the mode that is not selected keeps its
  prompts, its weights path and its denoise. That is why the persisted document holds both sets
  plus the selected mode, in ONE file — a file per mode could not record which mode to restore.
  `lama_model` is read only by `four_channel` and reaches the wire only there
  (`lama_model_for_run`): the 9-channel pipeline has no prefill step and would not know the field.
- **SDXL's progress bar is claimed by GENERATION.** `inpaint.sdxl` streams a frame per diffusion
  step, and a cancelled run is DETACHED — `call_streaming` never hands out the request id
  `Client::cancel` would need, so the backend finishes the pass. Every publication into the shared
  progress is therefore stamped with the generation that
  claimed the bar, so an abandoned worker can neither move nor clear the bar of the run that
  replaced it. The engine has no other cancellation, and the run cannot be stopped backend-side.
- **The SDXL settings are NOT clamped on load, unlike Lama's.** Persisted values travel to the wire
  verbatim and two of the fields are free-form text (a weights path and two prompts); a clamp on
  load would silently rewrite a value a user put in the file by hand. The panel's own ranges bound
  everything entered through the UI, which is the only path that matters in practice.
- A settings file written by an older build carries keys that map to no field any more:
  `whole_region` (the mode is derived from the mask), `max_sequence_length` (PINNED to
  `FLUX2_MAX_SEQ` = 512 rather than a setting — 512 is the maximum, so every value a user could
  pick is a reduction, and the length is part of every library entry's key, so lowering it
  orphans the whole saved `.msprompt` library at once) and `brush_radius` (the brush belongs to
  the host's `MaskBrush`). `Flux2KleinSettings` does NOT use `deny_unknown_fields`, so serde drops
  them and the document loads with every other setting intact; no migration exists for any of them
  and none may be added. A test pins that such a document loads identically to the same document
  without the keys.
- FLUX.2 klein RUNS WITHOUT A LOCAL TEXT ENCODER when the prompt is already cached: the denoise and
  the VAE decode never read the encoder, so a cached prompt is enough. The run gate
  (`flux2_run_block_reason`) therefore waives the `text_encoder_path` requirement on
  `prompt_cached == Some(true)` and ONLY on that — `None` is "not known". The transformer, the
  VAE, the tokenizer and the scheduler are never waived, and the backend keeps the final say
  (`_first_unavailable_reason`); this gate exists to explain a refusal before the click, never to
  duplicate the decision. `.status.text_encoder_available` and
  `.prompt_cache.list.text_encoder_available` are three-state `Option<bool>` (absent = "not
  known", never `false`; an empty path and a path that does not exist are the same `false`). The
  UI consequences: the one line under the prompt taking an amber warning unless the prompt is
  served, in which case the affirmative wins, and «Кэшировать» closed with its own tooltip (it
  must encode); the picker, «Экспорт» and «Импорт» keep working.
- FLUX.2 klein's request blob is `region.png ++ mask.png` with the mask an L8 PNG of EXACTLY the
  region size; the response header's `image_len` is validated with STRICT equality against the blob
  length and the decoded PNG must be exactly the region size. The response also carries
  `oom_recovered`, `degraded` / `degrade_reason` with the effective steps, and an `applied`
  object of which ONLY `vae_tiling` is read (tolerantly: the five-flag v13 object and the
  one-flag v14 one both work) and written back, so a decode that had to be retried tiled starts
  tiled next time. The user's steps are never rewritten by a run; a degraded run names the steps
  it actually ran as in the engine's status line.
- The retired placement fields (`placement`, `low_cpu_mem_usage`, `vae_slicing`,
  `unload_transformer_before_vae`, `unload_text_encoder_after_encode`) are read exactly once, by
  `legacy_memory_steps`, for a document that has neither step field; the migrated document is
  written back without them. A damaged settings file is moved aside, never overwritten
  (`load_flux2_settings_from`).
- The size gate is SPLIT and must stay split: the frame validates a rectangle against
  `constraints()`, the run path re-validates the actual region against `region_block_reason`, and
  `flux2_run_block_reason` answers only for the model paths, their CONTENTS and the prompt. A test
  pins that `constraints()` and `region_block_reason` accept exactly the same regions.
- **Whether the model is installed is ONE answer, `flux2_model_readiness`**, derived from the
  cached `.status` presence catalog together with `effective_paths` and the source mode. It is
  three-state and the three states are not interchangeable: `Unknown` (no answer has landed yet)
  must NEVER block a run — an unanswerable status is not evidence of a missing model, and blocking
  on it leaves «Обработать» dead on a slow backend; `Missing` is the only blocking verdict and
  carries the SET of missing components, so one refusal names them all instead of sending the user
  round the loop once per file; `Ready` passes. An empty required path is decided locally without
  the backend, everything else waits for the catalog. This function exists because the emptiness
  check alone CANNOT see a fresh download-mode installation: `effective_paths` derives its three
  paths under `config::flux2_klein_dir()`, so they are never empty; without the catalog the user
  gets the backend's untranslated «Путь transformer_path не найден» instead of a local, actionable
  refusal.
  The refusal text differs by mode because the fix does — a download is a button, a wrong manual
  path is a field. The catalog is an answer ABOUT THREE PATHS, so it counts only while it still
  describes the ones in the settings: `flux2_status_for_paths` drops an answer fetched for others,
  which turns the verdict back into `Unknown` rather than leaving a refusal standing over a path
  the user has just corrected, and a path change re-asks (`Flux2KleinEngine::note_settings_changed`
  — a typed path arms the query, not only the folder picker). This is the same guard
  `prompt_cache_state_for` applies to the prompt half of that answer, and every consumer reaches the
  catalog through `Flux2KleinEngine::status_for_current_paths`. The SAME verdict is what the panel's
  always-visible readiness line reports (`flux2_readiness_line`) and what decides the INITIAL open
  state of «Установка модели», so the refusal under «Обработать» and the line above the section can
  never disagree. «Установка модели» starts folded and opens ITSELF once, on the first `Missing`
  that lands (`flux2_install_seed`) — never from a `default_open`, which on the first drawn frame
  would only ever see the `Unknown` that precedes the first `.status` answer, and would therefore
  open the section on every launch. A fold the user has already moved by hand retires that seeding:
  a section closed while the verdict was still `Unknown` must not be reopened by the answer that
  arrives afterwards. `Missing` is the
  only state that offers «Установить», which opens that section; `Unknown` is neutral and offers
  nothing, because nothing is known to be wrong. The `Ready` line carries the memory forecast and
  turns amber on `fits: false` — the spelled-out warning lives inside «Память и скорость», which is
  folded by default.
- The engine's own `run_status` line carries only what NO OTHER SURFACE says: finished, recovered
  from an out-of-memory failure, failed, cancelled. "The run has started" is deliberately absent —
  the progress bar directly above it, the host's panel status line and the frame chrome all report
  a running job already. A starting run CLEARS the slot instead, so the previous run's outcome
  cannot linger over a new one.
- FLUX.2 klein reports PER-COMPONENT RESIDENCY and lets the user act on it, in the SAME list
  that reports which parts are on disk — one row per component carrying presence, size, residency
  and the offered buttons together (`flux2_component_rows`), because two adjacent blocks named the
  same five parts twice. A row the residency answer does not cover (the tokenizer and the scheduler
  always; every row while the block is busy or unreported) keeps its presence half and claims no
  state. `.status`
  answers a `components` block — for the text encoder, the transformer and the VAE — carrying
  `residency` (`not_loaded` / `ram` / `gpu` / `offloaded` / `mixed`; five states because
  accelerate's offload leaves the parameters on `meta` with the bytes in a host map, and a load
  can leave a component genuinely split) and `actions`, the list of what may be done to it right
  now. **`actions` is the AUTHORITY and is never re-derived on this side**: the rule depends on
  the accelerate hooks, the pipeline-wide model cache key and the memory guard, so duplicating it
  in Rust would put the matrix in two languages and drift on the first edit. The three-state rule
  the optional `.status` fields already carry applies to the whole block: an ABSENT `components`
  is NOT KNOWN and never "not loaded", with `components_busy` saying the service could not take
  the lock a generation holds for its whole run; while it is busy the block reports that instead
  of stale rows and draws no buttons. A residency literal this build does not know leaves the row
  stateless and shows the literal on hover, and an unknown action is dropped from that row rather
  than guessed at. The transformer and the VAE load and unload TOGETHER — one cache key describes
  a whole pipeline — and their button hovers say so. Acting on a component is the streaming
  `.component_action`, which claims the SAME progress bar as a generation and a
  `.prompt_cache.build`; all three are therefore mutually exclusive, and every "wait for the
  current operation" gate reads `flux2_pipeline_busy` across the three rather than one receiver.
  The pinned wire contract is `dev-docs/flux2_component_residency.md`.
- **The model source is a MODE, and the two modes never mix.** `source_mode` (`manual` /
  `download`) is a persisted field beside the paths, switched by two toggle buttons at the TOP
  of «Установка модели», and exactly one body is drawn under it: the three manual path rows,
  or the download block. It DEFAULTS TO MANUAL and a settings file without the field loads as
  manual — such a file carries hand-entered paths, and loading it as `download` would hide a
  working configuration behind an empty download block and read as an update that broke the
  install.
  - **`Flux2KleinSettings::effective_paths` is THE answer to "which three paths does a run
    use"**, and every consumer goes through it — the wire `params`, the run gate, the
    prompt-cache gates, the read-only paths the download body shows. Two places computing it
    is how the two modes drift apart.
  - **In download mode the three paths are DERIVED** under `config::flux2_klein_dir(variant)`
    from the encoder source and the persisted weight formats (`transformer_format` /
    `text_encoder_format`, `ms_config::Flux2WeightFormat`) through
    `external_catalog::flux2_klein_weights_path`, and **the manual fields are never read and
    never written**. A finished download therefore writes nothing into the settings: the manual
    fields hold a configuration the user switches back to. Derivation is what configures the
    engine, continuously rather than once at the end of a download. See
    `flux2_klein/MODULE_README.md`.
  - **Two axes per package: the encoder SOURCE and the weight FORMAT.** The source
    (`ms_config::Flux2EncoderSource`: `Stock` / `Uncensored`) is persisted as the historic
    `uncensored_text_encoder` bool and read through `encoder_source`; only 9B offers
    `Uncensored` (the gated `ponpoke` encoder, whose formats lack `Q5_K_M`), so the
    «Расцензуренный энкодер» toggle is drawn only there and the flag is inert for 4B
    (`normalized()` sends it off). A switch maps the stored encoder format with
    `closest_offered` and says so in one line. Each component is bf16 (a folder or a single
    file) or a GGUF quant (`transformer_gguf/`, `text_encoder_gguf/`,
    `text_encoder_uncensored_gguf/` under the package root).
  - **The 9B bf16 transformer has two on-disk layouts** (`Flux2TransformerLayout`): `Primary`,
    the BFL single file at the package root and the only one ever downloaded, and
    `LegacyDiffusers`, the diffusers `transformer/` folder the backend's former download wrote —
    ADOPT-ONLY, used when the worker probe (`flux2_klein_transformer_layout`, runtime
    `installed_formats.transformer_layout`) finds it installed or adoptable, so an existing
    install is used rather than refetched. 4B has only `Primary` (its diffusers folder).
  - The derived components sit under the VARIANT's own root (`FLUX.2-klein-9B/` or
    `FLUX.2-klein-4B/`), beside the catalog's `tokenizer/` and `scheduler/`; the backend
    discovers those next to the supplied paths and, for a GGUF component, in the installed
    klein packages (`modules/ai_backend/inpaint/MODULE_README.md`).
- **Both FLUX.2 klein variants download through the app's model catalog**
  (`ms_sysprobe::ai_models::external_catalog`, `flux2_klein_package_specs`); the backend's
  `.download.*` pair was retired at protocol 22 and the backend fetches no FLUX.2 file. FLUX.3
  klein follows the same pattern (`flux3_klein_package_specs`, its `.download.*` pair retired
  at protocol 24; `reference_edit/MODULE_README.md`). What this side owns:
  - **The engine holds an `OcrModelDownloadController`** (`ms_tab_translation::ocr_model_download`)
    and polls it from `AiEngine::poll`: it probes the bundle of the SELECTED variant, source and
    formats (`flux2_catalog_bundle`), runs the download / verify job and automatically adopts
    unmarked files already on disk (the former backend download included). The panel draws the
    bundle through the shared `draw_ocr_model_download`
    (`ms_tab_translation::panels::ocr_model_download`), which shows the catalog progress and,
    for a gated source, one Hugging Face access line per repository, checked in Rust
    (`ms_sysprobe::ai_models::hf_access`) before any transfer. The end of a job re-probes the
    installed formats and re-asks `.status`, the forecast and the prompt-cache listing.
  - **The token is NOT this engine's.** It is the process-wide `ms_sysprobe::hf_token` global,
    kept in the OS secret store and seeded at startup; this panel only edits it through the
    shared token row (`shared/`, `HfTokenControl`), drawn while a gated spec of the bundle is
    not installed (the shared `catalog_gated_repos_missing`: 9B's BFL repository and the uncensored
    encoder; 4B's repositories are open). It is never a `Flux2KleinSettings` field, never
    reaches a settings JSON or the backend, and never appears in a log line.
  - **The catalog download does not claim the engine's progress bar**: it has its own
    progress in its block, and `flux2_pipeline_busy` spans the three backend operations (a
    generation, a prompt-cache build, a component action). A catalog job on the engine's own
    bundle blocks the engine picker (the shared `catalog_switch_block_reason`).
  - **Only ONE variant is resident at a time.** The backend keeps one pipeline and one text
    encoder, keyed by the component paths, so selecting the other engine unloads the previous
    model. This side orchestrates nothing and only says so, in one line at the top of
    «Установка модели» (`variant_residency_hint`).
- The `reference_edit` host's shared texts live under `cleaning.tools.reference_edit.*` (stage
  names `cleaning.tools.reference_edit.stage_<id>`), each model's own under
  `cleaning.tools.{flux3_klein,fibo2_edit,qwen_image21}.*`; the catalog block's own texts are
  `translation.ocr_model.*` and `cleaning.tools.catalog_download.*`.
- Every `t!` key of FLUX.2 klein lives under `cleaning.tools.flux2_klein.*` (its own download
  sentences under `cleaning.tools.flux2_klein.download.*`); the texts of `shared/` live under
  `cleaning.tools.engine_progress.*` (the bar, speed, ETA), `cleaning.tools.hf_download.*` (the
  token row) and `cleaning.tools.catalog_download.*` (the engine-picker block of a catalog job);
  the run/cancel wording shared with the
  older editors stays under `cleaning.mask_editor.*`. The `hf_token` module has its own `hf_token.*` namespace,
  because the token is not a cleaning-tool concept.

## Editing map
- To add an engine: a module here plus one line in `mod.rs::all_engines`; the trait it must satisfy
  is `../../region_edit_v2/engine.rs`. A large-model engine composes `shared/` (progress, HF
  token row, catalog-download decisions, settings file, mask rule) and `../large_model_resources/` (`ResourcesController` +
  the widget) instead of copying FLUX.2 klein's.
- To change the progress bar, the HF token row, the catalog-download decisions, the settings-file
  quarantine or save backoff for every large-model engine at once: `shared/`.
- To change which paths a run uses, or to add a third source mode:
  `Flux2KleinSettings::effective_paths` and `Flux2SourceMode` — never a second computation at a
  call site.
- To add a model of that kind: a descriptor in `reference_edit/models/` and a `push` in `mod.rs`.
- To add a no-prompt mask-inpaint model (region + removal mask, final pixels): a descriptor in
  `mask_inpaint/models/` and a `push` in `mod.rs`; to change one (range, method, frame): its file
  there.
- To change what one reference-edit model is (Fibo, Qwen): its file in `reference_edit/models/`.
- To change FLUX.3 klein's parameters, references, weight formats, catalog block or panel:
  `reference_edit/` (its facts: `models/flux3.rs`), whose `MODULE_README.md` says which file owns which (which files a format
  needs and where they lie: `ms_sysprobe::ai_models::external_catalog::flux3_klein`); its size contract is
  the `frame` of `reference_edit/models/flux3.rs` (pinned against the backend's `validate_region_size` by a
  test).
- To change FLUX.2 klein's parameters, prompt block, prompt-cache library, memory steps or
  model-download block: `flux2_klein/`, whose `MODULE_README.md` says which
  file owns which of them. The wire names of its methods live in `backend_ipc::protocol`. The
  model-agnostic half of the prompt library (listing shapes, exact-text preset match, «Нет»
  stash, the preset picker) is `shared/prompt_library*`, and its controller (gates, cache line,
  jobs, the cache row and library fold) is `shared/prompt_cache*`, ready for another engine's
  library.
- To change what one of FLUX.2 klein's lines SAYS, edit its pure function and its test, never the
  drawing code (`flux2_klein/decisions.rs`): `flux2_readiness_line` (the readiness line),
  `shared/prompt_cache.rs` `prompt_cache_line` (the one line under the prompt, every engine's), `flux2_component_rows` / `flux2_component_row_tooltip` (a row of the
  merged component list), `large_model_resources::forecast_line` (the forecast, printed by two
  surfaces).
- To move a control between FLUX.2 klein's sections: `Flux2PanelCtx::draw` (`flux2_klein/ui/mod.rs`)
  is the whole order, and
  the five bodies under it are `draw_prompt`, `draw_strength`, `draw_readiness`,
  `draw_install_section`, `draw_memory_section` and `draw_advanced_section`.
- To change where the Hugging Face token is stored or to add a SECOND UI surface for it:
  `ms_sysprobe::hf_token`, never here — this engine only edits the global through the shared token
  row; the catalog download controller reads it for the gated repositories.
- To change where the downloaded model lands, which files a variant / source / format needs or
  which 9B transformer layout is used: `ms_sysprobe::ai_models::external_catalog::flux2_klein`
  (`flux2_klein_package_specs`, `flux2_klein_weights_path`, `flux2_klein_transformer_layout`) over
  `config::flux2_klein_dir` / `Flux2Variant::dir_name`, together with the backend's
  `KLEIN_PACKAGE_DIR_NAMES` (`modules/ai_backend/inpaint/flux2_klein/components.py`, drift-guarded
  by a Rust test).
- To change its size contract: `Flux2KleinEngine::frame_constraints` AND `region_block_reason`
  together — the test that compares them will fail otherwise.
- To change which LaMa checkpoints are offered, which backend method one runs, or whether it can
  refine: `lama/catalog.rs` and nothing else — `sdxl/` reads the same table through
  `lama_v2_model_catalog`.
- To change a LaMa parameter, its range or where it is drawn: `lama/engine.rs`
  (`draw_method_parameters`) plus the range constants in `lama/mod.rs`; to change what travels on
  the wire: `lama/wire.rs` (`lama_run_header`), which is also where `effective_refine` lives.
- To change an SDXL parameter, its range or where it is drawn: `sdxl/engine.rs`
  (`draw_mode_parameters`) plus the range constants in `sdxl/mod.rs`; to change what travels on the
  wire: `sdxl/wire.rs` (`sdxl_run_header`), which is also where `lama_model_for_run` lives. To
  change what is persisted, or the on-disk document: `sdxl/settings.rs`.
- To change what the host does with an engine (the picker, the panels, the frame):
  `../../region_edit_v2/` (`host.rs`, `host_panels.rs`), never here.
