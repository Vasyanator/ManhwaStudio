# Module: modules/ai_backend/runtime

## Purpose
Process-wide runtime plumbing shared by every AI backend service: where the program lives on disk,
whether Torch is usable and which build it is, which device the user picked, the memory budget and
the two model pools, model-agnostic checkpoint I/O (safetensors, GGUF), the prompt-embedding
library, and the ROCm-specific workarounds that must be configured before any inference happens.

Nothing here is a service. Nothing here knows about OCR, detection, inpainting or translation; those
domains (`ocr/`, `detection/`, `inpaint/`, `reline/`, `translate/`, `watermark/`) depend on this
package, never the other way round.

## Architecture
- **Stdlib-only base:** `paths.py`, `torch_support.py`, `import_guard.py`, `error_text.py`,
  `health_snapshot.py`, `encoder_truncation.py`, `safetensors_stream.py` (torch lazily, per read).
  `torch_flavour.py` builds only on `torch_support.py` at import time (torch and `torch_device.py`
  lazily). `memory_probe.py` depends only on `torch_support.py`.
- **Checkpoint I/O:** `gguf_stream.py` builds on `safetensors_stream.py` (`gguf.constants` lazily),
  `tensor_container.py` on both; `gguf_layers.py` imports torch and diffusers at top (import it
  lazily from torch-free modules).
- **Qwen family pieces:** `qwen3_gguf.py` (stdlib; gguf, transformers, accelerate lazily),
  `qwen3vl_encoder.py` (on `qwen3_gguf.py` and `tensor_container.py`), `qwen3vl_mmproj.py` (on
  those two; `gguf_layers.py` and `qwen3vl_patch_conv.py` lazily).
- **Memory and pools:** `memory_budget.py` -> `residency/` (the arbiter) -> `model_manager.py`
  (small pool) and `large_models/` (large pool), peers over one ledger.
- **ROCm:** `rocm_runtime.py` is applied once at backend startup; `rocm_mmap_transfer.py` per weight
  transfer by the Torch services.
- **Prompt cache:** `prompt_library.py` (stdlib + `safetensors_stream`) <- `prompt_cache_service.py`.

The only outbound dependency is `rocm_runtime._resolve_cache_root()`, which lazily imports
`..engines.paddle_onnx` (falling back to `paths.program_root()`); keep it lazy so a ROCm startup
tweak never pulls cv2/onnxruntime into a Torch-only install. `__init__.py` re-exports nothing and
imports no submodule: the torch-free `ipc/` layer and its tests must never drag in the AI stack (the
same reason `modules/ai_backend/__init__.py` resolves `run_server` lazily via PEP 562).

## Files and submodules
Each file's header carries its full contract; this list is the map.
- `paths.py`: `program_root()` and `side_models_root()`. `test_paths.py` pins every side-model
  consumer to `side_models_root()` and to the root `config.py` constants.
- `import_guard.py`: `install()`, serializing imports of `GUARDED_ROOTS` under one `RLock`.
- `torch_support.py`: cached `is_torch_available()`, the simulate-missing override, the stable
  message for Torch-gated endpoints.
- `torch_flavour.py`: which torch build this is (`TorchFlavour`, `flavour_of`, `is_rocm_build`) and
  the health snapshot's `torch` facts (`torch_health_payload`).
- `torch_device.py`: `General.ai_device` -> concrete device (`resolve_selected_backend_device`), the
  "never the iGPU" rule (`resolve_discrete_backend_device`, `is_integrated_gpu`), the allocator-cache
  release (`clear_torch_cache`).
- `device_service.py`: the `device.*` IPC methods: Torch device and ONNX provider state, accelerated
  defaults, device names, diagnostics, persistence into `UserConfig`, and the large pool's
  `LimitsStore` (`UserConfigLimitsStore`, `General.large_models_{vram,ram}_cap_bytes`).
- `model_manager.py`: `SmallModelManager`, the small pool over the arbiter (lease API, LRU reclaim,
  the count cap `General.ai_max_loaded_models` as slots, four `health()` counters).
