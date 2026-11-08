# Module: modules/ai_backend

## Purpose
Python AI backend runtime called by the Rust application over a framed, multiplexed, bidirectional
IPC protocol (AF_UNIX socket by default, token-authenticated WebSocket as fallback). It hosts OCR,
text detection, inpainting, line restoration, machine translation, device selection, shared
resident-model management, and the in-process web-scraping browser session.

This file is the **map and boundary document** for the package. Per-domain detail lives in the
`MODULE_README.md` of each sub-package; do not duplicate it here.

## Architecture

The package is layered. Every arrow points downwards; there are no cycles.

```
ai_backend.py (repo root)          — process entrypoint: offline fence, puts <repo>/modules on sys.path,
        │                            logging, import guard
        │
        ▼
   server.py                       — COMPOSITION ROOT: constructs services, fills AppState,
        │                            starts the framed IPC server
        ├── ipc/                   — transport, dispatcher, event bus, handlers (torch-free)
        ├── browser/               — in-process Selenium / CloakBrowser scraping session
        │
        ├── ocr/  detection/  inpaint/  watermark/  reline/  translate/  — service domains
        │            │
        │            ▼
        ├── engines/               — model-family runtime shared by MORE THAN ONE domain
        │            │
        │            ▼
        └── runtime/               — device selection, resident models, ROCm workarounds, paths
```

- **`server.py` is the only place that knows every domain.** It builds the services and publishes
  them as named `AppState` fields. Handlers reach services exclusively through
  `HandlerContext.state.<field>`, so those field names are a cross-layer contract: renaming one
  silently breaks an IPC method.
- **Dependency direction is one-way**: domains may import `engines/` and `runtime/`; `engines/` may
  import `runtime/`; `runtime/` imports nothing from the layers above it. The single permitted
  reverse edge is a lazy, `try`-guarded `from ..engines.paddle_onnx import resolve_compiled_cache_root`
  inside `runtime/rocm_runtime.py` — it must stay lazy so a Torch-only install never loads
  onnxruntime just to tune MIOpen.
- **A module belongs in `engines/` only if two or more domains use it** (`paddle_onnx` serves
  `ocr/paddle.py` and `detection/paddle.py`; `surya_checkpoints` serves `ocr/surya.py` and
  `detection/surya.py`).
  A runtime used by exactly one domain belongs inside that domain.

## Files and submodules
- `server.py`: composition root — `build_app_state(app_version, *, user_config=None,
  large_models_cache_root=None)` constructs every service and the `AppState` (one
  `ResidencyArbiter` shared by the small pool and the `LargeModelManager`; `large_model_adapters`
  lists the services `large_models.profiles` serves: `flux2_klein`, `flux3_klein`, `fibo2_edit`, `qwen_image21`); `run_server` applies the
  OOM backstop and starts the framed IPC. The two keyword seams exist so tests never touch the
  user's documents.
- `__init__.py`: PEP 562 lazy re-export of `run_server`, so importing a light submodule (e.g.
  `ipc.framing`) never drags in the AI stack.
- `test_no_model_downloads.py`: the one guard of "the backend downloads nothing": AST scan of the
  model domains (allowlist with reasons) and of the offline fence in `ai_backend.py`.
- `test_entrypoint_logging.py`: pins the error log of `ai_backend.py` `_configure_logging` (traceback
  kept, errors only, an unwritable file never fails the process).
