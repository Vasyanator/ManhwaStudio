# Module: modules/ai_backend/reline

## Purpose
Adapter around the third-party `reline` image-processing/super-resolution package. It turns the
Rust-side `RelineOptions` into a Reline pipeline JSON and backs the `reline.process` IPC method. It
downloads nothing: the model catalog, the transfers and the archive extraction are the application's
(`ms_sysprobe::ai_models::reline`).

## Architecture
`server.py` (the composition root) constructs one `RelineService` and stores it as
`AppState.reline`; `ipc/handlers/reline.py` reaches it through `HandlerContext.state.reline` and
never imports this package directly.

Reline works entirely on on-disk paths — no image bytes cross the IPC socket. `process_image_file`
builds a node list (`file_reader` → processing nodes → writer), checks the checkpoint the request
names, and hands the JSON to `reline.Pipeline`. The Torch-backed pipeline is imported lazily inside
that call, so nothing here is imported at backend startup beyond the standard library.

### Upstream model sources
The third-party stack ships no weights and no downloader of its own: `reline` runs the pipeline,
`resselt` detects the architecture and loads the state dict, `resr` does tiling/inference (versions
observed in `venv`: 1.4.4 / 1.4.1 / 1.1.0). Everything a user can pick comes through Rust.

## Files and submodules
- `__init__.py`: docstring only. Deliberately re-exports nothing so importing the package stays
  cheap; import `service` explicitly.
- `service.py`: `RelineService` (`health` / `process_image_file`), the `upscale.model_path` check
  (`_require_model_path`) and the params → pipeline-JSON mapping. Edit here for anything Reline.
- `test_service.py`: unit tests for the model precondition. Runs with no network and no Torch.

## Contracts and invariants
- **The backend never fetches a model.** An enabled upscale requires `upscale.model_path`, the
  checkpoint's absolute path (Rust keeps it under `side_models/Reline` and downloads it before
  processing). Absent or relative: `ValueError`; not on disk: `FileNotFoundError` naming it.
  `model_name` / `model_url` no longer exist.
- TORCH CHECKPOINTS ONLY — this is a hard upstream constraint, not a policy of ours. The `upscale`
  node is a thin wrapper over `resselt.load_from_file` (`reline/nodes/upscale/node.py`), and that
  function dispatches on the file extension: `.pt` / `.pth` / `.ckpt` / `.safetensors`, and raises
  `ValueError("Unsupported model file extension …")` for anything else
  (`resselt/registry.py`, `load_from_file`). ONNX super-resolution models therefore CANNOT be routed
  through Reline — adding `.onnx` to `MODEL_SUFFIXES` would only move the failure from resolution to
  load time. An ONNX SR path needs its own node/service (the project's ONNX runtime lives elsewhere,
  see `crates/ms-onnx`), not a wider filter here.
- The third-party `reline` package receives LOCAL model paths only; it never downloads.
- The pipeline is not interruptible; the handler observes a cancel before the call.
- Constructing `RelineService` has no side effect.
- Diagnostics go through the module logger (`log`), never `print`.
- `from reline import Pipeline` inside `service.py` is the THIRD-PARTY top-level package, not this
  sub-package: Python 3 imports are absolute, so the identical names do not collide. Keep all
  intra-package imports relative.
- A missing input image raises `FileNotFoundError`; a pipeline that produces no output file raises
  `RuntimeError`. Failures are logged with a traceback and re-raised — the IPC layer maps them to
  `response{status:"error"}`.
- Enum-like option values (`READER_MODES`, `TILERS`, `DTYPES`, resize filters, …) are validated
  against their allowed sets; an unknown value is an error, never a silently substituted default.

## Editing map
- A new pipeline node or option: `RelineService._build_pipeline_json` plus the matching allowed-value
  set; mirror the field in the Rust `RelineOptions`.
- The model catalog, downloads and archive handling: `crates/ms-sysprobe/src/ai_models/`.
- Request/response shape of `reline.process`: `../ipc/handlers/reline.py` and
  `../ipc/PROTOCOL.md`.