- `residency/`: `ResidencyArbiter`, the one ledger and reclaim arbiter of both pools
  (`residency/MODULE_README.md`).
- `large_models/`: the model-agnostic large-model core (spec, inventory, the two resource axes
  «Видеопамять» x «Оперативная память», planner, calibration, forecast, loader, manager, the
  two-handle rule `paired.py`) (`large_models/MODULE_README.md`).
- `memory_budget.py`: the single owner of usable host/device memory (`read_host_budget`,
  `read_device_budget`, `HostWatch`, the Windows sysmem-spill heuristic).
- `memory_probe.py`: the tolerant `memory_snapshot` (`0` = unknown, never raises),
  `cuda_device_index`.
- `health_snapshot.py`: `HealthSnapshot`, the copy-on-write health fields every model service
  publishes.
- `rocm_runtime.py`: `configure_rocm_runtime()` (MIOpen, allocator override, GGUF CUDA-kernel flag).
- `error_text.py`: `sanitize_torch_error()` and its ROCm gate.
- `rocm_mmap_transfer.py`: the ROCm host->device staging workaround (`move_module_to`,
  `patched_module_to`, `tensor_needs_staging`).
- `safetensors_stream.py`: the one safetensors header parser, the `TensorSpan` contract, the
  tensor-at-a-time readers, byte progress, and THE meta-module filler
  (`fill_module_from_safetensors`).
- `gguf_stream.py`: the GGUF header parser (`read_gguf_header` -> `GgufHeader`), spans in torch
  order, block-quantized types as `U8` rows.
- `tensor_container.py`: THE container dispatch (`container_kind`, `read_container_layout`,
  `open_tensor_reader`).
- `gguf_layers.py`: `GgufLinear` / `GgufEmbedding`, `dequantize`, `swap_gguf_modules` (diffusers'
  pure-torch block functions only).
- `encoder_truncation.py`: `keep_layers_for_hidden_states` (`max(indices) + 1`, and why exact).
- `qwen3_gguf.py`: the llama.cpp GGUF <-> HF Qwen3 name bridge (`qwen3`, `qwen3vl`).
- `qwen3vl_encoder.py`: building, checking and running a truncated Qwen3-VL text encoder.
- `qwen3vl_mmproj.py` + `qwen3vl_patch_conv.py`: the VL encoder over a `qwen3vl` GGUF plus an mmproj
  tower; the split patch convolution.
- `prompt_library.py`: the model-agnostic prompt-embedding library (container v2, index, selection
  rule, preset names mirrored by Rust, containment and durability).
- `prompt_cache_service.py`: the model-agnostic orchestration over it (`EmbeddingMemory`,
  `PromptCacheOrchestrator`); consumers FLUX.2 klein and FLUX.3 klein through their adapters.
- `fixtures/`: `preset_name_normalization.json` (the preset-name rule, shared with the Rust
  client), `qwen3vl_mmproj_headers.json` (recorded 4B / 8B mmproj headers).
- `_gguf_test_fixtures.py`: TEST-ONLY writer of tiny real GGUF files shared by every GGUF test.
- `test_*.py`: one per module (`test_model_manager_race.py`: the S-058 race;
  `test_model_manager_pool.py`: the count cap; `test_device_service_large_limits.py`: the limits
  store). None needs a GPU; ROCm decisions are forced via monkeypatch. Opt-in real-file checks:
  `test_qwen3_gguf.py` (`MS_QWEN3_GGUF_FILES` or `<side_models>`), `test_qwen3vl_mmproj.py`
  (`MS_FIBO_QWEN_DIR`).

## Contracts and invariants

