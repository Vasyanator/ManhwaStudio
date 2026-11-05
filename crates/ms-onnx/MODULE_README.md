# Module: crates/ms-onnx

## Purpose
Native ONNX Runtime inference infrastructure for ManhwaStudio. It is a pure,
GUI-free layer over the `ort` bindings (v2.0.0-rc.15) in **load-dynamic** mode. It
loads the onnxruntime shared library from a caller-supplied path, creates the
process's ort environment, and hosts the native inference engines: **MangaOCR**
(`src/manga_ocr/`, exported as `MangaOcrEngine`), **PaddleOCR** detection +
recognition (`src/paddle_ocr/`, exported as `PaddleOcrEngine` / `PaddleDetector` /
`PaddleRecognizer`) and **Baberu OCR** (`src/baberu_ocr/`, exported as
`BaberuOcrEngine`; vision on the selected EP, decoders on CPU). The crate never downloads anything and never reads app config:
callers pass the dylib path, the execution provider, and model/vocabulary/dict paths.

## Architecture
The crate root (`src/lib.rs`) owns the runtime handle and error surface; the
inference engines live in `src/manga_ocr/` and `src/paddle_ocr/`. The root wraps
these `ort` entry points:

- `ort::init_from(path)` — dlopens the onnxruntime library from the given path
  (load-dynamic; nothing is linked or downloaded at build time) and verifies its
  ABI/version. This is the real loader code path.
- `EnvironmentBuilder::build()` — creates the `OrtEnv` (onnxruntime `CreateEnv`),
  real onnxruntime code where an unsupported-CPU SIGILL would surface. ort allows ONE
  environment per process, ever (a dropped one cannot be rebuilt), so this crate owns
  it: the private `PROCESS_ENVIRONMENT` slot (`lib.rs`) is filled by the first
  successful `OrtRuntime::load` and never emptied; every `OrtRuntime` holds a clone
  and every session is built with `Session::builder(&environment)`.
- `OrtRuntime::build_session_on(provider, model_path)` — the same build on another EP of
  the loaded onnxruntime build with the runtime's device (Baberu vision: CUDA under a
  TensorRT selection).
- `OrtRuntime::build_session(model_path)` — builds a session with all graph
  optimizations and applies the committed execution provider: CPU registers
  nothing (byte-identical to the historical CPU-only builder);
  DirectML/CoreML/CUDA/WebGPU/OpenVINO/TensorRT register their EP with
  `error_on_failure()` (no silent CPU fallback at EP-registration time). Device
  selection is carried by `NativeDeviceSelection`: index-based EPs
  (DirectML/CUDA/TensorRT/WebGPU) read `Index(id)` and pass it via
  `with_device_id(id)`, falling back to the EP `default()` (adapter 0) otherwise;
  OpenVINO reads `OpenVinoDeviceType(s)` (a device-TYPE string like
  `"CPU"`/`"GPU"`/`"GPU.0"`/`"NPU"`/`"HETERO:..."`) and passes it via
  `with_device_type(s)`, otherwise letting OpenVINO pick its own default device.
  CoreML/XNNPACK/CPU ignore the selection. TensorRT is registered alone: onnxruntime still
  falls back per-node to CPU for ops TensorRT cannot run (not an EP failure).
  WebGPU/OpenVINO/TensorRT are distinct backends (different GPU/accelerator
  kernels); their numeric output is NOT asserted byte-equal to the CPU reference —
  each is treated as a separate backend, and only CPU stays byte-identical to the
  historical builder.

`load` does the dlopen AND the environment creation, so the caller's crash guard
(`ms_config::ort_load_guard` markers around `OrtRuntime::load` in `ms-native-runtime`)
brackets both.

## Files and submodules
- `src/lib.rs`: the crate root public surface — `ExecutionProvider` (`id` /
  `is_available_on_current_platform`), `NativeDeviceSelection`
  (`Default`/`Index`/`OpenVinoDeviceType` + `index()`), `OrtError`, `OrtRuntime`
  (`load` / `provider` / `device` / `device_id` / `build_session` /
  `build_session_on` / `build_session_cpu_only`) — plus re-exports of `MangaOcrEngine`,
  `BaberuOcrEngine`, `BaberuVisionPlacement`,
  the PaddleOCR types, and the free
  `paddle_recognize` pipeline function. Edit here for runtime/error-surface changes
  and execution-provider registration.
