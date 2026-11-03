# Module: modules/ai_backend/inpaint/qwen_image21

## Purpose
Qwen Image 2.1 Turbo for the region editor: an instruction plus reference images -> image, 8 fixed
DiT passes, no guidance. Beside `flux3_klein/`, on the shared `edit_engine/` and `runtime/large_models/`.
Turbo only: no base-model schedule, no enhancer, no LoRA.

**Integration boundary.** `server.py` builds `service.Qwen21EditService` as `AppState.qwen_image21` and the
`large_models.profiles` adapter `qwen_image21`; `ipc/handlers/qwen_image21.py` calls `region.edit_region_bytes`.
Refusal wording is the wire's; `ipc/PROTOCOL.md` "Qwen Image 2.1 Turbo" is the contract.

## Architecture
Dependency direction (downwards): `dit` -> `kv_cache`, `config` -> `../edit_engine/` -> `../../runtime/`.

```
config      (torch-free) sigma table, DitConfig, TokenLayout, DiT key rules
kv_cache    (torch-free at import) kv_host_bytes, KvStore
dit         (torch) QwenImage21Dit, QwenBlock, header checks, meta build, convert
text_encoder (torch-free at import) prompt template, batch, encode, extra_reference_size
vae         (torch) QwenVae, config, meta build, cast
params      (torch-free; ../edit_engine/run_options) Qwen21Options, Qwen21Request
wire        (torch-free; params, ../edit_engine/wire_fields) the one wire mapping, the frame rule
large_model (torch-free at import; config, kv_cache, params, text_encoder, ../edit_engine; dit, vae lazily)
service     (torch-free at import; large_model, params, wire, text_encoder, ../edit_engine/vl_service; dit, torch lazily)
region      (service, wire, ../edit_engine/region_host, ../region_imaging; numpy, PIL lazily)
```

One run, in phase order (`edit_engine.vl_service._generate_locked`):

| Phase | Handle | Work |
|---|---|---|
| `dit_load`, `ae_load`, `dit_offload` | pipeline | read and place DiT + VAE for the first phase |
| `encoder_load`, `encode`, `encoder_release` | encoder | `text_encoder.encode` over the images the switches send to the tower (all by default, maybe none), the text to the host; `cached` and no session on a cache hit |
| `ref_encode` | pipeline | VAE encode of each image, packed tokens to the host |
| `dit_restore`, `denoise` | pipeline | `euler_flow_match` over `SAMPLE_SIGMAS`, the store built here |
| `dit_offload_decode`, `decode` | pipeline | VAE decode, float32 |

A pass, in order: the shared time embedding and modulation (two rows: sampled `t` for the target,
`t = 0` for the prefix); rope from the positions; the prefix tokens (skipped on a cached pass);
blocks 0..31; `norm_out`, `proj_out` on the target.

## Files and submodules
- `config.py`: `SAMPLE_SIGMAS`, `PASSES`, `SLOT_TOKENS`, `DIT_KEY_PREFIX`, `DitConfig` / `DIT_CONFIG`,
  `TokenLayout` (`from_slots`, `with_slotless`, `ref_slots`), and the `ComponentSpec` pieces `dit_state_keys_of`, `dit_block_of`,
  `dit_device_itemsize`.
- `kv_cache.py`: `kv_host_bytes`, `KvStore`.
- `dit.py`: `QwenImage21Dit`, `QwenBlock`, `model_timestep`, `rope_positions`, `dit_expected_shapes`,
  `require_dit_spans`, `require_dit_file`, `build_dit_meta`, `convert_dit_tensor`.
- `text_encoder.py`: `prompt_text`, `vision_image`, `prepare_batch`, `encode` (`EncoderBatch`,
  `EncodedPrompt`), `extra_reference_size`, `image_digest`, `load_processor`.
- `vae.py`: `QwenVae`, `read_vae_config`, `build_vae_meta`, `vae_tensor_cast`.
- `params.py`: `Qwen21Options` (`kv_cache`), `Qwen21Request`, `MODEL_NAME`, `MAX_EXTRA_REFERENCES`.
- `wire.py`: `edit_engine.wire_fields`' object bound to this model: `normalize_qwen21_params`,
  `normalize_qwen21_status_params`, `REGION_RULE`, `FIELDS`.
