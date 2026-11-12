# Module: modules/ai_backend/inpaint/flux3_klein

## Purpose
FLUX.3 Image Klein (Black Forest Labs, 5.6B distilled flow-map DiT) for the Python AI backend: a
caption plus up to ten reference images becomes one image. It runs from the official weight package
(`<root>/model.safetensors` bf16 or `variants/{fp8r,nvfp4}/`, `ae.safetensors`, `text_encoder/` =
Qwen3-VL-4B), optionally with a GGUF DiT and / or a GGUF of the encoder's text half, through
`Flux3KleinService`, driven by the large-model manager (`../../runtime/large_models/`). The user
picks the DiT format (bf16 / fp8r / nvfp4 / a GGUF id), the text-encoder format (`bf16` / a GGUF id)
and the two resource steps «Видеопамять» x «Оперативная память» (`vram_step`, `ram_step`, «Авто»
by default); where every byte lives during each phase is the manager's plan, never a
per-component option here. One run holds TWO manager handles, the pipeline (DiT + AE) and the text
encoder, composed by the shared two-handle rule (`../../runtime/large_models/paired.py`, phases
`large_model.FLUX3_PAIR`).

**Integration boundary.** `server.py` constructs `Flux3KleinService(large_models)` as
`AppState.flux3_klein` (health key `inpaint.flux3_klein`) and lists it as the `large_models.profiles`
adapter `flux3_klein`. IPC (`ipc/handlers/flux3_klein.py`): `inpaint.flux3_klein` (the cleaning
tab's region editor, through `region.py`), `.status`, `.unload` and the prompt library
`.prompt_cache.{build,list,export,import}` (TEXT mode only). The files come from the app's Rust model
catalog (`ms_sysprobe` external catalog `flux3_klein`): the backend downloads nothing and never
derives a GGUF path — the client sends every offered candidate with its absolute path
(`dit_formats`, `text_encoder_formats`). The wire is `ipc/PROTOCOL.md` "FLUX.3 klein"; `wire.py` is
its one mapping onto `Flux3Options`. The calibration tool `tools/large_model_calibration/` (its
`flux3` driver) calls the service directly.

Out of scope: the CFG "base" model (refused by `config.py` and `loading.require_flow_map`), the
prompt upsampler, the safety checker, bounding boxes, a prompt-library entry of an image encode
(D11; such encodes live only in the in-memory encode cache), prompt translation, and any image
switch with a GGUF encoder (the GGUF holds no vision tower; FLUX.3 has no `mmproj` file).

## Architecture
One-directional layering; a module imports only from modules on lines above it and from
`../../runtime/`:

```
config, params                  (torch-free; config -> runtime.qwen3vl_encoder, ../edit_engine/formats; params -> runtime.large_models.tiers for VramStep / RamStep / Steps)
prompt_cache                    (torch-free; runtime.prompt_library / prompt_cache_service; the library side)
wire                            (torch-free; ../edit_engine/wire_fields; the IPC params mapping and the region frame rule)
large_model                     (torch-free at import; ../edit_engine/spec_parts; the LargeModelSpecs)
quant, packing                  (torch)
dit, sampling                   (torch; dit -> ../edit_engine/dit_math)
loading, text_encoder           (torch; loading -> ../edit_engine/gguf_dit; transformers / accelerate lazily)
service                         (torch-free at import; ../edit_engine/service_core, phases; imports the torch modules inside methods)
region                          (numpy / PIL; ../region_imaging, ../edit_engine/region_host; the region editor over the service)
__init__                        (re-export only; the torch-side names lazily, PEP 562)
```

The AE, the timestep / rope math, image <-> tensor, `Phase`, the weight sources, the wire field
readers, the encoder component, the GGUF DiT header checks, the progress frames and the service core
(admissions, failure path, health, `unload`) are model-neutral and live in `../edit_engine/`; this
package imports them and they never import it. What stays here is what only FLUX.3 has: `generate`,
`_generate_locked`, the prompt cache, fp8, flow-map sampling, the `Flux3*` types and the owner
strings of every refusal.

### Run order
One `generate` (P = the pipeline session, E = the text-encoder session; each line from 2 on is an
`edit_engine.phases.Phase` = one manager step):

1. before the admissions, no lock: package files + `config.json`, a GGUF DiT's header
   (`_require_gguf_dit`: `loading.require_gguf_dit`), `normalize_request`, the presence rule
   (`EncoderImages.effective`, "Images the encoder sees"), the VL_REFS-needs-references refusal,
   reference preparation, output size, device, the concrete fp8 path (`quant.resolve_fp8_compute`;
   an explicit `SCALED_MM` that cannot run fails here); then, UNDER the service lock: the prompt
   decision (`_prompt_locked`: TEXT mode serves the caption from memory or the library BEFORE any
   admission — a read file is remembered in memory; in `vl_refs` mode `_require_encoder` runs first
   and the encode cache may serve the encode; else the run encodes and `_require_encoder` refuses
   missing encoder weights or a bad GGUF encoder header, naming `text_encoder_format`); then
   (`_admit_locked`) only when the run encodes the encoder's combined VRAM-axis ceilings
   (`paired.live_ceilings`, planned before P holds a reservation), P =
   `acquire(flux3_klein.ae_<dtype>, format=<DiT id>)`, then, only when the run encodes, E =
   `acquire(flux3_klein_text_encoder.<mode>, format=<encoder id>,
   device_cap_bytes=paired.encoder_cap_beside(...))`; each refused with the shortest resource and the
   formats that would fit; a refused E finishes P with nothing read;
2. load scope: `DIT_LOAD`, `AE_LOAD` = `P.load(component)` for a component that holds nothing (read
   straight into its place for P's first phase, `ref_encode`), else nothing (`resident`);
3. run scope: `DIT_OFFLOAD` = `P.load(dit, ae)` (between-runs layout -> the `ref_encode`
   placement), `ENCODER_LOAD` = `E.transition(None, encode)`, `ENCODE` = `E.run_phase(encode)` (a
   TEXT result remembered in memory), `ENCODER_RELEASE` = `E.finish()` (the encoder shrinks to its
   between-runs state and its reservation is released) — for a served caption the three are no-ops
   on no handle (`ENCODER_LOAD` `action` `cached`) —, `REF_ENCODE` = `P.run_phase(ref_encode)`,
   `DIT_RESTORE` = `P.transition(ref_encode, denoise)`, `DENOISE` = `P.run_phase(denoise)`,
   `DIT_OFFLOAD_DECODE` = `P.transition(denoise, decode)`, `DECODE` = `P.run_phase(decode)`; then
   `P.finish` (shrinks toward the step pair's between-runs state: the card only under «Максимум
   скорости», RAM only under «Держать модели в памяти»; it never loads).

A transition moves EVERY component of its handle the two placements differ in (the step is named
after the move the measurement table cares about). Observer `info` keys per phase: the `service.py`
header.

## Files and submodules
Each module's header carries its detail; this list is the map.
- `config.py`: package constants, `read_package_config` -> `PackageConfig`, weight-format detection,
  the request's sources (`DitSource` = `WeightFormat` | `GgufDit`; `NATIVE_DIT_FORMATS`),
  `resolve_model_files`, availability, the encoder's shards, files, key maps and model facts
  (`ENCODER_KEEP_LAYERS`, `VL_PIXELS_PER_TOKEN`, `VL_WRAPPER_TOKENS_PER_REFERENCE`); torch-free.
- `large_model.py`: the two handles' `LargeModelSpec`s, `FLUX3_PAIR`, `Flux3ModelOptions`, sources,
  residency keys, format rows, the request-shape bounds.
- `params.py`: `EncoderMode`, `Fp8Compute`, `AeDtype`, `Flux3Options`, `Flux3Request`,
  `normalize_request`, `default_seed`.
- `quant.py`: `Fp8RowwiseLinear`, `Nvfp4Linear`, dequantization, the `_scaled_mm` probe and the fp8
  path resolution.
- `packing.py`: `Packed` / `MODES` (the DiT input contract), reference preparation, ids, noise,
  `pack`.
- `dit.py`: `Flux3Dit`. `sampling.py`: `flow_map_schedule`, `denoise_flow_map` (one sample, no CFG).
- `loading.py`: `build_dit_meta`, the GGUF DiT checks, `convert_dit_tensor` (the spec's conversion),
  the standalone `load_dit`.
- `text_encoder.py`: the truncated Qwen3-VL encoder (33 of 36 layers) bound over
  `../../runtime/qwen3vl_encoder.py`: tokenization, text and VL encodes, the GGUF encoder.
- `prompt_cache.py`: the library side of the prompt cache (`LIBRARY_ID` `flux3_klein`, the encoder
  identity, `text_width`, the adapter).
- `wire.py`: `normalize_flux3_params` -> `Flux3WireParams` (the one wire -> options mapping, refusals
  by name), `normalize_flux3_library_params`, `validate_region_size` (`REGION_RULE`: multiple of 16,
  side >= 128, 4 MP, aspect 4:1), `MAX_EXTRA_REFERENCES` (9).
- `region.py`: `edit_region_bytes` (the region editor: the region is reference #0, the answer is
  the RAW generated region; the colour match and composite are the Rust host's,
  `crates/ms-region-postprocess`; the mask travels for validation only) and `progress_sinks` /
  `build_prompt_cache` (progress frames over `../edit_engine/region_host.py`).
- `service.py`: `Flux3KleinService` over `../edit_engine/service_core.EditServiceCore` (`generate`,
  `status`, `large_model_profiles`, the prompt-cache methods), `Flux3Result`, `Flux3Applied`,
  `Flux3Canceled`.
- `_service_test_fixtures.py`: the service test harness (tiny real safetensors of stand-in modules,
  the real arbiter + manager over fake probes, stubs at the meta-build seams).
- `LICENSE`: the reference's Apache-2.0 licence.
- `fixtures/flux3_gguf_headers.json`: recorded GGUF header facts (names, GGUF dims, ggml types,
  metadata and the two package configs, no tensor data); re-record only from the catalog-pinned
  files. `fixtures/flux3_refactor_goldens.json`: FLUX.3's observable answers (refusal texts,
  `.status`, the profiles grid, `model_specs()`, observer traces, progress frames, the tiny encoder
  in TEXT / VL / GGUF), the inertness proof of a refactor; only `MS_RECORD_GOLDENS=1` writes it.
- `test_*.py`: unit tests next to each module (tiny CPU models, stubs; no weights, no GPU; each
  header says what it pins). `test_characterization.py` holds the observer / health / lease CONTRACT
  and the per-step-pair GOLDEN table; `test_service.py` the two admissions and `LockOrderTests`;
  `test_real_headers_*.py`, `test_real_gguf_headers.py` and `test_real_processor.py` read the real
  package and skip unless `MS_FLUX3_DIR` names its root. Run:
  `venv/bin/python -m pytest modules/ai_backend/inpaint/flux3_klein -q`.

## Contracts and invariants

### Attribution
`dit.py`, `packing.py`, `sampling.py`, `quant.py`, `loading.py` and the encoder parts of
`text_encoder.py` are ported from black-forest-labs/flux-3-image-klein (commit e53f4ea, Apache-2.0).
Each header names its source file and lists "Modified:"; keep both current when editing. The
repository `NOTICE` carries the matching entry; `../edit_engine/` holds the rest of the port under
the same terms.

### Reference parity (kept because they change the output)
- bf16 timesteps; float32 image state across the Euler steps with bf16 `dt * v` products;
- noise from a CPU generator seeded with the request seed, rounded to bf16 (identical on every
  device); default seed = sha256 of the caption mod 2**32;
- text: chat template, 4096-token cap (the `config.json` `max_tokens: 8192` is ignored and logged),
  right padding to a multiple of 80, padding tokens ATTENDED by the DiT, position ids `cumsum - 1`
  with pads = 1, hidden states 4..32;
- references: single reference fitted and reflect-padded to its canvas (<= 4 MP, cropped back when
  no size was given; an explicit output size does NOT shrink it), several references each under
  1 MP on the 16 grid; AE latent mean, ids l = -(1 + i). `Flux3Options.reference_max_pixels`
  (default `None` = exactly this rule) lowers both caps — a low-VRAM deviation, see below;
- only the distilled flow-map sampler (`denoise_flow_map`).

### Deliberate deviations
- DiT attention uses default SDPA, not the forced cuDNN backend (fails on gfx1201).
- NVFP4 runs by per-forward dequantization to bf16 (no FlashInfer kernel); weights stay quantized in
  device memory.
- `EncoderMode.VL_REFS` is this port's experiment: the SAME prepared references the AE encodes are
  also shown to Qwen3-VL's vision tower, with Qwen3-VL's own mRoPE ids — all of them, or only the
  region / only the later ones. It requires at least one reference (refused before the admission
  otherwise, no fallback).
- Weights are streamed tensor by tensor (`runtime.safetensors_stream`), never loaded whole.
- `reference_max_pixels` (opt-in): every prepared reference is downscaled under that area (aspect
  kept, sides on the 16 grid, never upscaled; single: the canvas incl. padding, and the crop box
  follows) BEFORE both the AE and, in VL_REFS, the encoder see it. Fewer reference tokens shorten the
  denoise sequence (kitchen photo at a 512² cap: 3750 -> 1014 tokens) at the cost of reference
  detail. Not in the residency key; minimum `MIN_REFERENCE_PIXELS` (64²).
- fp8 compute is never chosen silently (`AUTO` probes, falls back to `DEQUANT` with a WARNING; an
  explicit `SCALED_MM` that fails is an error before any read): `quant.py` header.

### Two handles and the manager
- PIPELINE: one registered model per AE dtype (`flux3_klein.ae_<dtype>`; components `dit`, `ae`;
  phases `ref_encode`, `denoise`, `decode`; no host pin). TEXT ENCODER: one per encoder mode
  (`flux3_klein_text_encoder.<text|vl_refs>`: `vl_refs` with any image switch on, so a subset only
  lowers the encode's token count); component `encoder`; phase `encode`; its files follow the
  PLANNED format. Specs, keys, format rows and why one model per dtype / mode: `large_model.py`
  header.
- Why two handles: a run that needs no encode (a served caption) must not acquire, read or forecast
  the encoder; and the encoder is the second admission of the two-handle rule, admitted beside the
  pipeline's reservation under the combined VRAM-axis ceiling (`FLUX3_PAIR`: pipeline phases
  ref_encode, denoise, decode; rest `ref_encode`; encode `encode`).
- No model-specific degrade rung; «Энкодер на CPU» is the encoder spec's host pin (wire default
  `true`). The service never moves a weight: every placement change is a manager step; degrade,
  failure, cancel, health and `status` semantics are in the `service.py` header. Lock order:
  `../edit_engine/service_core.py` (pinned by `test_service.LockOrderTests`); the lease contract by
  `test_characterization.py` (`LeaseContract`) and `test_service.py`.
- Device: `options.device`, else `resolve_discrete_backend_device` (never an integrated GPU unless
  named explicitly).

### GGUF DiT and GGUF encoder
- Sources: `GgufDit(id, path)` and `EncoderSource(id, path | None)` (`bf16` = the `text_encoder/`
  shards). Ids are the Rust catalog's (`FORMAT_ID_PATTERN`), opaque here except the three native DiT
  ids and `bf16`; paths are absolute and come from the client.
- GGUF DiT (unsloth's export): names ARE the BFL state keys; checked against the meta `Flux3Dit` of
  the ROOT `config.json`; quantized linears become `GgufLinear` (compute path `gguf`, uncalibrated):
  `loading.py` header.
- GGUF encoder (`qwen3vl`, text half only): TEXT mode only (D6), names bridged by
  `runtime.qwen3_gguf`, config / tokenizer / processor stay `text_encoder/`'s: `text_encoder.py`
  header. Every GGUF refusal names the format id and the wire field (`format` /
  `text_encoder_format`).

### Prompt cache (TEXT mode only; D11, D12, E5-E8)
- One library, `<program root>/prompt_cache/flux3_klein/` (every encoder format), container v2 of
  `runtime/prompt_library.py`; selection, memory, `.status`, list / export / import and the build's
  name rules are the shared orchestration's (`runtime/prompt_cache_service.py`) over
  `Flux3PromptCacheAdapter`; the client's precision order ranks the formats (bf16 > q8_0 > q4_k_m).
  Entry, identity and memory caps: `prompt_cache.py` header.
- THE user's rule: a served TEXT caption opens no encoder handle — nothing read, placed or
  forecast, and the encoder may be ABSENT on disk, the whole `text_encoder/` directory included
  (`config.resolve_model_files` requires only the DiT files and the AE; not even the tokenizer is
  read). A resident encoder over a served caption is counted by the forecast but not touched. Only an
  encode requires the weights (`_require_encoder`, refusal names `text_encoder_format`).
- A library file that vanished or changed between the plan and the read (`LibraryEntryGone`)
  re-plans once (before any admission); a caption still unserved is encoded, or refused naming the
  file when no encoder is installed.
- `vl_refs` never reads or writes the library or the memory; `.status` answers `prompt_cached:
  false` while any image switch is on as sent, and the build is refused naming `region_to_encoder` /
  `references_to_encoder`. The build («Кэшировать») uses the encoder handle ALONE (`service.py`
  header).

### Images the encoder sees (`Flux3Options.encoder_images`)
- Two switches, wire `region_to_encoder` / `references_to_encoder` (default off: the reference's
  text-only encode): the region is reference #0, the references every later one (the user's and the
  marks reference). The type, its presence rule and the cache tag are
  `edit_engine.run_options.EncoderImages`'s; `Flux3Options.encoder_mode` is derived from it.
- Presence rule (`EncoderImages.effective`, one owner): the references switch is off when the
  request has no reference after the region. A run applies it in `_plan`, a forecast in `plan_pair`
  over `shape.references`; everything after reads the applied options (`applied.encoder_mode` is the
  build that ran), so a references-only run of a region alone is a TEXT run, served by memory or the
  library. `.status` has no request and reads the switches as sent.
- The encode phase gets exactly the switched prepared references (`EncoderImages.indices`), so
  `vl_pixel_budget` shares the budget over them; the forecast's encode tokens count the same subset;
  the AE still encodes every reference.
- Encode cache (`edit_engine.encode_cache.EncodeCache`, `_vl_prompt_locked`): the host
  `EncodedText` of an image encode, keyed by the pixels of exactly the subset the encoder saw, the
  caption, the switches and the encoder files' identity (key formula: `service.py` header); the N
  variants of one frame and an unchanged re-run encode once. `_require_encoder` runs before the
  lookup, so a hit with the encoder files gone is still refused.

### Import cost and patch points
Importing the package, `service.py` or `large_model.py` does not import torch. Tests patch on the
DEFINING module: `service._resolve_selected_backend_device`, `service._clear_torch_cache` (the core
reaches it through `Flux3KleinService._clear_cache`, which calls the module name),
`large_model._is_gguf_name` (closed over by the key map handed to `spec_parts.encoder_component`),
`edit_engine.region_host.file_label`, `loading.{build_dit_meta, gguf_dit_layout, require_gguf_dit}`,
`edit_engine.flux2_autoencoder.build_autoencoder_meta`, `text_encoder.{build_text_encoder_meta,
build_gguf_text_encoder_meta, require_gguf_text_encoder, load_text_processor, encode_text,
encode_with_references}`, `quant.{resolve_fp8_compute, probe_scaled_mm}`, `prompt_cache.program_root`
(the library root); the code looks them up as `<module>.<name>` at call time. Patching the package
re-export is a silent no-op.

## Editing map
- Package layout, `config.json` rules, weight-format detection, DiT / encoder sources, encoder
  checkpoint layout: `config.py`.
- GGUF DiT checks and build: `loading.py`; GGUF encoder checks and build:
  `../../runtime/qwen3vl_encoder.py` (bound in `text_encoder.py`); the name bridge
  `../../runtime/qwen3_gguf.py` (shared with FLUX.2); the quantized layers `../../runtime/gguf_layers.py`.
- Request validation, defaults, option enums: `params.py`; the IPC params, their defaults, the
  region frame rule, the format candidates: `wire.py` (keep `PROTOCOL.md` "FLUX.3 klein" and the Rust
  engine's settings / frame rule / candidate list in step).
- The region editor (raw answer, seed): `region.py`; progress stages and cancel points:
  `../edit_engine/region_host.py`; the wire codecs shared with FLUX.2: `../region_imaging.py`.
- Components, blocks, phases, formats, residency key, forecast inputs: `large_model.py` (per-phase
  activation and time constants are the calibration tables of `runtime/large_models`).
- Run order, the step <-> observer-phase mapping, `info` keys: `service.py` (keep the run order above,
  its header and the VRAM measurement script — `tools/large_model_calibration/`, whose phase
  contract `test_characterization.py` pins — in step); the two admissions and their lock order, the failure path, the forecast
  table, health: `../edit_engine/service_core.py`; the two-handle memory rule:
  `../../runtime/large_models/paired.py` (shared with FLUX.2).
- fp8 / nvfp4 math or the probe: `quant.py`; checkpoint checks and the cast rule: `loading.py`.
- Reference preparation, token packing, noise: `packing.py` (keep `large_model.reference_pixel_bound`
  an upper bound of it); the sampler: `sampling.py`.
- Tokenization, the VL experiment, the owner strings: `text_encoder.py`; the Qwen3-VL build itself:
  `../../runtime/qwen3vl_encoder.py`.
- Which images the encoder sees: the switches' type, presence rule and cache tag in
  `../edit_engine/run_options.py`, their wire reader in `../edit_engine/wire_fields.py`, the
  encode-cache key in `../edit_engine/encode_cache.py`; FLUX.3's binding in `params.py`, `wire.py`,
  `service.py` (`_plan`, `plan_pair`, `_vl_prompt_locked`) and the forecast's token count in
  `large_model._text_tokens`.
- Prompt cache: the library id, encoder identity, width, adapter in `prompt_cache.py`; the run's
  serve / remember, the build and the library methods in `service.py`; the wire fields in `wire.py`;
  the shared selection and library surface in `../../runtime/prompt_cache_service.py` (shared with
  FLUX.2; keep `PROTOCOL.md` "FLUX.3 klein" and the Rust FLUX.3 engine in step).
