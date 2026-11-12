# Module: modules/ai_backend/inpaint/flux2_klein

## Purpose
The FLUX.2 klein region-editing backend: everything behind the IPC methods `inpaint.flux2_klein`,
`.status`, `.unload`, `.component_action` and the `.prompt_cache.*` family, plus the FLUX.2 adapter
of `large_models.profiles` (`service.large_model_profiles`). It edits a user-selected page REGION
with `diffusers.Flux2KleinInpaintPipeline`, whose weights are handles of the large-model manager
(`../../runtime/large_models/`): the manager decides where every byte lives in every phase, admits,
degrades and keeps the model between runs; this package describes FLUX.2 to it (`large_model.py`)
and drives runs through its sessions (`service.py`). This readme is the authority on the FLUX.2
klein domain contracts; the client-facing wire is `ipc/PROTOCOL.md` §5.4.

It serves BOTH variants (klein 9B and 4B) and carries no variant field: everything is driven by the
three user paths (block and layer counts are read from the files). The one place the variants are
told apart is `components.require_encoder_transformer_compatible`, which refuses a MIXED pair before
any weight is read. The tiny real models of the tests exercise both; the recorded 9B GGUF headers
pin the 9B layouts without weights; real 4B / 9B GGUF files are checked by opt-in tests.

## Architecture
Strict one-directional layering. A module may import from any module ABOVE it in this list and from
`../../runtime/`, never from a module below it:

```
params, progress, conversion            (no intra-package dependencies; params -> runtime tiers,
                                             runtime.tensor_container)
lora                                    (no intra-package dependencies; -> runtime.tensor_container,
                                             runtime.gguf_layers lazily)
attention                               (-> params)
components                              (-> params, runtime.torch_support, runtime.safetensors_stream,
                                             runtime.encoder_truncation, runtime.tensor_container,
                                             runtime.paths)
hardware                                (-> runtime.torch_support, runtime.memory_probe,
                                             runtime.torch_device)
prompt_cache                            (-> components, params, runtime.paths, runtime.prompt_library,
                                             runtime.prompt_cache_service, runtime.safetensors_stream)
pipeline                                (-> components)
large_model                             (-> attention, components, conversion, lora, params, pipeline,
                                             runtime.large_models, runtime.qwen3_gguf,
                                             runtime.tensor_container; runtime.gguf_layers lazily)
memory                                  (-> attention, components, hardware, large_model,
                                             runtime.large_models, runtime.memory_budget)
service                                 (-> all of the above, runtime.large_models, runtime.residency,
                                             runtime.model_manager, runtime.prompt_cache_service)
__init__                                (-> all of the above; re-export only)
```

