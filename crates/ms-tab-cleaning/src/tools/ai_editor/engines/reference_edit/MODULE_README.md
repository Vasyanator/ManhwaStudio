# Module: crates/ms-tab-cleaning/src/tools/ai_editor/engines/reference_edit

## Purpose
The reference-edit engine of the «ИИ-редактор области» tool: ONE implementation of
`region_edit_v2::engine::AiEngine` for every model that edits a region given as an image reference,
one picker entry («С промптом») per `EngineDescriptor` in `models/`: FLUX.3 klein (`FLUX3`, id
`flux3_klein`), Fibo 2.0 Edit Turbo (`FIBO2_EDIT`, `fibo2_edit`) and Qwen Image 2.1 Turbo
(`QWEN_IMAGE21`, `qwen_image21`). The module owns the persisted
parameters, the DiT and text-encoder weight formats, the session's extra reference images, the
wire contracts, the catalog bundle a selection needs (downloaded by the app's model catalog), the
forecast question, the worker threads and its progress bar — and nothing of the host: the frame,
the painted mask stack and the pending result are the host's. `ReferenceEditEngine` is the only
`pub` item; the descriptors reach the catalog (`../mod.rs`). Where this document says FLUX.3 it
describes that descriptor's values; the mechanism is the engine's.

## Architecture
FLUX.2 klein's layout: `mod.rs` is the root and holds no logic (header, `mod x; use x::*;`
wiring, shared constants); every child starts with `use super::*;`, so any file names any item
without a `super::sibling::` path. Three layers, one-way:

```
ui/            draws            -- reads decisions.rs and the engine's accessors, raises intents
decisions.rs   decides          -- pure, no Ui, no channel, no disk
engine/        owns the state   -- builds the panel context, folds the intents, runs workers
```

Every layer reads a model only through `&'static EngineDescriptor` (`descriptor.rs`): the engine
holds it, and every settings method, wire function and decision that depends on the model takes it
as an argument. The engine compares `FormatChoice` (wire id + quant token) and never a model's
vocabulary enum: outside `models/` no product code names a config format enum or a model's
catalog function. A capability the model lacks (`None` /
`false`) is neither drawn, polled nor sent: `sdcpp: None` forces PyTorch (`runtime()`, no switch,
`AiRequirement::Torch`, no selection-time switch), `prompt_library: None` asks no `.prompt_cache.*`
and waives nothing, a fixed `StepPolicy` (`min == max`) draws no slider and sends no `steps`,
`max_extra_references: 0` draws no «Референсы», `expert` all `false` draws no «Для экспертов»,
`encoder_images: None` draws and sends no «через энкодер» switch.

One edit:

```
host frame + painted mask (+ marks reference) + session references
  -> AiEngine::start -> run_input (sizes, reference count, mask_for_run)
  -> settings.normalized(desc).to_params(desc, whole_region)   (the ONLY wire params)
  -> run_ref_edit (worker, streaming, generation-guarded bar, stage ids)
  -> parse_flux3_run_answer (strict image_len, exact size, echoed seed)
  -> AiEngine::poll -> EnginePoll::DoneRaw(raw region, mask, whole_region)
  -> host: ms_region_postprocess with AiEngine::postprocess_settings (re-read every frame)
```