### Imports and paths
- **First imports of the AI libraries are serialized by `import_guard`, never by a retry or a
  preload.** `transformers` and `diffusers` replace their `sys.modules` entry at the end of a slow
  init, and their nested lazy packages do the same, so importing the top packages early does not
  help (tested). Three rules (reasons in the `import_guard.py` header): it is installed before the
  first thread that can import a root; both entry points stay wrapped (`builtins.__import__` and
  `importlib.import_module`; guarding only statements deadlocks); the lock order is guard then
  module lock, so a package outside the set that is imported by a root AND imports one at module
  level must join `GUARDED_ROOTS` (`peft`, `accelerate`, `kornia`). **A dependency update repeats
  this lock-order audit.** Not covered: code bound to `import_module` before `install()`, direct
  `importlib._bootstrap` calls, C-level `PyImport_ImportModuleLevelObject`.
- **`paths.program_root()` is the single owner of the package's directory-depth assumption.** No
  other module in `modules/ai_backend` computes a root with `Path(__file__).resolve().parents[N]`
  (sole exception: `inpaint/lama_v2_runtime_inpainter.py`, loaded without a package).
- **`paths.side_models_root()` is the single backend owner of the side-model root.** Every backend
  consumer derives `side_models_root() / <name>`; none reads root `config` (`SIDE_MODELS_DIR`,
  `FLUX_FILL_DIR`, `WATERMARK_DIR`, `MODELS_DIR`) or joins the path itself.

### Torch build and device selection
- **`torch_flavour` is the single backend owner of "which torch build is this".** No backend module
  reads `torch.version.hip` / `.cuda` to branch on the build. The health snapshot's `torch` facts
  are computed once per process, never raise, and are an IPC contract (`PROTOCOL_VERSION`).
