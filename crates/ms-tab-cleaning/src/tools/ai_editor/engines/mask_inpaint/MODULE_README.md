# Module: crates/ms-tab-cleaning/src/tools/ai_editor/engines/mask_inpaint

## Purpose
The descriptor-driven NO-PROMPT inpaint engine of the «ИИ-редактор области» tool: one
implementation (`MaskInpaintEngine`) and one picker entry per `MaskInpaintDescriptor` (`models/`).
Every model here takes the region and ONE mask meaning "remove what is under it", answers FINAL
pixels (the backend composites inside the mask, `answers_raw` is `false`) and sits in «Без
промпта». Descriptors today: AOT (`AOT`, entry `aot`), ZITS (`ZITS`, entry `zits`) and ZITS++
(`ZITS_PP`, entry `zits_pp`).

## Architecture
```
engines/mod.rs::all_engines -> MaskInpaintEngine::new(&AOT / &ZITS / &ZITS_PP)  (one push each)
draw_parameters  -> mask note, model note, settings-file problems, catalog download block (Catalog
                    source only), «<model> parameters» (one WheelSlider per IntParam), unload
                    button, status lines
start(request)   -> re-validate sizes + region_size_refusal(desc.frame) -> EngineRunJob::spawn
worker           -> prepare_model (MainRepoOnRun: ensure, may download; Catalog: stat-only
                    catalog_paths_with -> model_files) -> PNG + L8 mask -> plain_backend_call
                    -> decode_region_answer_png (exact region size)
poll             -> settings load (edit wins), unload answer, SettingsSaver, catalog controller
                    (probe + events), run answer
```
The blob packing, the plain call, the unload call, the strict answer decode and the `CallError`
mapping are the shared `tools::backend_call`; nothing here re-implements them.

## Files and submodules
- `mod.rs`: header, shared imports, `MASK_LABEL_KEY` (the one layer's label key).
- `descriptor.rs`: `MaskInpaintDescriptor` (id, salt stem, log label, title, methods, timeout,
  params, frame, tint, settings path and writer, model source, optional note), `IntParam`,
  `ModelSource` (`MainRepoOnRun`: a main-repo checkpoint ensured on the run's worker; `Catalog`:
  pinned catalog files by backend role, `CatalogFile`) and its `catalog_bundle`.
- `settings.rs`: `MaskInpaintSettings` (the file's flat JSON object), its load through the shared
  `read_settings_file` and its write through `write_settings_json`.
- `wire.rs`: `run_header`, `prepare_model`, `catalog_paths_with`, `run_mask_inpaint`,
  `unload_mask_inpaint`.
- `engine.rs`: `MaskInpaintEngine` and its `AiEngine` impl (with the download controller and the
  switch gate of a catalog descriptor).
- `models/`: `aot.rs` (`AOT`), `zits.rs` (`ZITS`), `zits_pp.rs` (`ZITS_PP`); `test_support.rs` (`cfg(test)`, a two-parameter descriptor for the
  model-agnostic tests); `ALL_DESCRIPTORS` (`cfg(test)`) and the per-descriptor invariants
  (distinct ids and keys, the backend's exact role set per method, catalog files inside their spec).

## Contracts and invariants
- **A new model is a descriptor, never a branch.** Everything model-specific is a descriptor
  field; the engine, the settings, the wire and the panel read nothing else. A model needing
  something no field describes gets a field (or a `ModelSource` variant) used by every path
  alike — and only when a model actually needs it: no speculative variants or parameter kinds.
- **Parameters are integers.** `IntParam { key, label, hint, min, max, default }`; the key is both
  the wire field in `params` and the persisted key, frozen once shipped. The request's `params`
  is EXACTLY the descriptor's keys at their effective values (`normalized_params`).
- **Settings: one file per descriptor** (`settings_path`, e.g. `ms_config::aot_engine_settings_path`),
  a flat object `{ "<key>": u32 }`. A declared key that is absent or not a non-negative integer
  reads as its default; an out-of-range value is clamped (saturated to `u32` first). A foreign key
  is kept verbatim on disk and never sent. Only a document that is not a JSON object is damaged:
  moved aside, or saving blocked when that fails (the shared rules). A test process neither reads
  nor writes the real file (`user_data_suppressed_by_tests`).
- **The user's edit outranks a load that lands after it**; nothing is written before the load
  landed or while the file is blocked; `poll` is the only writer (the shared `SettingsSaver`).
- **The mask is mandatory** (`allows_empty_mask` is `false`), one layer, tinted with the
  descriptor's `mask_tint` (the studio's removal yellow for AOT).
- **Model source.** `MainRepoOnRun`: the checkpoint is ensured on the run's worker
  (ARCHITECTURE §9: main-repo models download on first use), the download is drawn by
  `draw_progress` and stopped when the run is dropped (`cancel`, engine drop). The returned path is
  not sent: such a backend method resolves its own fixed file under the same models root.
  `Catalog` (ARCHITECTURE §9: a pinned catalog model is never downloaded implicitly): the files
  download ONLY from the panel's block (the shared `OcrModelDownloadController` +
  `draw_ocr_model_download`, drawn above the parameters; `None` in a test build, where a real
  controller could adopt the developer's files). A run probes them stat-only on its worker and,
  while any spec of the bundle is not installed, refuses with `model_not_downloaded_error` naming
  the exact caption the block offers (`download_label_for_statuses`). A job on the OWN bundle
  closes the engine picker (`catalog_switch_block_reason`). The bundle is the distinct specs of
  `files`, in order; the controller re-probes itself on a model-store revision move, and nothing
  else here derives from the files.
- **Wire** (the backend's): header `{image_len, mask_len, params}` plus, for a `Catalog` source
  only, `model_files` (`HEADER_MODEL_FILES`: role -> absolute UTF-8 path; the roles are exactly
  the backend service's `MODEL_ROLES`, which refuses a missing or extra one), blob `image_png ++ mask_png`
  (L8 mask of the host's bytes), result PNG in the response blob, exactly the region size. For AOT
  the header is byte-equal to the legacy tool's literal (pinned by a test). A shape change is a
  `PROTOCOL_VERSION` change.
- **No backend-side cancel.** The plain call exposes no request id; `cancel` detaches the answer.
- Texts live under `cleaning.tools.mask_inpaint.*`; sentences that name the model take `{model}`
  (the descriptor's `title`). The run / cancel wording stays under `cleaning.mask_editor.*`.

## Editing map
- To add a model: a file in `models/` with its descriptor static, a `ms_config` settings path, its
  title key, `ALL_DESCRIPTORS`, and one `push` in `../mod.rs` (`all_engines`, picker order).
- To change what one model is (range, default, timeout, frame, method): its file in `models/`.
- To change how parameters are stored or sent: `settings.rs` (`value`, `normalized_params`,
  `persisted`), and `wire.rs` (`run_header`).
- To change which files a catalog model sends, or their roles: its `CatalogFile` table in
  `models/` (and the pinned role set in `models/mod.rs` tests, which mirrors the backend).
- To add a way of getting weights: a `ModelSource` variant with its arm in `wire.rs::prepare_model`
  (and whatever panel block it needs in `engine.rs`).
- To change the panel: `engine.rs` (`draw_parameters`, `draw_params`).