- `src/manga_ocr/`: the native MangaOCR engine (`MangaOcrEngine`) — preprocess,
  tokenizer, beam search, and post-process. See its `MODULE_README.md`. This is a
  faithful port of `modules/ai_backend/ocr/manga.py`.
- `src/paddle_ocr/`: the native PaddleOCR detection + recognition engines — DB
  post-process, perspective crop, CTC decode, character table, and glyph mask. See
  its `MODULE_README.md`. Faithful port of `modules/ai_backend/engines/paddle_onnx.py`
  and `modules/ai_backend/detection/paddle.py`.
- `tests/manga_ocr_e2e.rs`: `#[ignore]` end-to-end parity test (needs real models +
  an onnxruntime dylib).
- `tests/paddle_ocr_e2e.rs`: `#[ignore]` PaddleOCR end-to-end tests (detect + recognize, and
  the forward-only `forward_prob_maps` checked against `detect` and batch-vs-single); env
  vars in its header.
- `src/baberu_ocr/`: the native Baberu OCR engine; see its `MODULE_README.md`.
- `tests/baberu_ocr_e2e.rs`: opt-in (env-gated, skips with one line) Baberu parity test
  against the Python reference strings in `fixtures/baberu/e2e_cases.json`.
- `fixtures/baberu/`: committed Baberu fixtures (Pillow resize goldens, reference
  non-content ids, four small sample crops + reference decodes), regenerated only by
  `tools/make_baberu_fixtures.py`.

## Contracts and invariants
- **Pure inference crate.** No egui/eframe, no application config, no path
  resolution, no download logic. The caller supplies the onnxruntime dylib path
  and the `ExecutionProvider`. The crate never downloads anything and never reads
  app config.
- **Cargo features are fixed:** `ort` with `default-features = false` +
  `load-dynamic` + `api-18` + exactly the EP features the crate registers
  (`cuda`, `tensorrt`, `directml`, `coreml`, `openvino`, `webgpu`, `xnnpack`).
  `api-18` sets the floor for the runtime dylib: **ONNX Runtime >= 1.18.x** (every
  pinned row is 1.24.1+); `api-22`+ would also switch ort's EP registration to
  canonical names. Do NOT add `download-binaries`/`copy-dylibs` (they fetch or copy a
  binary at build time) or a linking feature — that would break the
  runtime-resolved-dylib contract. Do NOT add ndarray/tokio/config deps. Each
  `ort::ep::*` struct exists only behind its cargo feature; under load-dynamic's
  `disable-linking` the ort-sys build script returns before any link or download, so an
  EP feature adds no binary. A new `ExecutionProvider` variant needs its feature here.
  The EP features are enabled on every target; platform gating happens in
  `OrtRuntime::load`, not `build_session`.
- **Extra deps:** `imageproc` 0.25-compatible (0.27) — pure Rust, used only by the
  PaddleOCR path (contours, min-area-rect, perspective warp). No OpenCV/Clipper.
  `serde_json` + `unicode-general-category` (`no_std`, pure Rust) — the Baberu vocabulary
  and its L*/N* content classification.
- **`build_session_cpu_only`** builds with the same options as `build_session` but
  registers no EP and ignores the device, for graphs that are CPU-oriented on every build:
  Baberu's two int8 decoders (vision on the selected EP, decoders on CPU — why: int8
  decoder ops fall back to CPU on GPU EPs; benchmark 2026-10-06) and the CPU retry of a
  Baberu vision session whose provider build failed. Every other graph uses
  `build_session`.
- **No panics on bad input.** `load` maps a missing file to
  `OrtError::LibraryNotFound`, a load/ABI failure to `OrtError::LoadFailed`, and a
  provider unavailable on the current `cfg(target_os)` to
  `OrtError::UnsupportedProvider`; an environment-creation failure is also
  `OrtError::LoadFailed`. No `.unwrap()`/`.expect()` in these paths.
