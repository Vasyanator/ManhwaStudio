# Module: modules/ai_backend/inpaint/fibo2_edit

## Purpose
Fibo 2.0 Edit Turbo (Bria, 8.2B single-stream DiT) for the Python AI backend: one region of a page
plus a plain instruction becomes one edited region, in 4 Euler steps without CFG. The DiT file is
Comfy's BF16 export or a GGUF of the same keys; the AE is the FLUX.2 family's
(`../edit_engine/flux2_autoencoder.py`, the file FLUX.3 uses too); the text encoder is the stock
Qwen3-VL-4B, all 36 layers.

**Integration boundary.** `server.py` builds `service.Fibo2EditService` as `AppState.fibo2_edit` and the
`large_models.profiles` adapter `fibo2_edit`; `ipc/handlers/fibo2_edit.py` calls `region.edit_region_bytes`.
Refusal wording is the wire's; `ipc/PROTOCOL.md` "Fibo 2.0 Edit Turbo" is the contract.

**What it is good at** (stage 0, real comic regions, two seeds): inserting an object at an exact place and working
on flat areas. It is not a cleaner of text over art: the grey hides what was there, so the model invents content on
some seeds (picture frame, clock, cabinets, new figures). Qwen with its ring is the cleaning route.

Out of scope: the CFG path and its null caption, the VGL JSON caption form, text images, the
prompt enhancer of the `_pe` workflow, the int8 file (Comfy's own format), batches.

## Architecture
One-directional layering; a module imports only from modules on lines above it, `../edit_engine/` and
`../../runtime/`:

```
config    (torch-free; runtime.encoder_truncation, safetensors_stream, ../edit_engine/gguf_dit; gguf lazily)
dit       (torch; ../edit_engine/dit_math, gguf_dit; runtime.gguf_layers lazily)
text_encoder (torch-free at import; config, runtime.qwen3vl_encoder; torch, transformers, PIL lazily)
params    (torch-free; ../edit_engine/run_options)
wire      (torch-free; config, params, ../edit_engine/wire_fields)
large_model (torch-free at import; config, text_encoder, ../edit_engine, runtime; `dit` lazily)
service   (torch-free at import; large_model, params, wire, text_encoder, ../edit_engine/vl_service; `dit`, torch lazily)
region    (service, wire, ../edit_engine/region_host, ../region_imaging; numpy, PIL lazily)
__init__  (docstring only, no torch)
```

One run, in phase order (`edit_engine.vl_service._generate_locked`; this package holds what happens
inside `encode`, `ref_encode`, `denoise` and `decode`); the phase names are `edit_engine.phases`':

| Phase | Handle | Work |
|---|---|---|
| `dit_load`, `ae_load`, `dit_offload` | pipeline | read and place DiT + AE for the first phase |
| `encoder_load`, `encode`, `encoder_release` | encoder | `text_encoder.encode` (with the region, or the prompt alone when `region_to_encoder` is off), bundles to the host; `cached` and no session on a cache hit |
| `ref_encode` | pipeline | AE encode of the source, tokens `[N, 128]` |
| `dit_restore`, `denoise` | pipeline | `euler_flow_match` over `time_shift_sigmas(4, SCHEDULE_MU)`, starting noise from a CPU generator |
| `dit_offload_decode`, `decode` | pipeline | AE decode, float32 |

Forward order of `Fibo2Dit`, one `forward` per listed block:
1. Time conditioning: noisy `t(sigma * 1000)`, clean `t(0)`.
2. `x_embedder` over image, then reference tokens.
3. `noise_refiner.*`: image noisy, references clean; every token noisy without references.
4. `perceiver.layers.*`: gist tokens from bundle 0, their count from the text length.
5. `layers.*` over gist, image, references; gist and references clean; injection blocks read their
   own bundle, in order.
6. `final_layer` over the image tokens only, noisy condition.

## Files and submodules
- `config.py`: reference constants, `Fibo2DitConfig`, `logical_shapes` (spans -> torch shapes, undoing a
  quantized span's `bytes_per_row`), `dit_config_from_keys`, `gist_count`, `dit_block_of`,
  `dit_block_order`.
- `dit.py`: `Fibo2Dit`, its modules, `TokenModulation`, `plane_ids`, `build_dit_meta`.
- `text_encoder.py`: the prompt bytes (`edit_prompt`, `chat_text`), what the tower sees (`vision_size`,
  `vision_image`), the processor call (`load_processor`, `prepare_batch` -> `EncoderBatch`), the bundles
  (`bundle_states`, `encode` -> `EncodedBundles`), `image_digest`.
- `params.py`: `Fibo2Options`, `Fibo2Request`.
- `wire.py`: the one `params` mapping, `edit_engine.wire_fields`' object bound to this model:
  `normalize_fibo2_params` (run, forecast), `normalize_fibo2_status_params` (partial), `REGION_RULE`, `FIELDS`.
- `large_model.py`: `MODEL` (`edit_engine.vl_model.VlEditModel`: registrations, keys, files, rows), the DiT and
  AE components, the DiT header check, `request_shape` and the work of each phase.
- `service.py`: `Fibo2EditService`, `edit_engine.vl_service.VlEditService` with this model's seams.
- `region.py`: `grey_out`, `edit_region_bytes`, the answer.
- `test_wire.py`, `test_large_model.py`, `test_service.py`, `test_region.py`: no weights, no GPU, over
  `_service_test_fixtures.ServiceRig`: the real manager and service with stand-in models on the CPU, whose
  files are real safetensors. Phase order, cache, refusals, failure paths, cancel, lock order, forecast, status.
- `test_config.py`, `test_dit.py`: no weights, no GPU. `test_dit.py` holds the conformance run, the meta
  build over the recorded headers and the GGUF twin.
- `test_text_encoder.py`: no weights, no GPU: prompt bytes (with and without the image), sizes against PIL and
  `smart_resize`, the batch with and without pixels, bundle math, the encoder fixture, the `vl` and `vl_gguf`
  twins, the `text` and `text_gguf` builds against the VL build on a text-only prompt. Under `MS_FIBO_QWEN_DIR`, the official processor against
  Bria's pixels; with `MS_FIBO_QWEN_ENCODE=1` too, the real encoder through both builds on the CPU (minutes).
- `test_real_headers.py`: the real files under `MS_FIBO_QWEN_DIR` (the `side_models` directory): whole
  header check of bf16, Q4_K_M and Q8_0, the padding bytes, Q8_0 rows against bf16. Skips otherwise.
  Run: `venv/bin/python -m pytest modules/ai_backend/inpaint/fibo2_edit -q`.
- `fixtures/fibo2_dit_conformance.json`, `fixtures/fibo2_encoder_conformance.json`: recorded reference
  answers, written only by `tools/make_edit_model_fixtures.py`.
- `fixtures/fibo2_headers.json`: names, torch shapes and type ids of the six real DiT files
  (bf16, Q3_K_M, Q4_K_M, Q5_K_M, Q6_K, Q8_0), no tensor data; re-record only from those files.

## Contracts and invariants

### Attribution
`dit.py` is ported from ComfyUI 0.43.0 `comfy/ldm/fibo2/model.py` and `comfy/ldm/lumina/model.py`
(GPL-3.0, module tree and file keys) and diffusers 0.42.1
`models/transformers/transformer_bria_fibo2.py` (Apache-2.0, `../edit_engine/LICENSE`; the conformance
reference), both of Bria's Fibo 2.0. `config.py` mirrors their constants. The rope and norm helpers
are `../edit_engine/dit_math.py`'s, under its own attribution. `dit.py`'s header lists "Modified:";
keep it current. `text_encoder.py` is ported from diffusers 0.42.1 `pipelines/bria_fibo2/` (Apache-2.0), its
header lists "Modified:" the same way. The weights are CC BY-NC 4.0, © BRIA AI, and are never bundled.

### Comfy's key layout
A GGUF of this model cannot take diffusers' layout: `w2` is block-quantized along 9728 columns, and
`qkv` / `w13` are single quantized tensors. Module names equal the file keys, every `nn.Linear` weight is
one file tensor. Only `*.attention` is fused to `qkv` + `out` + `q_norm` + `k_norm`; `*.cross_attention`
and `perceiver.layers.*.self_attention` keep `to_q` + `to_out` + `norm_q` + `norm_k`, with `to_kv`.
The hidden width 9536 of the reference is zero padded to 9728 in `w13` (per half, rows) and `w2`
(columns); `test_real_headers.py` confirms the zeros. Diffusers' key names exist only in `test_dit.py`.

### Reference parity (kept because they change the output)
- RMS norms: eps 1e-5, the query and key norms included; the variance in float32 whatever the input
  dtype; the final LayerNorm is non-affine with eps 1e-6.
- Rope: axes (32, 48, 48), theta 256, ids (plane, row, column), rotation of `q` and `k` only, after the
  norm, in float32. Gist planes `1..n`, image `max_gist + 1` whatever the gist count, reference `k`
  after it, each with its own rows and columns.
- Gist count from the FULL encoder length, image tokens included.
- Token order gist, image, references. Modulation `scale = 1 + mod`, `gate = tanh`; one `adaLN` per
  block; a cross-attention gate is a learned scalar, unmodulated.
- `w13` runs whole, then splits, its first half the gate: a block's quantized tensor is
  dequantized once per forward.

### Conformance
The tiny recorded model (rope axes (4, 6, 6), time hidden 16, hence config fields, not constants)
agrees with diffusers within `test_dit.CONFORMANCE_TOLERANCE` in float32 on the CPU. The distance is the
torch build, measured: 6e-7 in the recording build (2.12.0+cpu), 1.4e-5 in the project's. A GGUF model
answers exactly its bf16 twin holding the dequantized weights.

### Encoder
Stock Qwen3-VL-4B over `EncoderBuild.VL` or `qwen3vl_mmproj.build_vl_gguf_meta`, all 36 layers: the 36th
only keeps `hidden_states[35]` un-normed. The tap is `config.TEXT_ENCODER_OUT_LAYERS`, 15 distinct layers
into six bundles; each layer goes to unit RMS per token in float32, the bundle is bf16.
- `region_to_encoder` (wire, default on; the model has no references, so it is the one switch) decides
  whether the tower sees the region, with the mask already greyed out. On is how the model was trained.
  Off: the prompt has no `image` field, the batch no pixels, and the encoder is the text build
  (`EncoderBuild.TEXT` over the shards, or the GGUF text half alone: no mmproj is required or read; the
  `fibo2_edit_text_encoder.text` / `.text_gguf` registrations, key `|text`). The region then reaches the
  model through the AE alone, outside its training; the DiT has no vision input either way. The answer's
  `applied.encoder_mode` says which build ran (`vl` / `text`).
- The prompt is `{"image":"<marker>","edit_instruction":"..."}`, or `{"edit_instruction":"..."}` without
  the region, compact, `ensure_ascii=False`, in a raw chat turn with no chat template and no padding. The
  zero-image shape follows the reference's one-key-per-image rule and is not verified against the upstream
  pipeline. `instruction` is plain text; a vision token in it is refused, a sequence over `MAX_TOKENS` is
  refused, never truncated.
- `vision_image` does the reference's PIL thumbnail and bicubic resize itself, so the official fast
  processor gets a size it keeps; the batch then equals Bria's slow chain within 6e-8. Size bounds are
  passed per call as a fresh dict: the processor pops them, and the stock ones would upscale a small region.
- `vision_size` is the one answer to "what does the tower see", for the batch and for the forecast; its
  rounding mirrors `Image.thumbnail` and `smart_resize`, which the tests pin. 768 px is 576 image tokens.
- `encode` leaves the bundles on the run device; whoever keeps them past the session moves them to the host
  (`EncodeCache` holds host tensors). `image_digest` hashes size, mode and pixels
  (`edit_engine.encode_cache.pixel_digest`).
- The tower is one non-block weight (`edit_engine.vl_model.encoder_block_of` answers `None` for `visual.*`): the model runs it
  whole, before the first layer. Floats fill as bf16 (`spec_parts.encoder_component`).

Measured on the real weights (a 768 px image, a short instruction, 608 tokens, 6 CPU threads, the machine not
idle): bf16 36 s, Q4_K_M + mmproj-BF16 41 to 50 s; the tower alone 29 s at 768 px, 6.5 s at 512, 0.5 s at 256.
Q4_K_M against bf16: bundle correlation 0.978 to 0.990.

### Mask
`region.grey_out`: a pixel at >= 128 becomes (128, 128, 128) (`config.MASK_GREY`) before the AE and the
tower, read from the mask's own values, since `decode_mask` binarizes at non-zero. That is all the model
knows of the mask: nothing confines the edit, so the answer differs outside the mask too, and the client's
composite is the only guarantee of an untouched page. `whole_region` shows the source unchanged. A mask
with nothing at >= 128 is refused.

Stage 0 on the prompt: the instruction states the final state with no location word. "in the masked region" drew a
literal mask, then a face, and cabinets on the text case; "in the grey area" adds nothing; longer defaults did not
stop an invention, which is seed-bound. Grey-out stays the default: a `whole_region` answer recoloured a whole
webtoon frame (raw difference 60.5) and kept the text.

### Schedule
`SCHEDULE_MU` stays 1.15 on the native frame. Stage 0: dynamic mu (0.63 at 512², 0.847 at 768²) showed no visible
gain and slightly more drift outside the mask; upscaling to 1 MP and back halved the raw drift outside, which the
composite throws away anyway, kept the inventions and cost 3x. Warm, per run: 512² 4.2 s, 624² 5.5 s, 768² 7.5 s,
1024² 13 s.

### Formats and refusals
- `bf16` is one safetensors file in `diffusion_models/`, every other id a GGUF: `DitFile.is_gguf` reads the
  id, `gguf_dit.dit_layout` proves the container. The file's header is checked before each admission.
- A GGUF encoder is a text half plus its mmproj; the mmproj is required by the wire and by `EditOptions`
  while `region_to_encoder` is on, and optional (never read) while it is off. The selected encoder is checked
  on EVERY run, a cache hit included (`VlEditModel.require_encoder`), so with the switch on a missing mmproj
  is refused by name before any admission and shows as `available: false` in `.status` (which reads the
  switch as sent).
- Nothing refuses on a missing calibration: the tables' catch-all entries answer, the forecast is marked
  an estimate (`forecast_calibrated` false).

### Encode cache
`edit_engine.encode_cache`, under the service lock. The key is the encoder's id and path, its files, the
switch's tag, `image_digest` of the region when the tower sees it (none otherwise: another region then hits),
and the instruction; the seed is not in it, so the N variants of one frame encode once. A hit opens no encoder session (`served_steps_locked`, `action` `cached`) and is not forecast.
The processor call runs before the admissions, on a miss only: a prompt over `MAX_TOKENS` costs no load. The
`encode` phase moves the bundles to the host itself, so no tensor outlives it on the device. `unload` keeps
the cache (megabytes).

### Forecast
`request_shape` lists the region as the one reference; a shape with more is refused. Encode work:
`tokens` = prompt bound + image tokens (at most `MAX_TOKENS`), `pixels` = what the tower sees, `variant` `vl` /
`vl_gguf`; with `region_to_encoder` off no image tokens, `pixels` 0, `variant` `text` / `text_gguf` (no
calibration row: the catch-all answers, marked an estimate). The prompt bound is measured with the image
field, so it bounds both prompts. Denoise tokens: image + source + gist (`gist_count` of the encoder tokens), `passes` 4; the text
runs only in the cross attention. An upper bound of the prompt's tokens is its UTF-8 bytes in the wrapper. The
encoder is counted while the selected encoder is installed or resident.

Measured on the real weights (gfx1201, 1024x1024, Q4_K_M DiT + Q4_K_M encoder + mmproj-BF16, «Авто» to
max / keep): cold 129 s (DiT read 51 s, encoder read 22 s, encode 29 s, AE encode 8 s, 2.75 s per step, decode
1 s); a variant 12.8 s. Peak VRAM in use 14.8 GB, and 17.2 GB with the encoder left on the card, against an
uncalibrated forecast of 11 GiB; peak RSS 3.6 GB. bf16 DiT + bf16 encoder: cold 163 s (DiT read 71 s, encoder
read 45 s, encode 13 s, 2.3 s per step); a variant 10.8 s; peak VRAM 27.2 GB, 30.9 GB with the encoder left on
the card; peak RSS 4.3 GB.

### Deliberate deviations
- Tokens are unbatched: one run is one image, and a tensor `[L, C]` is what the AE and the
  encoder hand over. A padded batch of the reference, with its masks and moved gist, does not exist.
- Default SDPA, out-of-place residuals, no attention mask: Comfy's in-place memory work is not
  ported. Measure before adding it.

### Header checks
`dit_config_from_keys` proves the dimensions; `build_dit_meta` adds the whole key set, every shape and the
quantized types against the built model, also for a safetensors file, whose spans are all plain.
`general.architecture = flux` in these GGUFs is a converter label: nothing reads it. Rope axes cannot
be proved by a shape; a real file uses `ROPE_AXES`, whose sum is the head width that is checked.

### Import cost
`config.py`, `text_encoder.py` and the package never import torch at import time; `dit.py` does, so a
torch-free module imports it inside a function. `logical_shapes` imports `gguf` when called.

## Editing map
- A constant of the model, the encoder tap, the Turbo schedule: `config.py`.
- A wire field or the frame rule: `wire.py`, `ipc/PROTOCOL.md`, and the Rust descriptor's mirror.
- The mask rule or the answer: `region.py`.
- Run order, the cache, what is refused before the admissions: `../edit_engine/vl_service.py`.
- What a phase does: `service.py`.
- The forecast's work, the DiT and AE components: `large_model.py`. The package's layout: `MODEL` there, then
  `../edit_engine/vl_model.py`.
- The prompt, the tower's input, the processor bounds, the bundle math: `text_encoder.py`.
- What a header must prove: `dit_config_from_keys`; what the file must hold beyond that: the module tree
  in `dit.py`, read by `build_dit_meta`.
- The stream order, modulation and rope planes: `Fibo2Dit.forward`, `Fibo2DitConfig.image_plane`.
- Block order or a new block type: `dit_block_of` / `dit_block_order` must follow the forward
  (`test_the_block_order_is_the_order_blocks_run_in`).
- Rope or norm math shared with other models: `../edit_engine/dit_math.py`, never a parameter that
  changes its defaults.