- **No in-process WMI or COM call before `import torch` in the backend process (TheRock #9305).** On
  Windows the ROCm runtime's `amd_comgr.dll` crashes in `DllMain` after any in-process COM/WMI query.
  GPU listings go through `wmic` / `powershell` subprocesses only (`device_service.py`,
  `modules/ai_device.py`); no backend module may import `wmi`, `comtypes`, `win32com` / `pythoncom`
  or call `CoInitialize`. Python >= 3.12 implements `platform.win32_ver()` (and so
  `platform.uname()` / `.system()` / `.platform()`) with the in-process `_wmi` module: the backend
  runs on 3.11, and a Python bump must first move every pre-torch `platform.*` call to
  `sys.platform` / `os.name`.
- **Device selection.** `General.ai_device`, `General.ai_onnx_provider` and
  `General.ai_onnx_device_id` use `not-selected` as the config sentinel. A stale `*_configured` flag
  must never make the sentinel look resolved, and an automatic runtime fallback (CPU, or the single
  available provider) is never persisted as an explicit user choice; services resolve the sentinel
  to a real runtime default before constructing a Torch device or ONNX provider settings. Defaults:
  - Torch: CPU is only a temporary fallback; `device.get` reports `torch_device_needs_selection`
    (`AIDevice.needs_manual_selection`) as soon as an accelerator is available while the choice is
    unresolved, so the Rust settings tab asks.
  - ONNX: on Windows `DmlExecutionProvider` is preferred whenever available
    (`_default_provider_from_available`); otherwise the default provider, failing that the first
    available one.
  - A DirectML selection with no configured device id is reported as needing manual confirmation
    (`_device_needs_manual_selection`) and is not persisted until the user picks an adapter.
  - Torch and ONNX model roots are separate trees (`ManhwaStudio_AI_Models/Torch` vs `.../ONNX`);
    the two selections never alias.
- **Torch device resolution and the cache release have one owner, `torch_device.py`.** Each service
  binds them once at module level under the private names `_resolve_selected_backend_device` /
  `_clear_torch_cache` (the names its tests patch) and states its policy as the binding's
  arguments: `accept_mps=False` (EasyOCR, ComicTextDetector), `mps_last_resort=True` (LaMa, LaMa
  MPE, AOT, SDXL, watermark), `include_mps=False` in `clear_torch_cache` (FLUX.1-Fill, FLUX.2 klein,
  watermark). Resolution never raises (a failing probe counts as CPU only); a failing cache release
  is logged at WARNING with the service name.
- **A large model never runs on an integrated GPU; one owner,
  `torch_device.resolve_discrete_backend_device`.** iGPU = `props.is_integrated` truthy, OR an iGPU
  name marker, OR an EXACT AMD iGPU arch (`_IGPU_ARCHS`, compared on the `gcnArchName` base; never a
  prefix — `gfx103*` also names discrete RX 6000 cards); among the rest the most `total_memory`
  wins. The large-model services bind it with `honour_configured=True` (a configured `cpu`,
  available `mps` or discrete `cuda:<n>` is kept; a configured iGPU is overridden with a WARNING);
  FLUX.1-Fill uses `honour_configured=False`. With no discrete device the answer is CPU (or `mps`
  per `mps_last_resort`), never the iGPU.

### Services, health and the small pool
- **`health()` never takes a service's work lock.** `server.py`'s health worker calls every
  `health()` in turn, so one locking `health()` froze the whole pushed health snapshot that Rust
  gates AI actions on. Every service with such a lock keeps its state-derived health fields in a
  `HealthSnapshot` and republishes them (`_publish_health_locked()`, under its own lock) at EVERY
  change of a reported field (model resident / dropped, device, model id, `last_error`); `health()`
  reads the snapshot plus lock-free filesystem probes only. Lock order: service lock -> snapshot
  lock. While a load runs, `ready` is `False` and `last_error` keeps its previous value; no extra
  state field is sent (the payload is part of the IPC contract).
- **The lease protocol** (`model_manager.py` header has the reasons): `begin_model_use` BEFORE the
  service lock; under it the load in its own `try`, `mark_loaded()` UNCONDITIONALLY as soon as the
  service holds the model (never gated on `lease.needs_load`), `mark_load_failed()` only from the
  load scope, `release()` in `finally`. Eviction callbacks run outside every manager lock (the
  arbiter lock is a leaf). A service never holds its lock across `begin_model_use` without a lease
  of its own. Reference shape: `inpaint/MODULE_README.md` and `inpaint/test_lease_protocol.py`.

### ROCm
- `configure_rocm_runtime()` runs once at process startup before any inference: `MIOPEN_FIND_MODE=FAST`
  by default, `expandable_segments:False` forced, cudnn/MIOpen benchmark off, the MIOpen cache under
  `ManhwaStudio_AI_Models/.cache/miopen`, a truthy `DIFFUSERS_GGUF_CUDA_KERNELS` removed. A strict
  no-op off ROCm; never raises; every default uses `setdefault` so a user override wins, except the
  two deliberate overrides.
- **`expandable_segments` must stay off on ROCm, no code may advertise turning it on, and this is
  the one setting a user override does NOT win.** On the target stack (torch 2.12.0+rocm7.2, HIP
  7.2, gfx1201) `True` corrupts computation (NaN above 256 px, `HSA_STATUS_ERROR_ILLEGAL_INSTRUCTION`
  and a wedged HSA queue at 512-1536 px): a fully black image with normal timings, a silent WRONG
  RESULT. An inherited or explicit `True` is reversed in the variable Torch really reads
  (`_effective_alloc_conf_var()`: Torch stops at the first PRESENT of `PYTORCH_CUDA_ALLOC_CONF`,
  `PYTORCH_HIP_ALLOC_CONF`, `PYTORCH_ALLOC_CONF`); `MS_ALLOW_EXPANDABLE_SEGMENTS=1` is the way out.
  Mechanics: `rocm_runtime.py` header.
- The user-facing half is `error_text.sanitize_torch_error()`: any message shown to the user passes
  through it (`ipc/dispatcher.py` does it for the terminal error frame). **The rewrite is
  ROCm-gated and defaults to OFF** (on CUDA the advice is correct); `error_text` never probes torch
  itself, because it must stay stdlib-only for `ipc/`. It is targeted, idempotent, never raises, and
  leaves the rest of the diagnostic byte-identical (`error_text.py` header).
- **Weight transfers on ROCm (the staging contract).** A Torch service that moves checkpoint weights
  to the GPU routes the move through `rocm_mmap_transfer` or pays a multi-minute amdkfd stall (a
  copy from a writable private file mapping, how safetensors hands out weights, breaks copy-on-write
  over the mapped range):
  - the service owns the `nn.Module` and calls `.to()` itself -> `move_module_to(module, device)`;
  - a third-party loader moves the model internally (surya predictors, `DiffusionPipeline.to`) ->
    wrap that call in `with patched_module_to():`.
  `patched_module_to()` replaces the process-global `torch.nn.Module.to` (only the entering thread
  takes the staging path), so the block contains the weight move and **nothing else** — never a
  download, a network wait or inference (why the Surya download lives in
  `../engines/surya_checkpoints.py`). The workaround is self-gating and a strict no-op everywhere
  else; `MS_ROCM_MMAP_STAGING=0` disables it; a transfer that also changes dtype needs no staging;
  services carry no `/proc/self/maps` invalidation obligation (`rocm_mmap_transfer.py` header).

### Checkpoint I/O
- **`tensor_container` is the ONE place that decides which container a checkpoint file is.** The
  large-model inventory, the residency hooks' DISK data start and the meta-module filler all go
  through it; no other site sniffs a magic, branches on a `.gguf` suffix or calls a container parser
  to read tensors. Both containers produce the same `TensorSpan` (offsets relative to the data
  start, file order) under one layout rule, `check_span_layout`: no overlap and — at reader
  construction only — inside the file. A layout is a HEADER VIEW (sizing works on header-only
  files); the readers refuse a truncated file before the first read. A new container is a new
  parser plus one branch here, never a check at a call site.
- **GGUF is parsed and read without `mmap`**: tensor bytes go through `StreamingTensorReader` into
  anonymous memory one tensor at a time, so no ROCm staging is needed and the host peak is one
  tensor. A block-quantized tensor is `U8` rows with `TensorSpan.quant_type`, ordinary bytes to the
  planner and residency. The container is policy-free (IQ / TQ parse, zero-element tensors get no
  span, more than 4 dims accepted); whether a type can be dequantized is the consumer's decision. A
  missing `gguf` package is a `RuntimeError` naming it.
- **One meta-module filler, `fill_module_from_safetensors`** (contract in the
  `safetensors_stream.py` header): ONE tensor at a time, one key-conversion form (1:1 `key_map` or
  1:N `convert`), refusals before the first read whenever keys are known. FLUX.3 klein's standalone
  loaders use its 1:1 form; the large-model loader (FLUX.2, FLUX.3 service) uses the spec's
  conversion per tensor (FLUX.2's 1:N: one fused BFL tensor -> several diffusers keys). A
  model-specific conversion, writer or refusal wording is a callback or a caller-side re-raise,
  never a branch inside the filler.
- **`safetensors_stream`, `gguf_stream`, `tensor_container`, `memory_probe` and
  `encoder_truncation` are model-agnostic**: no model-family names and no refusal policy (FLUX.2
  klein's fp8-scaled refusal stays in `inpaint/flux2_klein/`). The default `SAFETENSORS_DTYPES`
  has no 8-bit float tokens; a caller that reads them passes `SAFETENSORS_DTYPES_WITH_F8`. Log
  wording and the logger belong to the caller (`owner` / `logger` of `ByteProgress` and
  `memory_snapshot`).
- **`qwen3_gguf` is family-specific but service-agnostic**: accepted architectures, the refusal's
  service name and the logger are the caller's; it has no patch point. **`qwen3vl_encoder` builds,
  the model's package decides** (kept layers, tokenization, use of the hidden states, every
  refusal's prefix); a service's text-encoder module binds its parameters once and stays the patch
  point of its own tests. **An mmproj fills `Qwen3VLModel`'s `visual.*` one tensor per state key**
  (the inventory refuses N:1, so the patch convolution's two temporal slices stay two parameters);
  only plain mmproj files are accepted.

### Memory
- `memory_budget.py` is the one owner of usable memory for every pool: host = `MemAvailable`, the
  cgroup v2 limit (`memory.max` / `memory.high`, tightest ancestor, only `inactive_file`
  reclaimable) and the process's `RssAnon + RssShmem` — `RssShmem` is included because CUDA pinned
  memory is charged there, so a pinned host copy cannot hide from the budget (psutil on
  Windows/macOS); device = total / free / reserved after one warm-up matmul. Reserves: 2 GiB host,
  512 MiB ROCm / 768 MiB CUDA; headroom never exceeds `total - reserve`; unknown = 0 = refuse.
- Every module here surfaces a missing package or an unusable device as an explicit error. No silent
  fallback to CPU, to a different provider, or to a guessed path (`memory_probe` is the deliberate
  exception for a REPORT: a missing figure is `0` = unknown).

## Editing map
- Which packages import one at a time: `GUARDED_ROOTS` in `import_guard.py`; re-check the lock-order
  rule against the installed versions after a dependency update.
- How the installation root is found: `paths.py` only. A new on-demand side model:
  `side_models_root() / "<dir>"`, plus its consumer in `test_paths.py`.
- Device selection, sentinel handling, device-name probing: `device_service.py`. How a torch build
  is classified: `torch_flavour.py` + `test_torch_flavour.py` only. How a service turns
  `General.ai_device` into a device or releases the allocator cache: `torch_device.py` +
  `test_torch_device.py` (a per-service difference is a keyword argument, never a local copy).
- The small pool's cap or eviction policy: `model_manager.py`; the shared ledger, reclaim order,
  owner rule or footprint rules: `residency/`; large-model planning: `large_models/`.
- A health field of a service: publish it from that service's `_publish_health_locked()` (never read
  guarded state in `health()`); a new or changed field is an IPC contract change.
- MIOpen tuning, the cache location, the allocator override or a ROCm startup env default:
  `rocm_runtime.py`; add the case to `test_rocm_runtime.py` and the env key to that file's
  save/restore list, or the value leaks into the next test — for the three allocator variables a
  leak also changes WHICH of them the function decides Torch reads.
- Which upstream error text is rewritten: `error_text.py` + `test_error_text.py`; keep it
  stdlib-only, every rewrite targeted (not a truncation), each pattern anchored on the upstream
  wording it removes, and a rewrite that is correct on one runtime only behind the same gate.
- The staging gate, the `/proc/self/maps` classifier or the `Module.to` patch: `rocm_mmap_transfer.py`
  + `test_rocm_mmap_transfer.py`. A new Torch service on the GPU does not edit this package: it
  picks `move_module_to` / `patched_module_to` from the service side.
- Default safetensors dtypes, header / entry validity, the read chunk or the progress rate:
  `safetensors_stream.py` + its test, then re-run `inpaint/flux2_klein/` tests (FLUX.2 re-binds these
  names). A GGUF header, a `U8` row rule or container recognition: `gguf_stream.py` /
  `tensor_container.py` (+ `_gguf_test_fixtures.py` for a new writable type), then re-run
  `large_models/` tests.
- How a `meta`-built module is filled: `fill_module_from_safetensors`, then re-run
  `inpaint/flux2_klein/` and `inpaint/flux3_klein/` tests.
- The memory snapshot: `memory_probe.py`; the truncation rule: `encoder_truncation.py`; usable
  memory and reserves: `memory_budget.py`.
- Qwen3 GGUF name mapping or its refusals: `qwen3_gguf.py` + `test_qwen3_gguf.py`, then re-run
  `inpaint/flux2_klein/` (its characterization tests pin the wording) and `inpaint/flux3_klein/`. A
  Qwen3-VL build or its GGUF / hidden-state contract: `qwen3vl_encoder.py`, then re-run
  `inpaint/flux3_klein/` (`test_refactor_goldens.py` pins wording and bytes). Another mmproj: the
  tables in `qwen3vl_mmproj.py`, its header in `fixtures/qwen3vl_mmproj_headers.json`,
  `test_qwen3vl_mmproj.py`.
- The prompt library's container, index, names or selection rule: `prompt_library.py`; what is
  served, built, listed, exported or imported: `prompt_cache_service.py` (model specifics stay in
  the model package's adapter).