Two manager handles per run: the PIPELINE (`transformer` + `vae`; phases `denoise`, `decode`; model
`flux2_klein` / `flux2_klein.float16`) and the TEXT ENCODER (`text_encoder`; phase `encode`; model
`flux2_klein_text_encoder` / `.fp8`). Run order: the pipeline is admitted, loaded and placed into
its denoise state FIRST; the encoder is admitted second on what the pipeline's reservation left — on
the GPU when the step pair and free device memory allow it beside the pipeline, else juggled, else
on the CPU from RAM (`tiers.template_for`), always on the CPU under «Энкодер на CPU»
(`params.encoder_on_cpu`, default on, `EncoderOptions.on_cpu` -> the spec's host pin) — under a
device ceiling that keeps the two handles together monotone on the VRAM axis (the rule of
`../../runtime/large_models/paired.py`, bound by `memory.FLUX2_PAIR`; one rule for the run,
`memory.forecast_memory` and `large_model_profiles`). The encoder encodes what the prompt cache
misses into a few MB of embeddings; then denoise and decode run as manager phases. Sessions are
acquired UNDER the service lock, pipeline before encoder: the stated exception of the manager's
"acquire before the service lock" rule (why it is deadlock-free: `service.py` header;
`test_service.py::LockOrderTests`). The encoder being its own handle is what lets a prompt-cache
build touch the encoder alone and a cached-prompt run need no encoder installed.

**The manager owns every byte.** Nothing here moves a module, picks a device for a weight or
decides what stays resident. A phase function fetches its modules from its `PhaseContext` on every
call and is restartable from its inputs; the host copy of the latents lets the decode retry without
the denoise. DiT blocks are juggled by the manager's block hooks (no accelerate offload);
`status.loaded` / `health.ready` mean "the pipeline handle holds bytes" (a LARGE holding, never in
the small pool's counters).

## Files and submodules
Each module's header carries its detail; this list is the map.
- `__init__.py`: the package docstring, the parent logger and the re-export block (`server.py` and
  every `svc.<name>` in the tests resolve against it).
- `params.py`: request normalization (`normalize_flux2_klein_params`), `RETIRED_FIELDS`, the region
  limits (`validate_region_size`), `whole_region`, weight-format and LoRA wire fields, the encoder
  dtype (`text_encoder_dtype_name`), `encoder_on_cpu`.
- `progress.py`: the `phase:"load"` step numbering (`LOAD_STEP_*`), `ProgressCb` with the byte level,
  `LoadFrames`. A wire contract shared with the Rust client.
- `conversion.py`: the per-key BFL -> diffusers rule of the transformer checkpoint (diffusers' own
  converter on one tensor), the `model.diffusion_model.` prefix refusal.
- `lora.py`: the optional transformer LoRA as a runtime side path (key rule, header-only layout and
  refusals, attach, scale, its device bytes).
- `attention.py`: the `text_attention_in_mask` contract (token grid, joint-sequence layout, the
  early refusal, THE mask byte formula, the additive mask).
- `components.py`: the five components AS FILES ON DISK (search roots, tokenizer / scheduler
  discovery, the transformer-config contract, GGUF configs, the variant check, encoder config
  kwargs, `checkpoint_is_distilled`, the VAE tiling threshold, `status` sizes).
- `hardware.py`: the run device (`_resolve_selected_backend_device`), `memory_snapshot`,
  `_clear_torch_cache`.
- `prompt_cache.py`: FLUX.2's side of the shared prompt library (library ids, encoder identity,
  width filter, v1 migration, `Flux2PromptCacheAdapter`).
- `pipeline.py`: what a run does WITH the placed modules (encode, warm-up, device check, one decode
  attempt) and the residency vocabulary / action matrix.
- `large_model.py`: the `LargeModelSpec`s and options, key mapping and blocks, weight formats, the
  fp8 encoder, phase work, the decode fallbacks, the pre-admission refusals.
- `memory.py`: glue over the manager: the request's step pair, the answer's step keys,
  `FLUX2_PAIR`, the offline two-handle `forecast_memory`.
- `service.py`: `Flux2KleinInpaintService`: the lock, the prompt memory and plan, the library
  methods, runs and actions as manager sessions, `large_model_profiles`, `_effective_guidance_scale`.
- `fixtures/forecast_golden.json`: golden `forecast_memory` snapshot of `test_characterization.py`,
  one case per step pair (`--write-golden`).
- `fixtures/profiles_golden.json`: golden LIVE `large_model_profiles` answers of
  `test_characterization.ProfilesGoldenTests` over a REAL manager with fake budgets (tiny real
  models: every step pair x encoder counted / cached / resident-and-cached / on the CPU, plus the
  device cap each real run passes to the encoder's `acquire`; header-only klein 9B files with the
  reference table, a host-short budget included; each two-handle answer with its `run` object). A
  refactor keeps it byte-identical (`--write-profiles-golden` only for a deliberate behaviour change).
- `fixtures/prompt_cache_golden.json`: golden prompt-library answers and refusal texts of
  `test_prompt_cache_golden.py` (`.status` cache keys, build new / already / rename, list, export,
  import of every kind, the v1 migration report); a refactor keeps it byte-identical
  (`--write-golden` only for a deliberate behaviour change).
- `fixtures/flux2_9b_gguf_headers.json`: recorded headers (names, GGUF dims, ggml types, metadata;
  no tensor data) of the klein 9B GGUF files — full tensor lists for the unsloth 9B Q4_K_M
  transformer and the uncensored Q8_0 encoder, metadata and type histograms for the rest;
  `fixtures/flux2_9b_{transformer,text_encoder,uncensored_text_encoder}_config.json`: the pinned 9B
  configs (the uncensored one is the transformers-v5 file with `rope_parameters`).
- `_test_fixtures.py`: shared test fixtures (model trees, tiny real models, `_ManagedRunFixture`
  over a REAL manager on the CPU, GGUF and LoRA writers, the 9B fixture loaders).
- `test_*.py`: one per module; `test_characterization.py` holds the wire CONTRACT tests and the
  goldens, `test_runtime_extraction.py` pins what FLUX.2 keeps seeing of names in `../../runtime/`,
  `test_encoder_gguf.py` the GGUF encoder spec. Opt-in real-file checks: `test_real_gguf_header.py`
  (skips unless `side_models/FLUX.2-klein-{4B,9B}/transformer_gguf/*.gguf` exists or
  `MS_FLUX2_KLEIN_GGUF_FILES` names files) and `test_real_gguf_encoder_header.py`
  (`<package>/{text_encoder_gguf,text_encoder_uncensored_gguf}/*.gguf` or
  `MS_FLUX2_KLEIN_GGUF_ENCODER_FILES`; a Q8_0 file is also checked row by row against the package's
  unquantized encoder). Torch / diffusers / transformers tests skip without them; no GPU, no
  network. Run with `python -m pytest modules/ai_backend/inpaint/ -q` from the repo root.

## Contracts and invariants

### Region, mask and answer
- **The backend answers the RAW decode; the client post-processes it.** The painted mask is a
  permission to change: every pixel outside it must end up byte-identical, which is the Rust host's
  job (`crates/ms-region-postprocess`: colour match, inward-feathered composite, latent-mask
  dilation), so a settings change re-composites without a new run. The wire mask is the LATENT mask,
  already dilated by the client (0 under `whole_region`); the service uses it unchanged as
  `mask_image` and as the `text_attention_in_mask` target, and answers `decoded.convert("RGB")` —
  outside the mask a VAE round trip of the region, NOT byte-identical to it.
- The latent-mask dilation gives a thin mask a full latent cell (the pipeline bilinearly downsamples
  the mask to a 16 px grid); it does not control the seam. A 4-step distilled denoise returns the
  masked area ~18% less textured than the original (Laplacian variance, ring 8-24 px inside the
  mask): that is the model, no composite fixes it.
- `whole_region` (verified solid mask), the L8-only mask and the region limits: `params.py`,
  `../region_imaging.py`. The region is validated, never fixed up (sides a multiple of 16 and
  >= 128 px, <= 1 MP, aspect <= 8:1), because the pipeline would resize and crop otherwise.
- **A marks reference is a CONDITION image, never an edit target.** The optional third blob segment
  (`reference_len`) is the user's marks over a copy of the region; it is decoded to RGB, refused at
  any size other than the region's (only then do diffusers' identical preprocessing rules keep it
  pixel-aligned), and passed as `image_reference` — ONE PIL image, since a list is a batch. It
  never enters the client's composite; without one the call carries no `image_reference` key. The
  denoise work counts its condition tokens, and so does `large_models.profiles` when
  `shape.references` names it.