- `large_model.py`: `MODEL` (`edit_engine.vl_model.VlEditModel`), the DiT and VAE components, `without_kv_cache`
  and its rung, `require_dit`, `request_shape`, `require_references`, `image_sizes`, `latent_grid`, the phase work.
- `service.py`: `Qwen21EditService` (the seams of `VlEditService`, the admission retry), `Qwen21Canceled`.
- `region.py`: `edit_region_bytes`, `draw_mask_ring`.
- `_service_test_fixtures.py`: `ServiceRig`, the real manager and service over stand-in models on the CPU.
- `test_wire.py`, `test_large_model.py`, `test_service.py`, `test_region.py`: no weights, no GPU, over that rig.
- `fixtures/qwen_dit_conformance.json`: recorded diffusers 0.42.1 outputs of a tiny seeded model
  (`tools/make_edit_model_fixtures.py`). `fixtures/qwen_headers.json`: the DiT headers of the real
  files, no tensor data.
- `test_dit.py`: conformance, KV behaviour, the block-causal rule, the real residency hooks, the GGUF
  twin, the recorded headers. `test_kv_cache.py`, `test_config.py`: units.
- `test_text_encoder.py`: `fixtures/qwen3vl_encoder_conformance.json` on the pinned transformers, the
  template, a real processor over a tiny tokenizer, both encoder builds, the size rule.
- `test_real_headers_dit.py`: opt-in, real file headers (`MS_FIBO_QWEN_DIR` = `side_models`).

## Contracts and invariants

### Attribution
`text_encoder.py` is ported from diffusers 0.42.1 `pipeline_qwenimage21.py`, same licence. `dit.py` is
ported from huggingface/diffusers 0.42.1 `transformer_qwenimage21.py` (Apache-2.0,
Copyright 2026 Qwen-Image Team, The HuggingFace Team; licence text: `../edit_engine/LICENSE`), with
the prefix / target split and `gate_up` from ComfyUI `comfy/ldm/qwen_image21/model.py` (GPL-3.0). The
header lists "Modified:"; keep it current. The model itself is under the Qwen Research License
(research or evaluation only); no weight is stored here.

### Output parity
Every line of `dit.py` changes model output. The reference is diffusers in float32, conformance
tolerance `1e-5` (`test_dit.py` says why not 0). On/off of the KV cache give the same velocity within
rounding; a run still fixes one setting.
- fp32 regardless of the run dtype: rope (its own `_rope_axis`, because `dit_math.rope_embed` computes
  in fp64 and the reference does not), RMS norms, the timestep sinusoid. Everything else: bf16.
- `sigma` of `forward` is a `model_timestep`: the pipeline rounds `t * 1000` in the run dtype first.
- A target must have the size of the first reference; that is the caller's rule.

### One block forward
Prefix and target run inside ONE `QwenBlock.forward`, a single pre / post hook pair. A second call
would re-enter `runtime/large_models/hooks.py`, whose `_prefetch_after` runs in the post-hook, so the
next block would be fetched between the two halves. `test_dit.ResidencyTests` proves it on HOST and
DISK blocks: one visit per block per pass, and K/V touched only with that block attached.

### KV cache
- Key: nothing but the prefix, so a store is valid for one (prompt, references, layout) and one run.
- On the host: `KvStore.write` copies down, `read` moves one block's pair up inside its forward, so
  device memory holds at most one pair (15% of a bf16 block at 1024²).
- Accounting: `PhaseWork.extra_host_bytes = kv_host_bytes(prefix_tokens, blocks=, dim=)`, on the phase
  that holds it (denoise) only. The phase function builds the store, so a degrade retry rebuilds it.