- `test_health_snapshot.py`: covers `server._build_health_snapshot` (a raising service, a build
  while every real service's instance lock is held, the additive `model_manager` payload) and
  `build_app_state` wiring; lives here because `server.py` does.
- `runtime/`: program root (`paths.program_root()`), the import guard (`import_guard.py`), Torch availability, device/provider selection,
  the memory budget (`memory_budget.py`), the residency arbiter (`residency/`), the two model pools
  (`SmallModelManager`, `large_models/` `LargeModelManager`), and the two ROCm workarounds. See `runtime/MODULE_README.md`.
- `engines/`: cross-domain model-family runtime (`paddle_onnx`, `surya_checkpoints`). See
  `engines/MODULE_README.md`.
- `ocr/`: OCR services (`ocr.manga` / `.easy` / `.paddle` / `.paddle_vl` / `.surya` / `.baberu`),
  the PaddleOCR-VL script constraint and the vendored PaddleOCR-VL model code
  (`ocr/paddle_vl_vendor/`). See `ocr/MODULE_README.md`.
- `detection/`: forward-only text detectors (`textdetector.{ctd,paddle,surya}.forward`: tiles in,
  probability maps out; Rust plans and post-processes) plus the vendored ComicTextDetector network
  in `detection/textdetector/`. See `detection/MODULE_README.md`.
- `inpaint/`: inpainting backends (`inpaint.lama_v2` / `.lama_mpe` / `.aot` / `.zits` / `.zits_pp` /
  `.sdxl` / `.flux_fill` / `.flux2_klein` / `.flux3_klein` / `.fibo2_edit` / `.qwen_image21`), the
  standalone LaMa V2 runtime module, the vendored `lama_runtime_bundle/` and the shared
  region-editor helpers (`region_imaging.py`). See `inpaint/MODULE_README.md`.
- `watermark/`: visible-watermark removal (`watermark.detect` / `.remove` / `.unload`). A domain of
  its own, not an inpainter: it PREDICTS a mask instead of consuming one, and it executes the
  hash-pinned network code the application downloaded (`code_manifest.json`, the one pin table,
  read by Rust too). See `watermark/MODULE_README.md`.
- `reline/`: Reline pipeline adapter (`reline.process`). See `reline/MODULE_README.md`.
- `translate/`: machine translation (`translate.deep`). See `translate/MODULE_README.md`.
- `ipc/`: framed transport, dispatcher, event bus, handlers. See `ipc/MODULE_README.md`, the method
  surface in `ipc/handlers/MODULE_README.md`, and the authoritative wire spec `ipc/PROTOCOL.md`.
- `browser/`: `BrowserService`, the in-process Selenium/CloakBrowser session behind the single
  `browser.command` IPC method. All browser work is pinned to one owner thread (Playwright's sync
  API is greenlet-bound); downloaded images are handed to the launcher as an on-disk directory path
  + count. See `browser/MODULE_README.md`.

Tests live next to the code they cover (`runtime/test_*.py`, `ipc/handlers/test_*.py`, …), matching
the convention `browser/` already used.

## Contracts and invariants
- **The entrypoint installs `runtime.import_guard` before anything else is imported from the
  package.** The AI libraries are first imported on IPC workers; the guard is what makes that safe,
  and it only works when it precedes the first such thread (`runtime/MODULE_README.md`).
- **A failed request's traceback is on disk whoever started the backend.** `ipc/dispatcher.py` logs
  it through `log.exception`, naming only the method and the id; `ai_backend.py` sends ERROR and up to
  `backend-errors.log` next to the program (5 MiB, one rotation, opened on the first error) on top of
  stderr. stderr reaches `last.log` only through the application's supervisor pipe, so a backend
  started by hand had no other copy. A failure to write the file is reported on stderr and is never
  fatal: on an install directory the process cannot write (a macOS bundle, for one, whose
  `data_dir` Python does not know) the file stays absent and stderr is the only copy. The handlers'
  own `traceback.print_exc()` calls reach stderr only.
- **A client that did not start the backend can still read its log, over IPC.** `server.run_server`
  installs `ipc/log_stream.LogHub` on the root logger before building any service; a client whose
  `hello` carries `log_forward` gets the `logging` records (the last 300 replayed, then live) on that
  connection only, unless its `launch_id` equals this process's `--launch-id` (env
  `MS_BACKEND_LAUNCH_ID`): the app that spawned the backend reads its stderr instead
  (`ipc/PROTOCOL.md` §3.1, §7). `print` output is not forwarded. Reachable only over the AF_UNIX
  transport (on Windows the WebSocket endpoint is known only to the spawning app).
- **Two import roots, both must keep working.** The running backend imports this package as
  top-level `ai_backend.*` (repo-root `ai_backend.py` puts `<repo>/modules` on `sys.path`); the test
  suite imports it as `modules.ai_backend.*`. Intra-package imports must therefore always be
  package-relative — an absolute `import modules.ai_backend.x` breaks the runtime root, and an
  absolute `import ai_backend.x` breaks the tests.
- **Never re-derive the program root by counting `Path(__file__).resolve().parents[N]`.** Call
  `runtime.paths.program_root()`. The depth constant exists in exactly one file; a module that
  counts levels itself silently points at the wrong directory the next time it moves. The one
  unavoidable exception is `inpaint/lama_v2_runtime_inpainter.py`, which is loaded standalone via
  `spec_from_file_location` and therefore cannot use a relative import — it is documented in place.
- **Service-domain `__init__.py` files are docstring-only.** `runtime/`, `engines/`, `ocr/`,
  `detection/`, `inpaint/`, `reline/`, `translate/` and `ipc/` re-export nothing and import no
  submodule: importing one engine must never pull another domain's heavy dependencies (torch,
  diffusers, transformers, onnxruntime) into the process, and the `ipc/` layer must stay torch-free.
  `browser/__init__.py` is the single exception — it re-exports `BrowserService`, which is safe only
  because `browser/service.py` imports Selenium/Playwright lazily (see `browser/MODULE_README.md`).
  The vendored subtrees (`detection/textdetector/`, `inpaint/lama_runtime_bundle/`,
  `ocr/paddle_vl_vendor/`) keep their upstream contents and are import-gated by their callers
  instead.