- `text_attention_in_mask` (opt-in) confines the PROMPT to the masked tokens: `attention.py` header.
  Its layout is pinned to diffusers by `test_attention.py::RealTransformerLayoutTests`.

### Components on disk
- **The service downloads nothing.** The Rust model catalog (`ms_sysprobe::ai_models`) fetches every
  FLUX.2 klein file, 4B and 9B, every format. The user supplies three paths (Qwen3 text encoder,
  transformer, VAE); the tokenizer and scheduler are DISCOVERED next to them
  (`components.discover_component_dir`). A component not found is an error naming what to put
  where; there is deliberately no built-in scheduler config (an invented one produces
  plausible-looking garbage).
- A single-file transformer REQUIRES its own `config.json`: never reconstructed from tensor shapes,
  never fetched from the Hub (`components.py` header). A weights file stands in for its component
  folder when the folder holds a `config.json` (`component_dir_for_path`; the transformer is
  exempt). `large_model.require_loadable` refuses an fp8_scaled checkpoint and a
  `model.diffusion_model.`-prefixed one before anything is admitted.
- **Encoder and transformer must be the same variant**, checked from the two `config.json` files
  before any weight is read (`require_encoder_transformer_compatible`, details in `components.py`).
- **`is_distilled` is read from the checkpoint** (`checkpoint_is_distilled`, a tri-state from the
  `model_index.json` beside the weights). On a distilled checkpoint (every shipped klein build)
  guidance cannot happen: `service._effective_guidance_scale` answers 1.0 (announced once per
  `(checkpoint, requested scale)`), so the negative prompt is never encoded and diffusers gets
  `guidance_scale=1.0`. Unknown (`None`: hand-assembled folder) builds with `is_distilled=False`
  and keeps the scale, logged at INFO — a documented choice, not a silent fallback.
  `status.guidance_supported` is `False` exactly when the checkpoint declares `is_distilled: true`.