- **`ExecutionProvider::id`** returns a stable lowercase id
  (`cpu`/`directml`/`coreml`/`cuda`/`webgpu`/`openvino`/`tensorrt`/`xnnpack`) used by higher
  layers for per-provider config scoping. Keep these values stable.
- **Provider platform gating:** DirectML = Windows only, Core ML = macOS only,
  CUDA = Windows/Linux, WebGPU = Windows/Linux/macOS (Dawn), OpenVINO = x86_64
  Windows/Linux (Intel device + OpenVINO runtime: self-contained on the Linux
  wheel, system SDK on Windows), TensorRT = Windows/Linux (mirrors CUDA; bundled in
  the CUDA "gpu" build, needs the NVIDIA/CUDA stack), XNNPACK = aarch64 Android only (the
  bundled `onnxruntime-android` library carries it; the desktop archives do not), CPU =
  everywhere.
  `ExecutionProvider::is_available_on_current_platform` exposes this predicate
  publicly so higher layers query availability without duplicating the
  `cfg(target_os)` logic; `OrtRuntime::load` uses it to gate. WebGPU on macOS:
  registration works with a WebGPU-capable dylib, so this crate reports macOS as
  available.
- **WebGPU options** are passed by their bare names (`deviceId`, `dawnBackendType`);
  onnxruntime (>= 1.22 provider registration) prefixes them with
  `ep.webgpuexecutionprovider.`. A pre-prefixed key would be prefixed twice and
  silently ignored (what ort rc.12 did).
- **Session threading has one owner**, the private `SessionThreads::for_provider` used by
  `build_session_with` (every session builder goes through it). Desktop: nothing is set, so
  sessions keep onnxruntime's defaults. Android: CPU sessions (including
  `build_session_cpu_only`) get 4 intra-op threads; XNNPACK sessions get 1 intra-op thread
  without spinning plus an XNNPACK pool of 4 (onnxruntime's documented XNNPACK layout). The
  numbers are initial values that still need the device benchmark (`dev-docs/ANDROID_ONNX.md`).
- **One environment per process:** only the first successful `load` dlopens the
  library and creates the environment; later loads reuse it. A second `load` with a
  *different* dylib does not replace the first library (trace-logged) — a different
  onnxruntime build needs an app restart. A failed first load stores nothing, so a later
  load retries.
- **Logging:** load start/finish are emitted via `ms-log`'s `trace_log!`
  under `cat::STARTUP`. No secrets or large payloads are logged.

## Editing map
- To add a new execution provider, extend `ExecutionProvider` (add an `id` arm, a
  platform-gating arm, and an `execution_provider_dispatch` arm — all three matches
  are exhaustive, no `_` — plus its ort cargo feature in `Cargo.toml` and a row in the
  dispatch-name test).
- To change how sessions apply the provider, edit `OrtRuntime::build_session` /
  `execution_provider_dispatch`; the shared session options live in the private
  `build_session_with`.
- To change Baberu OCR inference, edit `src/baberu_ocr/` (see its `MODULE_README.md`).
- The accelerator selection is threaded through `OrtRuntime` as `device`
  (`NativeDeviceSelection`, set at `load`, read back via `device()`; `device_id()`
  is a convenience projecting only `Index(id)` to `Some(id)`). To change which
  providers honor it or how it is passed to the EP, edit the
  DirectML/CUDA/TensorRT/WebGPU (numeric `Index`) or OpenVINO (`OpenVinoDeviceType`
  string) arms of `execution_provider_dispatch`.
- To change MangaOCR inference (preprocess/generation/decode/post-process), edit
  `src/manga_ocr/` (see its `MODULE_README.md`).
- To change PaddleOCR detection/recognition, edit `src/paddle_ocr/` (see its
  `MODULE_README.md`).
- To change error surfacing, edit `OrtError` (session/inference/tensor-shape/vocab/
  image-preprocess/paddle-dict variants live alongside the load variants).
- To change how the process environment is created or shared, edit
  `process_environment` / `PROCESS_ENVIRONMENT` in `src/lib.rs`.