How the model edits a region (backend `inpaint/flux3_klein/region.py`): FLUX.3 has no mask
input, so the REGION is reference #0 and the output is the region's size; the painted mask is
permission to change: the backend only validates it and answers the RAW region (protocol 17), and
the HOST composites it inside the mask (feather + colour match, `ms_region_postprocess`, the
engine's persisted «Постобработка» settings), so everything outside stays byte-identical and a
settings change re-derives a pending result without a new run; an EMPTY mask is the
whole-region mode (`mask_for_run`), colour-matched against the region's edge band instead of a
ring. User references
follow as #1.., the marks reference is appended last.

The download (plan D4, D7, protocol 24): the package is pinned in the app's catalog
(`ms_sysprobe::ai_models::external_catalog::flux3_klein`: base + the root DiT config for a bf16 /
GGUF DiT + DiT(format) + encoder(format); the repository id is the catalog's
`FLUX3_KLEIN_BFL_REPO`,
`DirLayout::Shared` under `config::flux3_klein_dir`). In download mode the engine's
`OcrModelDownloadController` probes the selection's bundle (`ref_edit_catalog_bundle`), runs the
download / verify job (access preflight of the gated BFL repository, resumable) and adopts an
existing tree by hash; the panel draws it through `draw_ocr_model_download`. The backend
downloads nothing. Every request carries every format CANDIDATE (`dit_formats`, the GGUF
`text_encoder_formats`, absolute paths under the root), so `.status` answers per-format
presence and no installed-formats probe exists.

Two runtimes behind one switch (`settings.runtime`, `ms_config::ImageEditRuntime`, default
PyTorch, absent in older files = PyTorch): the PyTorch backend (everything above) and
Stable-Diffusion.cpp, a separate worker process driven through the shared
`../shared/sdcpp_run.rs`. On sd.cpp the engine asks the backend nothing: `sdcpp_files.rs` maps
the selection onto the catalog files under the same package root (`flux3_klein_sdcpp_paths`;
a stored fp8r / nvfp4 runs as its closest sd.cpp format, `ref_edit_closest_offered`) and a worker
validates them (`ms_sdcpp::validate_model_files`); the run sends init = region, mask =
`mask_for_run`, strength 1, cfg 1, references = [region, user refs…, marks?] each downscaled to
«Ограничить референсы» in Rust, and answers the same `DoneRaw`. The catalog bundle follows the
runtime (`flux3_klein_package_specs_for`).

Fibo 2.0 Edit Turbo and Qwen Image 2.1 Turbo run on PyTorch only, with none of the optional
capabilities (no sd.cpp, no prompt library, no expert switch) and a fixed step count (4 and 8), so
the wire is the eleven shared keys plus the «через энкодер» switches (Fibo `region_to_encoder`
only, Qwen both; on by default, as trained). Their answers keep FLUX.3's shape, with
`applied.encoder_mode = "vl"` (or `"text"` when no image went to the encoder) and
`applied.fp8_compute = null`; `.status` answers `prompt_cached:
false`, which waives nothing. Both differ from FLUX.3 in three ways. Every DiT candidate carries a
path, bf16 too; a GGUF encoder candidate also carries `vision_path` (the mmproj: the encoder reads
an image, so the GGUF switches stay open); and the prompt means something else: for Fibo the
backend greys the masked pixels out before both encoders, so the prompt states the final state of
that area, while Qwen has no mask input, so its backend draws a red ring around the mask's bounding
box on the region and the prompt calls it «the red rectangle»; the mask limits the host's composite,
which the ring lies outside of. Its answer carries `ring_box`, the only ring geometry this crate
knows, and `ring_sample_mask` sets that box in the run's `sample_mask`, so a ring the model left in
place stays out of the global fit and the local target. It remains among the local match's current
samples, inside the sample mask, as an outlier of a robust mode (pinned in the engine's tests). Every
other run has `sample_mask: None`.
Fibo takes no extra reference (the marks go onto the region); Qwen takes
nine, like FLUX.3. Their licences are non-commercial: each descriptor has a `LicenceNote`, drawn
always visible at the head of the install section, and no acceptance step exists.

The model-agnostic parts are not here: `../shared/` (progress + `stream_call`, the token row and
its worker, the catalog-download decisions, the settings-file quarantine and save backoff,
`mask_for_run`) and `../../large_model_resources/` (`ResourcesController` + the two-axis widget
with the DiT format rows and «Энкодер на CPU», and `draw_encoder_formats` for the text
encoder's format rows; D16 option a), and the prompt library — `../shared/prompt_cache.rs`
(controller, gates, cache line, jobs) and `prompt_cache_ui.rs` (cache row, line, library fold),
the FLUX.2 klein UX unchanged. The forecast answer carries the encoder's plan
(`profiles.encoder`, null exactly when the run does not count the encoder) and its format rows
(`encoder_formats`, ids = `Flux3EncoderFormat::wire()`); the widget sums the two handles into the
readiness line's figure and draws the encoder line as its breakdown — nothing FLUX.3-specific.

The prompt library (protocol 24, the protocol-23 shapes of FLUX.2 klein): one library
`flux3_klein` (`ms_config::FLUX3_PROMPT_LIBRARY_ID`) for every encoder format, named presets
keyed by their exact text, entries ranked by `flux3_prompt_cache_precision_order`. Every call
carries `prompt_library` and `prompt_cache_precision_order` in its params; the four
`.prompt_cache.*` calls send `{params, name? | file? path? | path?}` (FLUX.2's header). The
cache serves TEXT encoder mode only (`text_mode_in_effect`): while a «через энкодер» switch sends
an image to the encoder the encoding depends on the pixels, so «Кэшировать» is closed with that
reason and the images-in-the-encoder line replaces the cache line.
`.status` answers `prompt_cached` / `prompt_cache_entry` about the prompt that travelled; served
in TEXT mode, it WAIVES the text encoder in `ref_edit_model_readiness` (the run gate and the
readiness line; the encoder weights may be absent) — the backend then never acquires the
encoder, and its forecast (`profiles.encoder`) leaves the encoder out unless it is resident.

## Files and submodules
- `mod.rs`: root — wiring and the two call timeouts. Feather and colour-match ranges are
  `ms_region_postprocess`'s.
- `descriptor.rs`: `EngineDescriptor` (identity, settings file and its writer, package dir, methods,
  `frame`, `StepPolicy`, reference limit, default prompt, mask tint, formats, catalog seams,
  `extra_params`, capabilities, `EngineTexts`), `FormatChoice`, the capability types.
- `models/`: the descriptors. `flux3.rs` is `FLUX3` (frame limits mirrored from the backend's
  `wire.py`, nine extra references, steps 1..64 default 16, mask tint, repository, default prompt)
  and the only product file naming the FLUX.3 vocabulary and catalog; a test proves its tables equal
  `Flux3DitFormat::all` / `offered_on`. `fibo2.rs` is `FIBO2_EDIT`, `qwen_image21.rs` is
  `QWEN_IMAGE21`: frame, methods, catalog seams and texts, frame limits mirrored from each backend
  `wire.py`. `edit_formats.rs` holds what those two share: the tables over
  `ms_config::{EditDitFormat, EditEncoderFormat}`, the default selection (GGUF `Q4_K_M` for both
  parts) and the format captions. `test_edit_models.rs` (`cfg(test)`) walks both through one table:
  fixed names, frames, wire keys, bundles, texts in en and ru, the licence line and the `.status`
  life with a live backend. `test_minimal.rs` (`cfg(test)`) is a descriptor with every optional
  capability off and the tests of those paths.
- `settings.rs`: `RefEditSettings` (+ `RefEditSourceMode`, `RefEditFp8Compute`; the formats are
  `FormatChoice`s via `dit_format()` / `encoder_format()`), `defaults_for(desc)` and
  `settings_from_json(value, desc)` (the document overlaid on them, so an absent key reads as the
  model's own default; `Default` is `defaults_for(&FLUX3)`, what `#[serde(default)]` needs),
  `normalized()` (both «через энкодер» switches off while `encoder_images_allowed()` is false),
  the legacy `vl_refs` migration in `settings_from_json`, `text_mode_in_effect()` (whether the
  wire sends no image to the encoder), `runtime()` / `run_dit_format()` / `ref_edit_closest_offered()` (the
  runtime and the DiT format it loads), the persisted `sdcpp: SdCppRunOptions` (never sent), `effective_root()` (THE package root of both modes), `to_params()`
  (the shared keys, `steps` of a range, the library's two keys, the descriptor's `extra_params`:
  the «через энкодер» switches of a model that has them: for FLUX.3 exactly the backend's 19 `FIELDS`), `package_path()`, the flattened `postprocess: PostprocessSettings`
  and the «Нет» stash `uncached_prompt` (both persisted, never sent), the settings-file
  load/save.
- `sdcpp_files.rs`: the sd.cpp `ModelFiles` of the selection (`ref_edit_sdcpp_model_files`, pure;
  `resolve_flux3_sdcpp_files`, worker: header validation), the key an answer counts for
  (`ref_edit_sdcpp_files_key`) and the state the panel and the gate read (`RefEditSdcppFilesState`).
- `references.rs`: `RefEditReferences` (session list, capacity, marks-reference room) and
  `read_reference_file` (worker: decode any image, re-encode through the tab's PNG codec).
- `status.rs`: `RefEditStatus` (per-format rows keyed by wire id: `formats` for the DiT,
  `text_encoder_formats` for `bf16` and the GGUF encoders; an encoder reads its own row,
  never the selection-bound `text_encoder_present`; the cache half `prompt_cached` /
  `prompt_cache_entry` with the prompt it was asked about), `ref_edit_status_for_root` (stale
  guard), `ref_edit_model_readiness` (`Unknown` never blocks; `NoRoot` / `RootNotAbsolute` /
  `Missing` do; a cached prompt in TEXT mode waives the encoder).
- `wire.rs`: `ref_edit_run_request`, `run_ref_edit` (answer + the run's mask and mode,
  `RefEditRunOutcome`), `parse_flux3_run_answer` (`RefEditRunAnswer`),
  `fetch_flux3_status` (records the prompt asked about), `unload_ref_edit`, and the prompt
  library's `PromptLibraryCaps::methods` + `ref_edit_prompt_cache_header`.
- `decisions.rs`: readiness line (with `BundleMissing`), run gate, seed field
  (`parse_seed_input`: blank = random), stage names (`ref_edit_stage_label`), the finished-run line
  (names the seed), the catalog bundle (`ref_edit_catalog_bundle`), the format names, hints and
  picker rows (name, catalog size, ✓ from the guarded `.status`), the prompt library's gate
  context (`ref_edit_cache_context`: source `stock`, the encoder format in download mode, the FLUX.3
  ranking, the images-in-the-encoder block) and encoder caption (`ref_edit_encoder_caption`).
- `engine/`: `ReferenceEditEngine` and its long operations. Own `MODULE_README.md`.
- `ui/`: the panel. Own `MODULE_README.md`.
- `test_support.rs`: `cfg(test)` fixtures and the list of every key the code spells.

## Contracts and invariants
- `variant_count` is a setting, never on the wire. `RefEditSettings::for_variant` (`normalized()` plus the moved seed) is what a run sends: a pinned seed moves inside `u64` on PyTorch, inside `REF_EDIT_SDCPP_SEED_MAX` on sd.cpp.
- **The GUI thread never blocks**: settings IO, reference reads, every IPC call and the file
  dialogs run on workers; `poll` only drains channels and runs every frame.
- **The size rule has one owner**: the descriptor's `frame` declares it, `check_size` decides it,
  `region_size_refusal` re-checks it on the run path; it equals the backend's
  `validate_region_size` (16 grid, side >= 128, area <= 4 MP, aspect <= 4:1), pinned by a test.
- **`normalized(desc).to_params(desc, ..)` is the only wire value.** An unknown key is refused by the
  backend by name, so the key set is pinned by a test; `fp8_compute` travels as chosen only for
  fp8r; `encoder_on_cpu` (default on, also for an old file) travels in the run, the status and the
  forecast. The «Постобработка» settings never travel (the backend refuses their keys).
- **Every format candidate travels, in both modes** (D7): `dit_formats` is the full DiT order
  (`Flux3DitFormat::all`), natives without a path, GGUF ids with `package_path(root, catalog
  relative path)`; `text_encoder_formats` the GGUF encoders. The ids and the paths are Rust's;
  the backend treats GGUF ids as opaque. Without an ABSOLUTE root (`has_usable_root`: manual,
  nothing picked, or a relative / half-typed folder) no `.status`, forecast or run is asked —
  the paths would not be absolute and the backend would refuse the whole call; the verdict is
  `NoRoot` / `RootNotAbsolute`, decided locally.
- **Which images the text encoder sees** (protocol 28): «Пускать редактируемую область через
  энкодер» (`region_to_encoder`) and «Пускать остальные референсы через энкодер»
  (`references_to_encoder`, user references and the marks reference; only for a model with extra
  references), drawn under the prompt on PyTorch. Defaults per descriptor (`EncoderImageCaps`:
  FLUX.3 off, Fibo / Qwen on); an absent key reads that default; FLUX.3's retired `"vl_refs":
  true` reads as both on unless a new key says otherwise, and `vl_refs` is never written again.
  One owner of whether an image may go to the encoder, `encoder_images_allowed()`: false for a
  GGUF encoder without a vision file (FLUX.3), where `normalized()` sends both off, the stored
  choices are kept, and the panel closes both with the reason on hover and under them; Fibo / Qwen
  GGUF encoders carry their mmproj and keep them open.
- **Post-processing is the host's**: every run answers `EnginePoll::DoneRaw` with the raw
  region, the mask the run sent and `whole_region` (`sample_mask: None`: FLUX.3 has no separate
  latent mask), and `postprocess_settings()` is `Some(settings.postprocess.normalized())` for
  the engine's whole life. The four persisted keys (`mask_feather_px`, `color_match`,
  `color_match_local_pct`, `color_match_scale_px`) are flattened, so an older file keeps its
  values and the saved key set is unchanged (pinned by a test).
- **A cached prompt waives the encoder only with `Some(true)` in TEXT mode**: the `.status`
  cache half counts only for the root AND the prompt it was asked about (`prompt_cache_state`);
  `None` waives nothing, an image in the encoder never. The DiT and the AE are never waived.
  `.status` is re-asked when the prompt or `text_mode_in_effect` changes (`note_settings_changed`).
- **One pipeline**: a prompt-cache operation is part of `pipeline_busy` (it streams on the run's
  bar and reads the encoder): it blocks a run (`prompt_cache_busy_error`), the `.status`, forecast
  and listing questions wait for it, and every library control is closed during a run.
- **The seed is the user's or random**: blank field = `null` (the backend draws one and echoes
  it, shown in the run line and offered as «Повторить этот сид»); an invalid text blocks the run
  and is never persisted.
- **References are session state**, at most nine together with the marks reference; with nine
  user references `marks_support()` offers only «На редактируемую картинку».
- **One progress bar, claimed by generation** (the run): a cancel retires the generation and
  cancels the request — sticky, also before the request id exists — and the backend stops at its
  next stage or denoise step. The cancelled worker is waited for (`abandoned`): no run starts
  until it ended (`cancel_pending_error`).
- **The forecast asks about the run's exact references**: the region, each user reference, and
  the region-sized marks reference when the host says one would travel
  (`RunOptionsCtx::marks_reference`, learned in `draw_run_options`; `start` corrects it).
- **A success reply is parsed strictly**: every v15-required field (`seed`, `steps`, `width`,
  `height`, `text_tokens`, `applied.*`, the step ids, `degraded`, `degrade_reason`) is checked;
  a malformed one is `malformed_answer_error` naming the field, never a run with an unknown seed.
- **The catalog download writes nothing into the settings**: the download-mode root is derived
  (`config::flux3_klein_dir`, which the catalog's `Shared` dirs mirror, pinned by a catalog
  test). It never claims the run's progress bar (it is not part of `pipeline_busy`); a running
  catalog job on this bundle closes the engine picker (`catalog_switch_block_reason`), and any
  job's end re-asks
  `.status`, the forecast and the library listing. A change of the selection re-probes the
  bundle and re-asks `.status` (and the listing when the encoder or the mode moved). The controller is `None` in a test build (its adoption would hash the
  developer's real files). The token is the process-wide `ms_sysprobe::hf_token`, edited by the
  shared row while a gated spec of the bundle is not installed; never persisted or logged here.
- **sd.cpp asks the backend nothing and hides, never fakes, what it lacks**: the prompt library,
  the VL encoder mode, the AE dtype, the fp8 path, the memory widget and `.unload` are PyTorch's;
  `runtime` and `sdcpp` are persisted but never travel (the backend refuses unknown keys). The
  run gate on sd.cpp needs the shared runtime readiness and VALIDATED files (a wrong encoder
  pairing would abort sd.cpp mid-run), and a seed ≤ `i64::MAX`.
- **A damaged settings file is never overwritten** (shared rules); a JSON array is no document.
- **One document shape, per-model defaults**: keys a capability turns off stay in the file and are
  never read or sent; FLUX.3's bytes are pinned by `the_default_document_bytes_are_pinned` and
  `the_params_bytes_are_pinned_for_each_selection`.
- **Panel salts derive from the stem** (`EngineDescriptor::salt`): byte-equal to the former
  literals for FLUX.3, pinned by `the_id_salts_are_pinned`; `salt_stem` stays a `&'static str`
  because the shared «Постобработка» section keeps it as an id.

## Editing map
- A new model: a file in `models/` with its `EngineDescriptor` static, one line in `models/mod.rs`,
  one `push` in `../mod.rs::all_engines`; a capability it lacks is `None` / `false`, a text that
  names it goes through `EngineTexts`, a licence the user must see through `LicenceNote`. Its own
  `params` keys: `extra_params`. Keep the answer's envelope: the parser requires
  `applied.fp8_compute` and `applied.ae_dtype` of every model.
- A persisted parameter: `settings.rs`, then the `ui/` file that draws it. Feather / colour
  match: `ms_region_postprocess` (settings, ranges, body UI) and `../shared/postprocess_section.rs`.
- What a line or refusal SAYS: `decisions.rs` + its test; what `.status` MEANS: `status.rs`.
- The Stable-Diffusion.cpp files: `sdcpp_files.rs`; its run and request: `engine/sdcpp.rs`.
- A request or response shape: `wire.rs` (and `to_params` in `settings.rs`) — a protocol
  change (bump `PROTOCOL_VERSION` on both sides; the Python split is
  `ipc/handlers/flux3_klein.py`).
- Which files a format needs, where they lie under the root, a new format: the catalog
  (`external_catalog/flux3_klein.rs`), the vocabulary (`ms_config::flux3_weight_format`) and the
  mirror tables of `models/flux3.rs` (a test fails when they drift; the native format captions
  live there too).
- The size rule: the descriptor's `frame` AND the backend's `wire.py` together.
- What happens when a control is pressed: `engine/actions.rs`; what is kept between frames and
  when a query is re-armed: `engine/mod.rs`.
- The prompt library's engine facts (methods and id: the descriptor's `PromptLibraryCaps`; header,
  gate context, caption, the TEXT-only rule: `wire.rs`, `decisions.rs`,
  `settings.rs::text_mode_in_effect`); its gates, line, jobs
  and drawing: `../shared/prompt_cache*.rs` (never copied here).
- Texts: `crates/ms-i18n/locales/{en,ru}.json`. `cleaning.tools.reference_edit.*` holds what every
  engine reads (stage names `stage_<id>`): such a text names no model and states no fact of one
  package (a test refuses the word FLUX there). `cleaning.tools.flux3_klein.*` holds FLUX.3's own:
  the texts bound in `models/flux3.rs`, the expert switches behind its capabilities and the
  reason the «через энкодер» switches are closed with its GGUF encoder (`vl_refs_gguf_disabled_hint`);
  `cleaning.tools.fibo2_edit.*` and `.qwen_image21.*` hold those two models' own (a test refuses the
  word FLUX there too, except the real file name `vae/flux2-vae.safetensors`). A new key also goes into `test_support.rs`'s key lists (the shared «Постобработка» keys are
  `POSTPROCESS_KEYS`; the prompt library's are the shared `cleaning.tools.prompt_library.*`).