- **Every encoder config load goes through `components.text_encoder_config_kwargs`** (truncation +
  RoPE normalization; see "Text-encoder config kwargs").

### Run, memory and cancellation
- The run order and the warm-up of a cold load: Architecture above and the `service.py` header.
- **The degrade ladder's order** (manager's `Session.run_phase`; rung 0 reclaims idle holdings of
  other pools): (1) tiled decode (`large_model.FALLBACK_VAE_TILING`, engages only above the VAE's
  threshold), (2) the lowered tile (`FALLBACK_VAE_TILE_LOWERED`: both thresholds to 64 latent cells
  / 512 px for that decode, restored afterwards), (3) the next «Видеопамять» step (same RAM step),
  whose decode keeps the transformer off the device. At most `degrade.MAX_RETRIES` (3) retries per
  run, rung 0 included; then `LargeModelRunFailed`. `applied` is `{vae_tiling}` alone and claims
  tiling only where it engaged; whether the transformer was off the device is the effective step
  pair.
- **The step pair** (`memory.requested_steps`): `params.vram_step` / `params.ram_step`
  (`tiers.VramStep` / `RamStep` ids, `auto` included; absent or `null` = «Авто»). The retired
  placement wire is refused by name (`params.RETIRED_FIELDS`). An answer carries the four step keys
  (`memory.STEP_FIELD_KEYS`), `degraded`, `degrade_reason` and `applied`; the Rust side matches the
  names exactly. Forecasts: `large_model_profiles` (the `service.py` header), with
  `large_model_name` / `large_model_inputs` as the single-handle fallback.
