# Module: modules/ai_backend/engines

## Purpose
Model-family runtime plumbing shared by **more than one service domain**. A
module belongs here only when at least two of `ocr/`, `detection/`, `inpaint/`, `watermark/`,
`reline/`, `translate/` depend on it; anything used by a single domain belongs inside that domain's
package instead.

Both current members earn their place:
- `paddle_onnx` is used by the PaddleOCR recognizer (`ocr/paddle.py`) **and** the PaddleOCR text
  detector (`detection/paddle.py`);
- `surya_checkpoints` is used by the Surya OCR service (`ocr/surya.py`) **and** the Surya text
  detector (`detection/surya.py`).

That is why none of them lives under `ocr/`, `detection/` or `inpaint/`: putting one in a single
domain would make the other domain import across a sibling boundary for shared machinery.

## Architecture
Engines sit between `runtime/` (device selection, resident-model leases, program root) and the
service domains. They own the model-family specifics — file layout, session construction, checkpoint
checks — and expose a small typed API that the domain adapters call.

Dependency direction: `engines/` may import from `runtime/`; it must never import from `ocr/`,
`detection/`, `inpaint/`, `reline/`, `translate/`, `ipc/`, or `server.py`. `runtime/rocm_runtime.py`
holds the one permitted reverse edge, a lazy `from ..engines.paddle_onnx import
resolve_compiled_cache_root` inside a `try` — it must stay lazy so a Torch-only install never pays
for cv2/onnxruntime at startup.

## Files and submodules
- `paddle_onnx.py`: shared ONNX Runtime engine for PaddleOCR. Resolves the model files under
  `ManhwaStudio_AI_Models/ONNX/PaddleOCR`, builds ORT sessions for the selected Execution Provider
  and device id, runs the PP-OCR recognition pipeline and the forward-only detection pass
  (`PaddleOnnxRuntime.forward_det`; `normalize_det_rgb` is the one owner of the detection input
  normalization) without any Paddle dependency. Leasing is a separate step
  (`det_session` / `recognition_sessions`, context managers that release on exit): a service
  enters it BEFORE its own lock and runs `forward_det` / `recognize` under that lock (owner-rule
  premise of `runtime/residency/MODULE_README.md`). It
  reuses sessions across backend requests through `runtime/model_manager.py` (owner = the
  per-session key, hint = the `.onnx` file x1.25 on `ProviderSettings.footprint_device()`,
  the one EP -> residency-device rule the ONNX OCR services share), and configures the
  compiled-kernel cache directory used by MiGraphX. Key entry points: `resolve_model_paths()`,
  `resolve_det_model_path()`, `resolve_models_root()`, `resolve_compiled_cache_root()`,
  `provider_attempts()`, `RuntimeFactory`, `PaddleOnnxRuntime`.
- `surya_checkpoints.py`: presence check of the Rust-downloaded Surya checkpoint directories and the
  one place that points Surya's process-global checkpoint settings at them — `checkpoint_ready()`,
  `require_local_checkpoint()`, `point_settings_at()`. It never downloads. The Surya package is
  imported lazily inside each function.
- `test_paddle_onnx_lease.py`: `footprint_device`, the owner/hint `RuntimeFactory` leases with, and
  `recognition_sessions` never leaking a lease.
- `test_surya_checkpoints.py`: unit tests for the contracts above. A fake `surya.common.s3` (whose
  `download_directory` raises) is injected into `sys.modules`, so it never touches the network.

## Contracts and invariants
- `__init__.py` re-exports nothing and imports no submodule. `paddle_onnx` pulls cv2/numpy/
  onnxruntime at import time, so a re-export would make every `engines.*` import pay for the AI
  stack; keeping the package import-cheap is what lets the torch-free `ipc/` layer and its tests stay
  importable — the same reason the parent `modules/ai_backend/__init__.py` resolves `run_server`
  lazily via PEP 562.
- Model roots come from `runtime/paths.program_root()`. No module here may re-derive the
  installation root with `Path(__file__).resolve().parents[N]`; `paths.py` is its single owner.
- Torch and ONNX model roots are separate trees. `paddle_onnx` owns
  `ManhwaStudio_AI_Models/ONNX/PaddleOCR` only, and must never read Torch checkpoints or write ONNX
  weights outside `ONNX/`.
- `resolve_models_root()` probes a fixed candidate order — current working directory, program root,
  then the parent of each — and returns the first that exists, falling back to the first candidate so
  a missing model is reported against the expected in-CWD location. Changing that order changes which
  installation a running backend picks up; treat it as a contract, not an implementation detail.
- No model auto-download in `paddle_onnx`: missing weights are an explicit `FileNotFoundError` naming
  the expected path. The selected Execution Provider is always used directly and an initialization
  error is surfaced, never silently downgraded to CPU.
- **Surya checkpoints are Rust's.** Rust downloads them (pinned external catalog: `manifest.json`
  plus every listed file, surya-ocr 0.17.1 layout) and sends absolute directories per request. A
  Surya service calls `require_local_checkpoint()` (empty / relative path: `ValueError`; missing
  directory or incomplete manifest: `FileNotFoundError` "not downloaded") and then
  `point_settings_at()` under its service lock, and passes the directory as `checkpoint=`: a local
  path skips Surya's `s3://` download branch, and the settings cover library code that reads its
  default instead. The check runs before `runtime/rocm_mmap_transfer.patched_module_to()` is
  entered, which keeps only the weight transfer inside the patch.
- `checkpoint_ready()` returns `False` when the Surya package is not importable ("cannot tell",
  never an optimistic yes); `require_local_checkpoint()` raises `RuntimeError` then.
- Every missing-package path raises with context instead of guessing.

## Editing map
- To change the PaddleOCR ONNX file layout or model-root resolution, edit `paddle_onnx.py`
  (`resolve_models_root` / `resolve_model_paths`).
- To change ORT provider selection, session options, or the MiGraphX compiled-kernel cache, edit
  `paddle_onnx.py` (`provider_attempts`, `RuntimeFactory`, `resolve_compiled_cache_root`).
- To change how a Surya checkpoint directory is checked or handed to the library, edit
  `surya_checkpoints.py`; both Surya services share it, so update `test_surya_checkpoints.py` in the
  same change. Which files a checkpoint holds is the Rust catalog's.
- To add a new engine here, first confirm two or more service domains will use it — otherwise it
  belongs in the single domain package that needs it.
