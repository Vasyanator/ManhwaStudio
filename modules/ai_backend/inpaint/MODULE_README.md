# Module: modules/ai_backend/inpaint

## Purpose
Inpainting and image-generation backends of the Python AI backend: eleven services (LaMa V2,
LaMa MPE, AOT, ZITS, ZITS++, SDXL, FLUX.1-Fill-dev, FLUX.2 klein, FLUX.3 Image Klein, Fibo 2.0 Edit
Turbo, Qwen Image 2.1 Turbo). Each takes an image (a region for the region editors) + mask as PNG
bytes and returns PNG bytes; they are constructed in `server.py`, stored on `AppState`, and reached
from Rust through the `inpaint.*` IPC methods implemented in `ipc/handlers/` (wire:
`ipc/PROTOCOL.md` §5.4). The mask-only inpainters answer final pixels; the region editors (FLUX.2
klein, FLUX.3 klein, Fibo, Qwen) answer the RAW region and the Rust host composites it inside the
mask (`crates/ms-region-postprocess`).

## Architecture
Two service shapes.

**Small-pool services** (LaMa V2, LaMa MPE, AOT, ZITS, ZITS++, SDXL, FLUX Fill) — safe to copy when
adding another mask inpainter:
- construction is cheap; torch / diffusers / cv2 are imported lazily inside the methods that need
  them, so importing one inpainter never pulls in another one's dependencies;
- one resident model at a time, guarded by an `RLock`, keyed by a service-specific `model_key`
  (`lama_v2:<device>:<ckpt>`, `aot:<device>`, `zits:<device>:<ftr file>`,
  `sdxl:<mode>:<device>:<source>`, `flux_fill:<gguf>:<components>`, …);
- the key is leased from the shared `runtime.model_manager.SmallModelManager` (`begin_model_use` ->
  `mark_loaded` / `mark_load_failed` -> `release`), which lets an idle model be evicted by another
  service; each passes `owner=` (a module constant `_LEASE_OWNER`) and `hint=` (the residency
  footprint hint from the very checkpoint files the load reads), so its bytes count in the shared
  budget (`runtime/residency/MODULE_README.md`). Load and inference are two separate `try` scopes
  (lease protocol below);
- the target device comes from `General.ai_device` through the module-level binding
  `_resolve_selected_backend_device()` of `runtime.torch_device.resolve_selected_backend_device`
  (the one owner; each service's policy is the binding's arguments; `not-selected` resolves to a real
  runtime default), and the allocator cache is released through `_clear_torch_cache` ->
  `runtime.torch_device.clear_torch_cache`. `flux_fill.py` instead pins itself to the discrete GPU
  and ignores the choice (its header);
- `health()` / `unload()` are part of every service's contract; `unload()` reports the dropped key to
  the model manager. `health()` never takes the service lock (which spans load AND inference): it
  reads the service's `HealthSnapshot`, republished by `_publish_health_locked()` at every
  reported-state change (`runtime/MODULE_README.md`; pinned for AOT by `test_health_during_load.py`).