- **Calibration:** the tables measure the `flux2_klein` phases per device class
  (`../../runtime/large_models/calibration/`, fitted by `tools/large_model_calibration/`), so those
  forecasts are `calibrated: true` and bind the admission; an unmeasured phase is
  `calibrated: false` (admitted on exact weight bytes, strictly on the host side; a device OOM is
  the ladder's). A GGUF compute path is measured by no table: an estimate.
- A host run device (`cpu` / `mps`) is planned on the host alone, exactly as the manager plans it
  (`memory.py` header).
- **Cancellation happens at call boundaries only**: the handler checks `cancel_event` before and
  after the service call; a running step is not interrupted, and a client disconnect does not
  cancel a run (the forwarder never raises; a raising progress callback aborts the run).
- Device policy: honours `General.ai_device` but never an integrated GPU (`hardware.py` header);
  the reported device is never a placeholder (`service.py` header).

### Prompt cache and library (protocol 23)
- **The in-memory cache is always on** (`runtime/prompt_cache_service.EmbeddingMemory`, LRU,
  `PROMPT_EMBED_CACHE_ENTRIES`, no byte cap; a 9B entry ~12.6 MB). Key: (library, text,
  `max_sequence_length`, encoder fingerprint, precision id, origin file or `encoded`); not keyed by
  where the encoder ran. Entries live on the HOST and `unload()` keeps them.
- **The library** is the model-agnostic `runtime/prompt_library.py`, one library per MODEL
  (`flux2_klein_9b` / `flux2_klein_4b`, frozen); any encoder variant of the model may serve its
  entries. The orchestration is `runtime/prompt_cache_service.py` (`PromptCacheOrchestrator`);
  FLUX.2 plugs in through `prompt_cache.Flux2PromptCacheAdapter` and keeps its encoder session,
  progress steps, answer keys and refusals in `service.py`. FLUX.3 klein is the second model
  (`../flux3_klein/MODULE_README.md` "Prompt cache").
- **One owner of "is this text served": `service._prompt_plan`** (`PromptCacheOrchestrator.plan`;
  the selection rule is in that module's header). The texts a run needs are the prompt plus `""`
  under effective classifier-free guidance; the width filter is `prompt_cache.transformer_text_width`
  and the preference is the request's `text_encoder_source` then its Rust-owned
  `prompt_cache_precision_order`. The run (planned once under the lock, after the migration),
  `.status` (`prompt_cached`, `prompt_cache_entry`), `_encoder_need` and the forecast all derive
  from it.
- **The text encoder is OPTIONAL when every text is served**: an absent encoder is an error only
  where an encode is unavoidable (`_encode_prompts_locked`, plus early copies in
  `inpaint_image_bytes` and `prompt_cache_build`, before 18 GB of transformer are read);
  `status.available` stays true over a missing encoder when `prompt_cached`; the Qwen tokenizer
  stays required. **When the forecast counts the encoder** has one owner, `service._encoder_need`
  (`EncoderNeed.counted`): left out only when its handle holds no byte AND every text is served.
- Presets, `.build` («Кэшировать»; needs the encoder), `.list` (lenient), `.export`, `.import`:
  `runtime/prompt_cache_service.py` header. Container v2 and containment / durability:
  `runtime/prompt_library.py` header. Encoder identity, library ids and the v1 migration:
  `prompt_cache.py` header.

### Per-component residency and actions
The wire contract is `dev-docs/flux2_component_residency.md` (client half: `ipc/PROTOCOL.md` §5.4).
Residency comes from the large pool's ledger parts; `pipeline._component_actions` is the ONE
authority on which actions are offered; every action is a manager session or `unload`, never a
hand-made move (`pipeline.py` header). `status` never blocks and an action refuses "busy" before
any session (`service.py` header). The encoder is a large-pool handle like the pipeline, inside the
lease accounting.

### Transformer weight formats (protocol 21)
- The request selects ONE transformer format (`transformer_format`, its file always
  `transformer_path`) and may list candidates (`transformer_formats`, `[{id, path}]`, best first).
  Ids are opaque (`^[a-z0-9_]{1,32}$`, owned by the Rust format list); absent, the id is derived from
  the CONTAINER (`params.derived_format`: `bf16` for safetensors / a folder, `gguf` for a GGUF
  file), never from a file name.
- `large_model.weight_format_of(options)` is the ONE answer to "which format is this handle" (every
  `acquire`, `profiles`, forecast and the calibration tool ask it). One `FormatInfo` row per
  candidate (`quality_rank = count - index`; available = its file and the VAE exist; `dit_bytes`
  the file size; compute path `native` / `gguf` by container). The residency key names the
  FORMAT'S FILE (`transformer_path_for`): the bf16 key is the pre-format key, two formats are two
  handles.
- A GGUF transformer stays quantized in memory (`runtime.gguf_layers.GgufLinear`, a BFL fused qkv
  gives its three row slices the fused tensor's type) and is dequantized per forward into the
  request's `dtype`; the BFL conversion is valid on quantized bytes (`large_model.py` header).
  Plain GGUF tensors (F32 / F16 / BF16) are ordinary weights. `require_loadable` refuses a GGUF
  transformer with a `model.diffusion_model.` prefix, a block type `gguf_layers` cannot dequantize
  (named with a tensor and the supported list), or no `transformer/config.json` found next to it (a
  file in `<package>/transformer_gguf/` finds `<package>/transformer/config.json`).

### Transformer LoRA (protocol 29)
- Wire: `lora_path` (absolute, existing; absent / `null` / `""` = none) and `lora_scale` (finite,
  `0 < scale <= params.LORA_SCALE_MAX`, required with a path). Attached ONLY when the request carries
  `lora_path`; `|lora=<path>` is appended to the pipeline key only then, so every LoRA-less key is
  unchanged and a toggle re-keys the pipeline.
- Runtime side path, never a merge and never PEFT (`lora.py` header): the LoRA file is an extra
  checkpoint file of the `transformer` component, its children are ordinary ledger units of their
  blocks (the embedders', modulations' and `proj_out`'s are non-block units), so
  `runtime/large_models/` knows nothing of LoRA. A fused qkv `lora_A` becomes three copies, counted
  three times by `_transformer_itemsize`. Parity with diffusers' PEFT application is pinned in
  float32 by `test_lora.DiffusersParityTests`.
- The scale is NOT an option (it changes no byte): `service._denoise` sets it on every attempt; a
  forward with no scale set raises. `_denoise_work` adds `lora.side_path_device_bytes` (the
  calibration tables measure LoRA-less runs).
- Refusals, all before admission: unreadable / truncated file, a `.alpha` tensor, a foreign prefix,
  a non-LoRA tensor, a half pair, a layer the transformer lacks, a shape that differs (a 4B LoRA
  with a 9B transformer). The encoder, the prompt plan and the library never read the LoRA;
  `.status` reports the residency of the request's `lora_path` handle.

### Text-encoder weight formats and the GGUF encoder (protocol 21)
- Same contract as the transformer: `text_encoder_format` (file always `text_encoder_path`) and
  optional `text_encoder_formats`; absent, `params.derived_encoder_format` (an absent or missing
  encoder derives `bf16`). The residency key names the format's file (`encoder_path_for`).
  `large_models.profiles` answers the encoder's rows as the additive `encoder_formats` beside the
  pipeline's `formats`.
- A GGUF encoder stays quantized (`_make_build_encoder_meta`: linears and `embed_tokens` as a
  `GgufEmbedding` that dequantizes only looked-up rows; norms F32 in the file, cast to the encoder
  dtype); blocks `>= ENCODER_KEEP_LAYERS` and the tied `output.weight` are never read. The llama.cpp
  -> HF Qwen3 names are bridged by `../../runtime/qwen3_gguf.py`. Its encode phase is variant
  `ENCODE_VARIANT_GGUF` (`text_gguf`, D7), never a borrowed bf16 cost; the variant follows the
  SELECTED encoder file.
- Weight-only fp8 and a GGUF encoder exclude each other (D8): `large_model.encoder_options` and
  `require_loadable_encoder` refuse `text_encoder_fp8` with a GGUF file naming both fields.
- Config of a GGUF file (encoder and transformer alike): probed `<dir>/<subdir>`, `<dir>`,
  `<parent>/<subdir>`, `<parent>`, then every installed klein package's `<subdir>`, 4B then 9B
  (`components.installed_klein_package_roots`; `KLEIN_PACKAGE_DIR_NAMES` are the Rust
  `Flux2Variant::dir_name()`s, guarded by a Rust test that reads `components.py`). A candidate is
  accepted only when it does not contradict the GGUF header (encoder: `architectures ==
  ["Qwen3ForCausalLM"]`, `general.architecture == "qwen3"`, layer / width / head counts;
  transformer: class name, double / single block counts, inner width); a package candidate must
  declare every compared field (the STRICT match that tells 9B from 4B). No fit is a Russian refusal
  listing what was probed and rejected. The package roots join the tokenizer / scheduler search only
  while a component is GGUF, never the `model_index.json` search (klein 4B and klein base 4B share
  every shape).
- A GGUF encoder's prompt-cache fingerprint is `sha256(config bytes + "\ngguf\x00<name>\x00<size>")`,
  so a Q4 encoder never shares a folder's identity.

### Text-encoder config kwargs and the RoPE normalization
- Every `Qwen3Config.from_pretrained` of the encoder and every pre-admission check of its config
  goes through `components.text_encoder_config_kwargs(dir, keep)`: the truncation kwargs plus
  `text_encoder_rope_kwargs(dir)`. A transformers-v5 config that keeps the RoPE base only in
  `rope_parameters` (`rope_type: "default"`, no top-level `rope_theta`; the uncensored 9B encoder's)
  gets `rope_theta=<base>`, because the pinned transformers 4.57 reads only the top-level field and
  would silently use 10 000 instead of 1 000 000. Any other `rope_type`, a `rope_parameters` without
  a usable `rope_theta`, or a contradicting top-level value is refused naming the file.
- The prompt-cache fingerprint asks the same decision function and, when it normalizes, appends
  `"\nrope_theta=<repr(float(base))>"` to the hashed material: every other fingerprint is
  unchanged, and v1 entries recorded under the unsalted identity are deleted by the migration.

### Tiling is a REQUEST, and three places must agree on what it means
`vae_tiling` sets `use_tiling`; it moves no threshold. diffusers decodes tiled only when a LATENT
side exceeds `tile_latent_min_size` (above 1024 output px on the shipped klein VAE). None of the
three places may repeat the 1024/128 literals:
- `large_model._decode_work` counts one tile (`min(side, tile)` per side) only when the region
  exceeds `components.vae_tile_threshold_pixels` (read from the VAE's `config.json`, with a fallback
  no region reaches — the expensive answer);
- `pipeline.decode_region_latents` reports `tiled` (what `applied["vae_tiling"]` may claim) only
  when `_vae_tiling_engages` says the tiled path was really entered;
- the lowered-tile fallback lowers `tile_latent_min_size` AND `tile_sample_min_size` together
  (`_lowered_vae_tile_thresholds`) for ONE decode, then restores both.

### Monkeypatched symbols are reached through their defining module
One `patch.object` reaches every caller only if every caller looks the name up on its owner:

| Name | Owner |
|---|---|
| `memory_snapshot`, `_clear_torch_cache`, `_resolve_selected_backend_device` | `hardware` |
| `_tables_for` (the forecast's cost tables) | `memory` |
| `_weight_bytes` (the disk size `status` reports), `installed_klein_package_roots` | `components` |
| `program_root` | `prompt_cache` (`_TempTreeCase` points it at a temp root for every test) |
| `serialize_tensor`, `load_tensor` | `../../runtime/prompt_library` |
| `build_text_attention_mask` | `attention` |
| `is_torch_available` | `components` AND `hardware` — two bindings of `runtime/torch_support.py`; a test patches the module whose path it exercises, or both |

`large_model` reaches `runtime.qwen3_gguf` as `qwen3_gguf.<name>` (never a `from` import), so a
test replaces one of its functions on `runtime.qwen3_gguf`. A consumer writes
`hardware.memory_snapshot(...)`, never `from .hardware import memory_snapshot`; tests patch the
OWNER module, never the package (a re-export is a separate binding).

### Package surface
- The re-export block is load-bearing: a deleted declaration is deleted from it in the same change.
- One logger tree: every module defines `log = logging.getLogger(__name__)`; `__init__.py` defines
  the parent, which is what makes `assertLogs(svc.log)` capture the submodules' records.

## Editing map
- Request params, clamps, region limits, step ids, retired-field refusals, `whole_region`:
  `params.py` (keep in sync with `ipc/PROTOCOL.md` §5.4; the wire's one `applied` flag and four
  step keys are matched by name on the Rust side — never rename one side alone).
- Step keys of an answer, FLUX.2's binding of the two-handle rule, the offline forecast: `memory.py`;
  the rule itself (ceilings, caps, the profiles composition): `../../runtime/large_models/paired.py`.
  Never add a second forecast: `large_model_profiles` and `forecast_memory` plan through the
  manager's planner.
- What the manager knows of a component (files, keys, blocks, dtype, fp8, a phase's work, a decode
  fallback, a pre-admission refusal, the formats): `large_model.py`; the BFL key rule:
  `conversion.py`. How a component is READ: `../../runtime/large_models/loader.py` over
  `../../runtime/safetensors_stream.py` (model-agnostic: never special-case FLUX.2 there).
- LoRA files, key mapping, side-path arithmetic: `lora.py`; where it joins the spec: `large_model.py`.
- Qwen3 GGUF names and the GGUF encoder refusals' wording: `../../runtime/qwen3_gguf.py` (shared with
  FLUX.3; `test_runtime_extraction.py` pins the wording); the encoder's formats and D8:
  `large_model.py`.
- Where a component or a GGUF config is looked for, the variant rule, the encoder depth and RoPE
  normalization, `is_distilled`, the VAE tiling threshold: `components.py`. The transformer-config
  "not found" text lists the probed directories through the same `component_probe_order`.
- What happens to `guidance_scale` on a distilled checkpoint: `service._effective_guidance_scale`
  only. The encoder dtype: `params.text_encoder_dtype_name`.
- Run order, warm-up, response shape, an action: `service.py` (`_run_locked`,
  `_load_pipeline_locked`, `_denoise`, `_encode_prompts_locked`, `_component_action_locked`); what
  a phase DOES with the modules: `pipeline.py`. The tokenizer / scheduler:
  `_ensure_tokenizer_locked` / `_ensure_scheduler_locked` (never a second read).
- What "tiling" means: `components.vae_tile_threshold_pixels`, `large_model._decode_work` /
  `tiling_engages`, `pipeline._vae_tiling_engages` / `_lowered_vae_tile_thresholds` (never move one
  of the two tile thresholds alone).
- Component residency and buttons: `pipeline.residency_of`, `_component_actions`,
  `service._components_locked` / `_components_residency_nowait`; keep the literals in step with
  `dev-docs/flux2_component_residency.md` and `ipc/PROTOCOL.md` §5.4.
- Prompt phase: `_prompt_embeds_locked` / `_encode_prompts_locked` / `_encode_prompt_phase` and
  `_prompt_plan`; the library: `service.prompt_cache_*` over `../../runtime/prompt_cache_service.py`
  and `../../runtime/prompt_library.py`; FLUX.2's ids, identity (keep it metadata-only), width
  filter and v1 migration: `prompt_cache.py`; an ABSENT encoder: `text_encoder_available` /
  `require_text_encoder`.
- The marks reference: `_split_request_blob` in `../../ipc/handlers/flux2_klein.py` (wire split),
  `service.inpaint_image_bytes` (decode, size check), `_denoise` (`image_reference`), and the
  reference term of the denoise work in `large_model.py`.
- `text_attention_in_mask`: `attention.py` (keep `text_attention_mask_bytes` the ONE formula; after
  a diffusers upgrade `RealTransformerLayoutTests` proves the layout still holds).
- Load progress bar: `progress.LoadFrames` and `service._load_frames`; the step numbers must not move.
- Post-processing (dilation, colour match, composite) is not here: `crates/ms-region-postprocess`;
  the wire codecs are `../region_imaging.py`.
- A declaration other modules or the tests must see: add it to its module AND to `__init__.py`'s
  re-export block.