- Off: `large_model.without_kv_cache`, the only way. A run has it on; `Qwen21Options.kv_cache` is no wire
  field. Two paths turn it off, both reported through `degraded` / `degrade_reason`: the fallback rung
  `kv_cache_off` of the denoise (a device failure, `_tighter` having refused; a host failure after the RAM
  steps, which the rung declares with `on_host_failure`), and one more admission after a `LargeModelRefused` on `host` (`service._admit_locked`, also when the encoder's admission
  is the refused one: the pipeline's reservation is what shrinks).
- A forecast models that retry (`service._plan_pair`): `large_models.profiles` answers what a run would do.
- Shape `(B, heads, tokens, head width)`; diffusers stores `(B, tokens, heads, head width)`.

### Mask and references
The model has no mask input, so `region.py` validates the mask (non-empty, solid under `whole_region`) and, unless
`whole_region`, draws it: `draw_mask_ring`, red (255,0,0) around the mask's bounding box on `<image1>`, on top of
any marks the client baked. Before the request is built, so the VAE, the tower and the encode cache's digest all
read the ringed image, and another ring is another encode. The ring is drawn whatever `region_to_encoder` says:
the VAE sees it either way; off, the tower and the key do not. Stroke `max(2, round(4 * s))`, outer edge
`max(3, round(6 * s))` px from the box, `s = max(w, h) / 1024`: the stroke lies wholly outside the box, for any mask
shape. Clamped to the frame: a side wholly outside is not drawn, and when no side fits the run is a whole-region
one. The prompt names it «the red rectangle» and asks to remove it. The answer stays RAW and may keep the ring;
the client's composite takes pixels only inside the mask, so it never reaches the page, and it is the only
guarantee of an untouched outside. `draw_mask_ring` is the one owner of the ring's geometry: the answer's `ring_box`
(outer box clamped to the frame, ends exclusive, `null` when nothing was drawn) is what the client knows of it, and
it widens its colour-match sample mask by that box. Extra references follow the region, resized by `service._images` with
`extra_reference_size` and Lanczos (`VaeImageProcessor`'s default) for both encoders; the forecast applies the
same rule to the sizes in `RequestShape.references`. A reference the rule cannot size is refused by name
before any load.

### Encode cache
`edit_engine.encode_cache`, as Fibo's: a hit opens no encoder session, and the key holds the switches' tag and
`image_digest` of every image the tower sees, in run order (an image it does not see may change and still hit).
The KV store is not cached: a served prompt still fills its own on pass 1.

### Autoencoder
`vae/config.json` is part of the AE (`ae_files`): its statistics and dimensions are never typed here. It runs
float32 (`AE_DTYPE`), a model fact the answer reports. Tokens are `[z, h, w]` flattened row by row, as the
pipeline's `_pack_latents`.

### Token layout
`text` is the encoder output with its vision slots. `TokenLayout` says where they are, and each 4
latent tokens of a reference replace one slot; the encoder's slot tokens are dropped, so they cost no
`txt_in`. Reference boundaries come from the grids, never from runs of slots.
- An image the encoder did not see (`region_to_encoder` / `references_to_encoder` off) has no slot. It still
  joins the prefix with no text run of its own, inserted at an encoder token (`TokenLayout.with_slotless`;
  `slotless` lists them, `ref_slots` is 0 for them). `service._layout` places it INSIDE the user's turn
  (`EncodedPrompt.user_span`, found by tokenizing the template's head and tail): before the first seen image
  at the start of the turn, after it at the end of the instruction, so the reference latents reach the DiT in
  run order. Never after the whole turn (ComfyUI's mechanical fallback): measured on the real weights
  (Q4_K_M, 1024², seed 7), that answers a blurry blob with nothing in the encoder, a blank or a pasted
  reference in the partial modes; inside the turn every mode answers a sharp image. The checkpoint was not
  trained on slotless images either way. With every image seen it is the plain `from_slots` layout.

### Encoder
- Input to the DiT: the raw output of decoder layer 35 (`runtime.qwen3vl_encoder.forward_raw_last_layer`),
  bf16, no padding, 14 system tokens dropped. `hidden_states[-1]` is the normed output on transformers
  4.57 and would be silently wrong, and no hidden state is collected: 37 of them at this sequence length
  are held to the end of a forward for nothing.
- Every image goes through the VAE at one size, multiples of 32, region first; the vision tower sees the
  same pixels of the images the switches choose (`region_to_encoder`, `references_to_encoder`, both default
  on, the trained layout), numbered `<image1>`.. in run order. The processor runs with `do_resize=False`;
  `prepare_batch` refuses any grid that is not `size / 16`. With no image for the tower the prompt has no
  image block, the batch no pixels, and the encoder is the text build (below).
- Images reach the tower flattened over white (`vision_image`), the VAE with alpha.
- `EncodedPrompt.slot_mask` covers `text` token for token and goes to `TokenLayout.from_slots`.
- `extra_reference_size` is the one size rule of extra references; the run and the forecast both
  call it. A side that rounds below 32 is refused, since the rule never upscales.
- A build is `build_meta(EncoderBuild.VL, keep_layers=ENCODER_KEEP_LAYERS)` or
  `build_vl_gguf_meta` (text GGUF + mmproj); the fill casts floats to bf16, `visual.*` is non-block.
  Without an image for the tower: `EncoderBuild.TEXT` or `build_gguf_text_meta` (no mmproj required or
  read), registered as `qwen_image21_text_encoder.text` / `.text_gguf`, residency key `|text`; `encode`
  then marks no slot (a text config has no `image_token_id`) and `applied.encoder_mode` is `text`.
  The default prompt names «the red rectangle», which a tower that does not see the region cannot ground.

### Checkpoint names and shapes
The module's keys are Comfy's. A GGUF prefixes them with `model.diffusion_model.`, removed by
`dit_state_keys_of` / `convert_dit_tensor`. A checkpoint with diffusers' `gate_layer` + `proj` is not a
source: only the fixture test converts them (gate rows first). A file is gated on key set and shapes
(`require_dit_file`, before any load), never on `general.architecture`.

### Measured
On the real weights, gfx1201, 1024x1024, one region, no reference, «Авто» to max / keep:
- Q4_K_M DiT + Q4_K_M encoder + mmproj-BF16: cold 154 s (DiT read 18 s, VAE 4 s, encoder read 28 s, encode 21 s,
  VAE encode 10 s, 1.5 s per pass, VAE decode 60 s: the VAE's two figures are the driver's first-ever kernel build,
  0.2 s and 0.3 s afterwards, in later processes too); a variant 13 s. Peak VRAM in use 27.6 GB, 19.3 GB for a
  variant, against an uncalibrated forecast of 16 GiB per handle; peak RSS 5.9 GB.
- bf16 DiT + bf16 encoder: cold 220 s (DiT read 93 s, encoder read 96 s, encode 13 s, 1.1 s per pass); peak VRAM
  24.7 GB, peak RSS 16.5 GB (beside the 15.6 GB DiT, 31 of the encoder's 36 blocks juggle from RAM).
- KV store 2.02 GiB (text 46 + 4096 reference tokens), exactly `kv_host_bytes`.

Stage 0 on real comic regions (Q4_K_M, 1024², two seeds, three cases):
- The ring hit the place in 6 of 6 runs and kept the other SFX; words alone missed it on both seeds of the object
  case, and the composite then dropped the answer; the mask as `<image2>` also hit 6 of 6, but wiped another SFX and
  took a reference slot. `draw_mask_ring` draws what ran there: 4 px wide, outer edge 6 px from the box. Irregular
  masks were not run.
- Text removal was clean at 512², 1024² and 1536x1024 (warm 7 s, 14 s, 22 s): the extra pixels bought nothing visible.
  The first 1536x1024 run hit two device OOMs (a 16.3 GB allocation), degraded and took 139 s. The VAE has no tiling,
  so the area cap is 2 MP instead of the model's 2752x1536 preset.
- The frame shifted by 1-3 px in 3 of 29 runs, which leaves a ghost seam in the composite, and the raw drift outside
  the mask is the largest of the three models (14-19), so the composite is mandatory.

## Editing map
- Schedule, slots, structure defaults, key rules: `config.py`.
- KV size or where K/V live: `kv_cache.py`, and the forecast term in `large_model._denoise_work`.
- A wire field or the frame rule: `wire.py`, `ipc/PROTOCOL.md`, and the Rust descriptor's mirror.
- What a phase does, how the KV cache goes off at an admission: `service.py`. Run order: `../edit_engine/vl_service.py`.
- The forecast's work: `large_model.py`. The answer, the mask check or the ring: `region.py`; the prompt teaching the
  ring: the Rust descriptor's `default_prompt` and the hints.
- Block math, attention, rope, modulation: `dit.py`, then re-run conformance; a fixture change needs
  `tools/make_edit_model_fixtures.py` in its scratch venv.
- Template, sizes, what the DiT receives from the encoder: `text_encoder.py`.
- A new DiT file format: `dit.py` `_PLAIN_TOKENS` / `gguf_dit.require_dit_keys`.