**Large-model services** (FLUX.2 klein, FLUX.3 klein, Fibo, Qwen): two handles each (pipeline + text
encoder) of `runtime.large_models.LargeModelManager`, keyed by their spec, acquired UNDER the
service lock, pipeline before encoder (the stated exception of the manager's "acquire before the
service lock" rule); no small-pool lease. They bind
`runtime.torch_device.resolve_discrete_backend_device`, which honours the user's choice but never
answers an integrated GPU unless named explicitly. Weights are downloaded by the Rust model catalog
only; requests carry absolute paths.

## Files and submodules
- `lama.py`: `LamaInpaintService` — LaMa V2 (`inpaint.lama_v2`); checkpoint discovery, `refine`
  params, the runtime loaded BY FILE PATH (header). Shared with `sdxl.py`: ONE instance in `server.py`.
- `lama_v2_runtime_inpainter.py`: `InpainterV2`, the standalone LaMa runtime (standard + refine).
  **Not a package member at runtime** (its header).
- `lama_runtime_bundle/`: vendored `saicinpainting`, loaded via `sys.path`, never as a subpackage of
  `modules.ai_backend` (`lama_runtime_bundle/MODULE_README.md`).
- `lama_mpe.py`: `LamaMpeInpaintService` — LaMa MPE (`inpaint.lama_mpe`). SHA-256-checks
  `inpainting_lama_mpe.ckpt` in `ManhwaStudio_AI_Models/Torch/LaMa_MPE` before every load and never
  downloads it (Rust `ms_sysprobe::ai_models::ensure_lama_mpe` owns the fetch; a missing file is a
  `FileNotFoundError` naming it). The network is tracked code (`modules/lama_mpe.py`,
  `modules/ffc.py`). Tests: `test_lama_mpe.py`.
- `aot.py`: `AotInpaintService` — AOT-GAN (`inpaint.aot`) with the ported generator; weights
  `ManhwaStudio_AI_Models/Torch/AOT/inpainting.ckpt`. Working-size geometry from `mask_region.py`
  on the per-axis extent, with the generator's own pad rule (multiple of 4, at least 128; header).
  Tests: `test_aot_geometry.py`.
- `zits/`, `zits_pp/`: `ZitsInpaintService` / `ZitsPpInpaintService` — ZITS (`inpaint.zits`, the
  authors' four HR Places2 checkpoints) and ZITS++ (`inpaint.zits_pp`, the 512 model), structure-first
  mask inpainting from `model_files` roles Rust sends per request; final pixels composited inside the
  mask. See their readmes.
- `lsm_hawp/`: the LSM-HAWP wireframe detector vendored from DQiaole/ZITS_inpainting (Apache-2.0), the
  ONE line prior of ZITS and ZITS++ (`lsm_hawp/MODULE_README.md`).
- `mask_region.py`: working-size geometry of the mask-only inpainters that answer final pixels (ZITS,
  ZITS++, AOT): fit, square multiple-of-`mod` mirror pad, per-axis extent, structure crop, restore and
  composite (outside the mask byte-equal). One mask rule: non-zero means inpaint. Tests:
  `test_mask_region.py`.
- `region_imaging.py`: the region editors' wire codecs (strict L8 mask, RGB decode, solid-mask check,
  RGB PNG answer). Tests: `test_region_imaging.py`.
- `sdxl.py`: `SdxlInpaintService` — SDXL (`inpaint.sdxl`, streaming latent previews); modes, model
  sources and offline rules in its header.
- `flux_fill.py`: `FluxFillInpaintService` — FLUX.1-Fill-dev (`inpaint.flux_fill`, `.unload`,
  streaming); required files, the vendored config, device pinning in its header.
- `flux_fill_transformer/config.json`: vendored transformer config of FLUX.1-Fill-dev (data, tracked
  through a `.gitignore` exception).
- `flux2_klein/`: `Flux2KleinInpaintService` — FLUX.2 klein region editing (9B and 4B) with the
  prompt library and per-component actions; the authority on its contracts (including the GGUF
  component configs borrowed from the installed klein packages) is `flux2_klein/MODULE_README.md`.
- `flux3_klein/`: `Flux3KleinService` — FLUX.3 Image Klein generation (caption + references ->
  image) serving region editing through `region.py` (the region is reference #0); also driven by
  `tools/large_model_calibration/`. `flux3_klein/MODULE_README.md`.
- `fibo2_edit/`: `Fibo2EditService` — Fibo 2.0 Edit Turbo, one region plus an instruction in, one
  edited region out. `fibo2_edit/MODULE_README.md`.
- `qwen_image21/`: `Qwen21EditService` — Qwen Image 2.1 Turbo, one region and up to nine references
  plus an instruction. `qwen_image21/MODULE_README.md`.
- `edit_engine/`: model-neutral parts of the two-handle edit models (FLUX.2-family AE, rope math,
  phases, weight sources, wire readers, encoder component, `EditServiceCore`, the stock Qwen3-VL
  model shape `VlEditModel` / `VlEditService`), imported by `flux3_klein/`, `fibo2_edit/`,
  `qwen_image21/`; imports no model package. `edit_engine/MODULE_README.md`.
- Tests at this level: `test_lease_protocol.py` (the lease protocol of all seven small-pool
  services), `test_lease_hints.py` (each service's `owner` and file-size hint),
  `test_health_during_load.py`, `test_lama_decode.py` (cv2 failure logged, PIL fallback),
  `test_sdxl.py`, `test_flux_fill.py`, `test_vl_gguf_route.py` (the GGUF + mmproj encoder of both VL
  models through the real manager, tiny real files). These are pure-Python unit tests (fake
  `torch` / `diffusers` / `transformers` in `sys.modules`, or stubbed load and inference); the
  subpackages' tests run real torch on the CPU (see their readmes).

## Contracts and invariants

### The lease protocol: a failed inference is not a failed load
Every small-pool service takes the lease BEFORE `self._lock` (`begin_model_use` can block while
another thread's eviction callback waits for this service's lock; the reverse order deadlocks), then
runs two distinct `try` scopes inside it:
- **load scope** — `_ensure_*_locked(...)` only. A failure here, and only here, reports
  `lease.mark_load_failed()`.
- **run scope** — everything after `lease.mark_loaded(...)`, called as soon as the load returned,
  still under `self._lock` and UNCONDITIONALLY (never gated on `lease.needs_load`): a lease that found
  the key resident can see the model switched or unloaded by another request before it reaches the
  lock, and the reload that follows must be registered too (`runtime/MODULE_README.md`). A failure
  here records `_last_error` and re-raises without touching the lease.

`mark_load_failed()` reaches `SmallModelManager.abort_load`, which clears the entry's `resident` flag
and drops its unload callback. Calling it after a successful load — while the model still occupies
VRAM — makes the manager under-count residency and the model non-evictable until the same key is
used again. Wrapping load and inference in one `try` is therefore a defect, not a style choice;
`test_lease_protocol.py` pins it for all seven services at once, with the stale-lease reload
(`StaleLeaseReloadTests`). `lease.release()` runs in `finally` in every path. Consequence: a model
that survived a failed inference counts toward `max_loaded_models`, so a cap of `1` makes SDXL's
`four_channel` mode (a SECOND lease for the LaMa prefill) fail with the manager's explicit limit
error instead of silently exceeding the cap.

### The dynamic LaMa load chain (the most fragile thing here)
`lama.py` -> `lama_v2_runtime_inpainter.py` -> `lama_runtime_bundle/` is wired by **file path, not by
import**; static analysis cannot see it, and a mistake shows only as a `FileNotFoundError` on the
first LaMa V2 run. Both paths derive from this package's own location; the runtime file must stay
self-contained (no relative import; it counts its own depth instead of calling
`runtime.paths.program_root()`). Details: the `lama.py` and `lama_v2_runtime_inpainter.py` headers.

### Cancellation
The small-pool services and FLUX.2 klein observe a cancel only at call boundaries (the handler checks
`cancel_event` before and after the service call; a running step is not interrupted). FLUX.3 klein,
Fibo and Qwen cancel mid-run through their observer and denoise step callback (`Flux3Canceled`,
`Fibo2Canceled`, `Qwen21Canceled`).

### Region editors on the large pool
- **FLUX.2 klein** (`flux2_klein/`): every domain contract is in `flux2_klein/MODULE_README.md`.
- **FLUX.3 klein** (`flux3_klein/`, since protocol v15): `inpaint.flux3_klein` (region editing),
  `.status`, `.unload`, the prompt library `.prompt_cache.{build,list,export,import}` (TEXT mode; a
  served caption runs without the encoder handle) and `large_models.profiles` with
  `model: "flux3_klein"`. Rust sends the package root as `source_root` and GGUF candidates as
  absolute paths (protocol 24, `dit_formats` / `text_encoder_formats`). The encoder is admitted
  beside the pipeline under the shared two-handle rule (`runtime/large_models/paired.py`); its lease
  contract is pinned by `flux3_klein/test_characterization.py` (`LeaseContract`) and
  `flux3_klein/test_service.py`, not by `test_lease_protocol.py`.
- **Fibo 2.0 Edit** (`fibo2_edit/`, since protocol v27; `model: "fibo2_edit"`): the mask is an input
  (`region.grey_out` before both encoders, never under `whole_region`); the answer is still raw. No
  prompt library, an in-memory encode cache across the variants of one frame; `encoder_on_cpu`
  defaults to `false`.
- **Qwen Image 2.1** (`qwen_image21/`, since protocol v27; `model: "qwen_image21"`): the mask is not
  an input (the region is `<image1>`), up to nine references, and a host KV cache in the denoise that
  a memory path may turn off (`qwen_image21/MODULE_README.md` "KV cache").
- «Энкодер на CPU» (`encoder_on_cpu`) pins the text encoder to host execution through the spec's
  host pin (`runtime/large_models` "Host pin"); wire default `true` for FLUX.2 / FLUX.3.

### ROCm staging obligation
On a ROCm Torch build, a host->device copy out of a safetensors file mapping stalls in amdkfd (~1-2 s
per tensor >= 1 MiB). Any weight move here must route through `runtime/rocm_mmap_transfer.py`:
- `sdxl.py` and the plain FLUX Fill path wrap their move in `with patched_module_to():` (the large
  pool's loader reads into anonymous or registered buffers and never copies a file-mapped tensor to
  the GPU);
- the FLUX Fill CPU-offload path cannot (the patch is process-global and must never wrap inference),
  so `_materialize_components_for_offload()` re-homes the safetensors components in anonymous host
  memory up front, clearing the allocator cache between components.
The block under `patched_module_to()` contains the weight move and nothing else — no download, no
network wait, no inference. Everything is a strict no-op off ROCm.

### Package boundaries
- `__init__.py` exposes nothing on purpose: importing one inpainter must not drag in another's
  dependency stack. Import submodules directly.
- Depth-sensitive paths go through `runtime.paths.program_root()`, never a local
  `Path(__file__).resolve().parents[N]`; the single exception is `lama_v2_runtime_inpainter.py`.
- Allowed dependencies: `..runtime.*`; inside this package `sdxl.py` -> `lama.py`; any service may
  import the shared helpers `region_imaging.py`, `mask_region.py` and `lsm_hawp/` (which import no
  service); the model packages import `edit_engine/`. This package must not import `ipc/`,
  `server.py`, or a sibling service package.
- Errors are explicit: a missing package, missing weights, a mode/channel mismatch, or a bad mask
  size raises. No silent fallbacks.

## Editing map
- LaMa checkpoint discovery or refine defaults: `lama.py`. Where the LaMa V2 runtime or its bundle is
  found: `_resolve_inpainter_source_path` / `_prepare_runtime_paths` in `lama.py` — re-verify by
  loading the class, not by reading the code.
- SDXL params, samplers (`SAMPLER_CONFIGS`, in sync with the Rust `SDXL_SAMPLERS`), latent preview,
  accepted model sources: `sdxl.py`; the config and curated files are the Rust catalog's
  (`crates/ms-sysprobe/src/ai_models/`).
- What a FLUX.1 Fill run requires on disk or its device pinning: `flux_fill.py`; quant list, pins and
  layout: `ms_config::Flux1FillQuant`, `crates/ms-sysprobe/src/ai_models/external_catalog/flux1_fill.rs`.
- FLUX.2 klein anything: `flux2_klein/MODULE_README.md` "Editing map".
- FLUX.3 klein, Fibo 2.0 Edit, Qwen Image 2.1: their readmes; their package files: the Rust catalog
  (`ms_sysprobe::ai_models::external_catalog::{flux3_klein,fibo2_edit,qwen_image21}`). Shared
  two-handle parts: `edit_engine/`.
- ZITS or ZITS++: their readmes; wire forwarded by `ipc/handlers/inpaint.py`, files from
  `ms_sysprobe::ai_models::external_catalog::zits`.
- How a mask-only inpainter fits, pads or composites: `mask_region.py`; the line prior: `lsm_hawp/`.
- How small-pool services report load vs. inference failures: change all seven at once and extend
  `test_lease_protocol.py` (a cross-service contract).
- A new inpaint backend: copy the small-pool service shape, wire it in `server.py` + `AppState`, add
  an `ipc/handlers/` method and a `METHOD_INPAINT_*` constant in `ipc/protocol.py`, and route any GPU
  weight move through `runtime/rocm_mmap_transfer.py`.