- Service initialization is lazy and must surface missing packages or weights as explicit errors —
  never a silent fallback to a different model, device, or channel mode.
- Torch and ONNX model roots are separate: `ManhwaStudio_AI_Models/Torch` vs `.../ONNX`. Do not write
  ONNX weights under `Torch/` or Torch checkpoints under `ONNX/`. PaddleOCR-VL, Baberu OCR,
  EasyOCR, Surya, the SDXL config / curated inpaint repos, the FLUX.1 Fill, FLUX.2 and FLUX.3 klein
  packages, the ZITS and ZITS++ checkpoints, the watermark checkpoints and network code and the
  MangaOCR PyTorch model are downloaded
  by RUST (pinned external catalog, sha256 per file; locations are the catalog's, or a root the user
  picked for the klein models), and so are Reline's live-catalog models (Rust reads the catalog);
  the backend receives their absolute paths per request, loads them offline, never downloads them,
  never reads a library or Hugging Face cache for them, and never runs `trust_remote_code`. **The
  backend downloads no model, code or catalog**: a missing file is an explicit error naming it, and
  the user-facing "download it" text is Rust's, which refuses such a run before sending it.
- **Offline fence.** `ai_backend.py` assigns `HF_HUB_OFFLINE=1`, `TRANSFORMERS_OFFLINE=1` and
  `HF_HUB_DISABLE_TELEMETRY=1` right after its standard-library imports, above every third-party
  import, because `huggingface_hub` reads them once when first imported. They are assigned, not
  defaulted: a shell value must not re-open the network. Under the fence an absolute local path loads
  normally, with or without `local_files_only`; a repo id fails with `OSError` /
  `LocalEntryNotFoundError` before any socket opens. It binds the Hugging Face stack only, so
  `ocr/ detection/ inpaint/ watermark/ reline/ engines/ runtime/` also stay free of network clients
  (`test_no_model_downloads.py`). Code that imports this package outside the entrypoint (tests,
  `tools/large_model_calibration`) runs unfenced.
- `General.ai_device`, `General.ai_onnx_provider` and `General.ai_onnx_device_id` use `not-selected`
  as the config sentinel; a service must resolve it to a real runtime default before constructing a
  Torch device or ONNX provider settings, and must never persist that automatic resolution as an
  explicit user choice. Which default is picked, and when the user is asked to confirm one, is
  `runtime/MODULE_README.md`'s contract.
- The `health` IPC method and the `TOPIC_HEALTH` event push must include `backend_version` from root
  `config.VERSION`, but it is DIAGNOSTIC information only: Rust never compares it with its own
  version. Compatibility is governed by `PROTOCOL_VERSION` alone (`ipc/protocol.py`, mirrored by
  `crates/ms-backend-ipc/src/protocol.rs`), compared during the `hello` handshake; bump it in BOTH files
  whenever the Rust <-> Python contract changes.
- Long-running inference never runs on the Rust GUI thread — it is always a backend request.
- On ROCm Torch builds, MIOpen tuning is configured once at startup by
  `runtime.rocm_runtime.configure_rocm_runtime()`, and any service moving checkpoint weights to the
  GPU must route the move through `runtime.rocm_mmap_transfer` or pay a multi-minute amdkfd stall.
  The staging contract (`move_module_to` vs `patched_module_to`) is in `runtime/MODULE_README.md`.
- The backend serves the framed IPC transport over one of two byte transports selected by
  `run_server(transport=...)` (`ai_backend.py --transport`, default `unix`); there is no HTTP server.
  Transport details, socket path rules, single-instance enforcement and the WS token handshake are
  documented in `ipc/MODULE_README.md`.

## Editing map
- To add a whole new service domain: create the sub-package (docstring-only `__init__.py` +
  `MODULE_README.md`), construct the service in `server.py`, add its `AppState` field, and add a
  handler module under `ipc/handlers/` with one import line in `ipc/handlers/__init__.py`.
- To add a service to an existing domain: edit that domain's package and its `MODULE_README.md`.
- To add a runtime shared by two domains: put it in `engines/`, not in one of the domains.
- To change device/provider selection, resident-model limits or the ROCm workarounds: `runtime/`.
- To change where the program root or model roots resolve: `runtime/paths.py` and root `config.py`.
- To add a legitimate network reference to a scanned directory (rare; a model download belongs in
  Rust): `_ALLOWED` in `test_no_model_downloads.py`, with the reason.
- To change the wire protocol or a handler: `ipc/` (`PROTOCOL.md` first).
