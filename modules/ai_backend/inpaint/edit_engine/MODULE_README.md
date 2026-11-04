# Module: modules/ai_backend/inpaint/edit_engine

## Purpose
Model-neutral parts of the two-handle region-edit models, so that a model package (`flux3_klein/`
and the packages built beside it) reuses them without importing a sibling domain. A model package
imports from here; this package imports no model package.

**A new model is glue plus DiT plus pipeline.** Over a stock Qwen3-VL encoder it writes its DiT, its
encoder forward, its `FIELDS`, its spec work functions and the bodies of its phases (`vl_service`'s seams);
everything else (the wire object, frame rule, sources, encoder package and component, format rows, GGUF
header checks, the run order, admissions, failure path, health, `.status`, profiles, progress frames, the
answer, the IPC run / status / unload) is here. A model with its own encoder and prompt library (FLUX.3)
stays on `EditServiceCore` and writes `generate`, `_generate_locked` and `.status` itself.

## Architecture
Dependency direction (downwards): model packages -> `edit_engine` -> `../../runtime/`.

```
__init__            (torch-free; re-exports nothing)
phases, formats     (torch-free; stdlib only)
run_options         (torch-free; formats, runtime.large_models.tiers)
flow_match          (torch-free at import; torch lazily)
encode_cache        (torch-free; runtime.prompt_cache_service)
wire_fields         (torch-free; formats, run_options)
spec_parts          (torch-free; runtime.large_models.spec, formats)
service_core        (torch-free at import; phases, spec_parts, runtime.large_models, runtime.health_snapshot)
vl_model            (torch-free at import; formats, run_options, spec_parts, runtime.qwen3vl_encoder, qwen3vl_mmproj, qwen3_gguf)
vl_service          (torch-free at import; service_core, vl_model, wire_fields, encode_cache, flow_match)
region_host         (numpy / PIL lazily; phases, spec_parts, ../region_imaging)
gguf_dit            (torch through runtime.gguf_layers, lazily; formats, runtime.tensor_container)
dit_math            (torch)
image_tensors       (torch, numpy, PIL)
flux2_autoencoder   (torch; runtime.safetensors_stream)
```

## Files and submodules
- `flux2_autoencoder.py`: the 8x KL VAE + 2x2 patchify of the FLUX.2 family (`AeConfig`,
  `AutoEncoder`, `latent_ids`, `latent_shape`, `build_autoencoder_meta`, `ae_tensor_cast`, the
  standalone `load_autoencoder`). Module and parameter names are the BFL checkpoint keys.
- `dit_math.py`: `timestep_embedding`, `rope`, `rope_embed`, `rmsnorm_rope`, `TIMESTEP_DIM`.
- `image_tensors.py`: `to_tensor`, `to_pil` (RGB PIL image <-> `[3, H, W]` in [-1, 1]).
- `phases.py`: `Phase`, `PhaseObserver`, `observed` (observer exceptions propagate).
- `formats.py`: `FORMAT_ID_PATTERN`, `GgufDit` (`native_ids`: what a model with native exports
  reserves), `DitFile` (a DiT of either container at a client path, `is_gguf`), `EncoderSource`
  (`vision_path` = the mmproj file), `ENCODER_BF16`, `ENCODER_BF16_SOURCE`, `DIT_BF16`.
- `run_options.py`: `EncoderImages` (`any`, `effective`, `indices`, `tag`), `ENCODER_IMAGES_ALL`,
  `ENCODER_IMAGES_NONE`, `EditOptions` (a model subclasses it; `encoder_images` default ALL),
  `require_instruction`, `require_seed`, `MAX_SEED`.
- `wire_fields.py`: `enum_field`, `bool_field`, `int_field`, `candidates` -> `Candidate`, `absolute`,
  `selected`, `RegionRule` (`validate`), the «через энкодер» switches (`REGION_TO_ENCODER`,
  `REFERENCES_TO_ENCODER`, `ENCODER_IMAGE_FIELDS`, `encoder_images_field`), and the whole object of a VL
  model: `normalize_edit_params` -> `EditWireParams`, `normalize_edit_status_params` -> `EditStatusParams`
  (both take the model's `encoder_images_default` and whether it has `references`).
- `spec_parts.py`: the component and phase names, `FLOAT_TOKENS`, `encoder_component`, `ae_component`,
  `encoder_format_rows`.
- `gguf_dit.py`: `gguf_dit_layout`, `dit_layout`, `gguf_dit_quant_types`, `require_dit_keys`, `dit_refusal`.
- `region_host.py`: `progress_sinks` -> `ProgressSinks`, `progress_stages`, `file_label`,
  `file_component_id`, `PHASE_LABELS`, `FILE_COMPONENTS`, `decode_references`,
  `require_generated_size`, `edit_answer`, `record_scope` (the request's memory-record boundary,
  `run_report.RecordScope`, with the wire's `whole_region`; a model's `edit_region_bytes` opens it
  around the service call AND the answer).
- `service_core.py`: `EditServiceCore` (below; `memory_recorder` builds the run's
  `run_report.RunRecorder` and attaches it to the caller's scope before the admissions,
  `run_admitted_locked(recorder=)` begins it and takes its end readings; the scope finishes it), `EditPlan`,
  `HeldRun`, `Sessions`, `placement_of`, `target_of`, `holds`, `steps_info`.
- `vl_model.py`: `VlEditModel` (registrations, residency keys, the package's AE and encoder files,
  `require_encoder`, the format rows, the encoder component of each build, the specs), `EditModelOptions`,
  `VL_PAIR`, `encoder_block_of`, `text_encoder_block_of`, `encoder_variant`, `encoder_mode_of`,
  `compute_path`, `ENCODE_VARIANTS`.
- `vl_service.py`: `VlEditService` (`generate`, `_effective`, the phase skeleton, `.status`, profiles; its
  seams below), `VlPlan`, `VlHeldRun`, `EditResult`, `EditApplied`, `initial_noise`.
- `flow_match.py`: `euler_flow_match`, `time_shift_sigmas`, `StepCallback`: plain Euler flow match over
  a sigma list. FLUX.3 is a flow map and keeps its own sampler.
- `encode_cache.py`: `encode_key`, `pixel_digest`, `encoder_file_inputs`, `EncodeCache` (`ENTRIES`,
  `BYTES`), the encoder outputs of the last runs over `runtime.prompt_cache_service.EmbeddingMemory`.
- `test_*.py`: unit tests on the CPU, one per module. `dit_math` is tested through
  `flux3_klein/test_dit.py`, `image_tensors` through `flux3_klein/test_packing.py`; the FLUX.3 suite
  runs everything else over the real manager and pins the exact refusal texts and traces
  (`flux3_klein/test_refactor_goldens.py`). `vl_model`, `vl_service` and the whole-object readers also
  run in the Fibo and Qwen suites, the `vl_gguf` and `text_gguf` routes in `../test_vl_gguf_route.py`.
- `_service_test_fixtures.py`: `FakeProbes`, `Recorder`, `save_tensors`, shared by the VL models' rigs.
- `test_real_headers_ae.py`: opt-in header check of a real `ae.safetensors` (`MS_FLUX3_DIR`).

## Contracts and invariants

### Attribution
`flux2_autoencoder.py`, `dit_math.py` and `image_tensors.py` are ported from
black-forest-labs/flux-3-image-klein (commit e53f4ea, Apache-2.0; `LICENSE` here). Each header names
its source file and lists "Modified:"; keep both current when editing. The repository `NOTICE`
carries the matching entry.

### Output parity
Every line here changes model output or checkpoint compatibility: the reference-parity rules of
`flux3_klein/MODULE_README.md` apply, and its `test_refactor_goldens.py` pins the bytes. A model
that needs different math gets its own function, never a parameter that changes these defaults.

### The seams of a model
- `EditServiceCore.__init__(large_models, *, owner, specs, pair, canceled)`; a model's own state is
  set after `super().__init__`.
- Abstract, and each a patch point kept in the model's module: `_clear_cache()` (call the model's
  module-level binding by name, so a patch there reaches it), `_health_fields(held)` (the model's
  published keys; `__init__` calls it, so it reads `held` alone), `_on_unload_locked()`.
- A run: build a plan extending `EditPlan` and a `HeldRun`; under `self._lock` call
  `_admit_locked(plan, encodes=...)`, then `run_admitted_locked(sessions, held, plan, observer,
  load_progress, run)`. Inside `run`, use `_step`, `encode_steps_locked(..., prepare=, encode_phase=,
  text_info=, on_encoded=)` or, when the encoder output is already known, `served_steps_locked(...,
  build=, text_info=)`, `_placements`, `_dit_out_action`.
- The pipeline handle has components `dit` and `ae`, the encoder handle `encoder`; the phases are
  `ref_encode`, `denoise`, `decode` and `encode`, in `spec_parts` names. The forecast table of the
  observer phases and `health()` read those names.
- Specs: `encoder_component(state_key=, files=, block_of=, build_meta=)`,
  `encoder_format_rows(offered, availability=, compute_path=)`.
- Region: `progress_sinks(..., labels=, file_components=, canceled=, owner=)`, with `labels` =
  `{STAGE_PREPARE: "<the model's text>", **PHASE_LABELS}`.
- IPC: `ipc/handlers/edit_engine.register_edit_engine`.
- A VL model: `VlEditModel(family=, owner=, encoder_owner=, keep_layers=, ae_files=)` as its `MODEL`, its
  `EditOptions` subclass, and a `VlEditService` subclass filling the seams named on the class: the wire
  (`_normalize`, `_normalize_status`), the request (`_require_request`, `_images`, `_request_shape`,
  `_token_info`, `_require_shape`, `_require_dit`, `_image_digest`), the encoder (`_load_processor`,
  `_prepare_batch`, `_run_encoder`, `_text_tokens`), the phases (`_ref_encode`, `_denoise`, `_decode`) and the
  patch points (`_clear_cache`, `_selected_device`). A seam the model owns stays a `<module>.<name>`
  call in its own `service.py`, so tests patch the defining module.
- A model that lowers a request to be admitted at all sets `Sessions.admission_degrade`; the answer's
  `degraded` / `degrade_reason` and `health()` read it, `health()` from the admission on. It overrides `_plan_pair` the same way, so
  `large_models.profiles` answers what a run does.

### Flow matching
The model owns the forward: its dtype, its autocast, what it does with sigma. The latents are float32
between steps and `euler_flow_match` refuses any other dtype; the velocity is widened before `dt * v`.
A checkpoint's schedule is data the model passes in: a fixed table, or `time_shift_sigmas(steps, mu)`,
with `mu` chosen by the model. Cancellation is an exception raised from `step_callback`.

### Images the encoder sees
- `EncoderImages` is the one owner of which images reach the encoder's vision tower: the region
  (image #0) and the images after it (user references, the marks reference). The VAE always sees every
  image. The two wire switches `region_to_encoder` / `references_to_encoder` are read only by
  `wire_fields.encoder_images_field`; a model without references takes `region_to_encoder` alone and
  refuses the other key. An absent key is the model's default (Fibo and Qwen ALL, FLUX.3 NONE).
- The options carry the switches AS SENT. A run applies `effective(extra_references)` first, so a
  references switch with no image after the region is off; a forecast does the same from its shape.
  `.status` has no request and reads them as sent (conservative).
- A GGUF encoder needs its mmproj (`vision_path`) only while `encoder_images.any`: then the wire reader
  and `EditOptions` refuse a candidate without it; otherwise a sent `vision_path` is still checked and
  kept, and a text-only encode reads no mmproj.
- VL models (`vl_service`): `VlEditService._effective` is the one place a run (`_plan`, from its images)
  and a forecast (`plan_profiles`, from `shape.references`, region first) apply `effective`; the options
  then carry the effective switches, and `encoder_images.any` is the encoder build (`vision`) everywhere
  after: the registration, the residency key, the format rows, the files, the work.
  `VlPlan.images` is what the AE sees (all, region first), `VlPlan.encoder_images` the subset the tower
  sees, in run order (`encoder_indices`). `applied.encoder_mode` / the observer's `encoder_mode` is
  `vl` or `text` (`encoder_mode_of`), the build, never the container.
- Builds (`vl_model`): with an image for the tower, `Qwen3VLModel` registered as `<family>_text_encoder.vl`
  / `.vl_gguf`; without, `Qwen3VLTextModel` as `.text` / `.text_gguf`, built from the shards
  (`text_key_map`, `visual.*` never read) or the GGUF text half alone (`qwen3_gguf`'s names, the map
  FLUX.3's text GGUF uses), with no mmproj in its files, inputs, availability or `require_encoder`. The
  text build's residency key ends `|text`; the vision build's key is unchanged, so learned floors,
  calibration rows and resident handles keep their names. The text registrations have no calibration
  row: the tables' catch-all answers and the forecast is marked an estimate.

### Encode cache
- A hit replaces the encoder session, so a key must name everything the output depends on. Digests
  hash the PIXELS the encoder receives (size and mode included; `pixel_digest`), only of the images the
  tower sees; `encode_key` refuses anything that is not lowercase hex, a path above all. With no image
  for the tower the key has no digest: the prompt plus the encoder. `images` (the `EncoderImages.tag`,
  plus any setting changing what the tower sees), `inputs` and `CACHE_FORMAT` make up the identity:
  `inputs` are `(name, size, mtime_ns)` of the weights, the mmproj when read and the processor and
  config files (`encoder_file_inputs`, also behind `VlEditModel.encoder_inputs`), stats on the plan
  path, no hash of the weights, so a file replaced in place misses. An image the tower does not see is
  not in the key: it may change and still hit (its pixels reach the AE, never the encoder). Prompt templates
  are fixed per model and each service has its own cache, so the template is not part of the key.
- The cache only speeds up the variants of one frame; it is no way to run without the encoder. A run
  requires its encoder present, a hit included (`VlEditModel.require_encoder` before the lookup), so
  deleting the encoder files refuses the next run.
- `EmbeddingMemory` charges 0 bytes for an object it does not know, so `EncodeCache` holds a payload
  with its summed bytes and refuses one with no tensors. A dict is not walked: use a tuple or a
  dataclass.
- Both methods run under the owning service's lock. Payloads are host tensors owning their memory,
  never changed in place.

### Refusal wording and owners
Every text here takes its owner from the caller and is byte-identical for FLUX.3 (its goldens are
the proof). A wording change is a behaviour change. `flow_match` and `encode_cache` are model-neutral
contract checks of the calling code, not user refusals: they name the function or class instead.

### Lock order
`service_core.py` header. Both sessions are acquired under the service lock, the pipeline first;
`flux3_klein/test_service.LockOrderTests` pins it. A model that registers a reclaim callback taking
this lock, or takes a small-pool lease, breaks the reasoning there and must not use this core as is.

### Import cost and patch points
Importing the package, `phases`, `formats`, `wire_fields`, `spec_parts`, `service_core`, `flow_match`
or `encode_cache` does not import torch, so a torch-free module (`service.py`, `large_model.py`) imports them at module level
and the torch modules inside functions. Callers reach a torch module as `<module>.<name>` at call
time; tests patch on the defining module here (`region_host.file_label`).

## Editing map
- The AE, its meta build, run-dtype cast or loader: `flux2_autoencoder.py`.
- Timestep embedding, rope, the query/key norm: `dit_math.py`.
- Pixel value range or rounding: `image_tensors.py`.
- The phase list: `phases.py`; a phase is also a progress `stage` id (`region_host.py`), and
  `service_core._FORECAST_STEP` holds one row per phase.
- Run order of the admissions, the failure path, health, where the memory record begins and
  finishes: `service_core.py` (what it measures and judges: `runtime/large_models/run_report.py`).
- A wire field reader, the object of a VL model or the frame rule: `wire_fields.py`. Source id rules:
  `formats.py`. A run option every VL model has: `run_options.py`.
- Which files a VL package holds, keys, format rows, what an encoder must pass, the encoder builds and
  their registrations: `vl_model.py`. Run order of a VL model, the encode cache's place in it, where the
  switches become effective, `.status`: `vl_service.py`.
- Progress frames, the cancel checks: `region_host.py`.
- GGUF DiT header checks: `gguf_dit.py`.
- The Euler step or a sigma rule: `flow_match.py`. The encode key, the pixel digest, the encoder's file
  identity or the caps: `encode_cache.py`.
- Which images go to the encoder, the presence rule: `run_options.EncoderImages`; their wire fields:
  `wire_fields.encoder_images_field`.
