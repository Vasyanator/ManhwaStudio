# Module: crates/ms-sysprobe/src

## Purpose
Everything the application needs from the HOST it runs on, and nothing about the
application's own layers: GPU/accelerator capabilities, AMD adapters and their gfx architecture, the app-local Python runtime,
desktop region capture, which AI Python packages are installed, the app-managed AI model
tree on Hugging Face, the Hugging Face credential in the OS secret store, and the
process-global Torch-availability slot. Independent modules with nothing in common except
that each asks the operating system or a remote service a blocking question and returns a
plain answer, with no knowledge of the caller's state.

This is a standalone workspace crate. `src/lib.rs` mounts it under the historical module
names with
`pub(crate) use ms_sysprobe::{ai_install_probe, python_manager};` and
`pub(crate) use ms_sysprobe::hf_token;`, so those call sites keep writing
`crate::python_manager::…` and friends; `amd_adapters`, `gpu_utils`, `paste_image`, `screen_capture`,
`ai_backend_capabilities` and `ai_models` have no root shim (callers name `ms_sysprobe::` directly).

## Architecture
No shared state and few cross-module calls (`ai_install_probe` runs its snippet through
`python_manager`; `system_facts` uses `amd_adapters`' all-vendor PCI display walk and AMD facts,
`gpu_utils`' bounded command runner and, on Windows, the crate-private `win_registry`):
`lib.rs` is a plain list of modules. Each
module talks to the OS through one of three mechanisms — a subprocess whose stdout it
parses (`nvidia-smi`, `vulkaninfo`, `lspci`, `system_profiler`, `grim`, `screencapture`), a Win32 API call
(`windows-sys`), or a filesystem probe — and every one of them is a `Result`/`Option`
returning function with no side effect on the caller's state.

Callers own the threading: nothing here spawns a worker for you.

## Files and submodules
- `lib.rs`: crate root. Mounts the modules and the `ms-i18n` macros. Nothing else.
- `system_facts/`: the machine's OS / device / CPU / RAM / GPU-adapter fact sheet as raw data
  (`probe_system_facts`), rendered by the launcher's system-information view. Linux procfs +
  the PCI walk, Windows registry + SetupAPI + `GetLogicalProcessorInformationEx`, macOS
  `sysctlbyname` + one `system_profiler -json`, Android system properties; NVIDIA rows from one
  bounded `nvidia-smi` query; RAM from `ms-memory`. Detail: `system_facts/MODULE_README.md`.
- `win_registry.rs` (Windows, crate-private): RAII `RegKey` and bounded raw / string / DWORD
  value reads, shared by `amd_adapters` (driver key) and `system_facts` (OS and CPU keys).
- `amd_adapters/`: the all-vendor PCI display-device walk (crate-private
  `enumerate_display_devices`, also consumed by `system_facts`) and, over it, the AMD display
  adapters with their PCI ids, gfx processor (`GfxArch`; Linux:
  KFD topology, else the table; Windows: the table), integrated flag and Windows driver version
  — Linux via sysfs + KFD, Windows via SetupAPI + the driver registry key (no rocminfo, lspci,
  WMI or OpenCL). Owns the ONE pinned PCI device-id -> gfx table (`device_ids.rs`, sources
  pinned in its header). Detail: `amd_adapters/MODULE_README.md`.
- `ai_backend_capabilities.rs`: process-global atomic tri-states mirroring the AI runtimes a
  UI gate asks about (backend reachable, Torch, onnxruntime native / backend, and the sd.cpp
  ROUTE — `--no-ai` + platform, published by the supervisor; sd.cpp readiness itself is
  `ms_sdcpp::ready`), so a gate is an atomic load rather than an IPC round trip. `Unknown`
  (never probed) is a distinct state and must not be rendered as "absent". No I/O at all — it lives here
  because it is the cached answer to a host question the rest of the modules ask directly.
- `ai_models.rs`: the resolver of the app-managed model repository
  (`Vasyanator2/ManhwaStudio_AI_Models`; its file tables are `ai_models/registry.rs`).
  Resolves the files a given model needs, then STREAMS each one straight into a
  caller-supplied model root — no Hugging Face cache blobs, no symlinks — through a
  `<file>.part` next to the target with `ms_download::fetch_verified` (`Expected::Announced`:
  `Range` resume, retry with backoff, renamed only after exactly the server-announced size is
  staged and fsynced; a `.part` resumes only while the server names the same object, and an
  announced LFS sha256 is checked), so an interrupted download never leaves a half file that
  looks present. LaMa-MPE is the one pinned file (`LAMA_MPE_SIZE` / `LAMA_MPE_SHA256`):
  `ensure_lama_mpe` repairs a wrong file and trusts a correct one without hashing only
  through its `<file>.verified.json` marker (unix: size + dev + inode + mtime + ctime + pin;
  other platforms hash on every call; the marker is always rewritten through `ms_atomic_file`,
  never skipped as identical, because its own mtime is part of the trust check).
  One download per file per process (busy id `ai-models:<absolute local path>`; a second
  caller waits, cancellable, then finds the file). Every `ensure_*` takes an `EnsureCtx`: the
  caller's cancel flag (`ModelEnsureError::Cancelled`, staged bytes kept) and a progress sink
  of thinned `ModelDownloadEvent`s (waiting / downloading with the announced total /
  retrying); a failure is `ModelEnsureError::Failed` with localized text.
  Native-only for the network half; on wasm the signatures stay and return a typed
  "unavailable on web" error. The model ROOT is a parameter: this module reads no config.
  Every Rust path that needs an app-managed model (native runtime, OCR/detector workers,
  cleaning inpaint engines) resolves it here BEFORE loading it natively or asking the
  backend to use it. Third-party models (EasyOCR, Surya, SDXL configs, Baberu,
  PaddleOCR-VL) are the pinned external catalog below, not this resolver.
- `ai_models/`: EXTERNAL third-party models pinned to a commit or by size + sha256 at a
  plain HTTPS URL (`external_catalog.rs`: Baberu OCR, PaddleOCR-VL variants, Surya, SDXL
  configs + the curated SDXL inpainting model; `easyocr.rs`: EasyOCR language rule and
  per-script specs; `external.rs`: stat-only status probe and the
  verified, resumable, cancellable downloader that retries transient network failures with
  backoff, with a completion marker; `hf_url.rs`: the Hugging Face resolve URLs both
  downloaders use; the HTTP stream itself is the `ms-download` crate). Catalog is the
  single owner of repo/revision/files/dir; nothing downloads implicitly. Detail:
  `ai_models/MODULE_README.md`.
- `hf_token.rs`: the process-wide Hugging Face access token. Cached value plus free
  get/set/clear, backed by the OS secret store (`keyring`) under its OWN service name
  `"ManhwaStudio Hugging Face"` — never the OCR key entry, which is a different credential
  with a different lifetime. Seeded once at startup by the binary on a worker thread, so
  reads are lock acquisitions rather than OS round trips. Tri-state: `Unknown` (not read
  yet) is distinct from `Missing`. No store on wasm and Android (`keyring` compiled out):
  the store operations return the `PlatformFeature::CredentialStore` unavailable message
  and the seed only logs it. The token value is never logged, never interpolated into
  a message, and never written to any config or settings document.
- `ai_install_probe.rs`: runs one isolated Python snippet through the ACTIVATED app-local
  environment (the same shell path launcher settings use), reports PyTorch / ONNX Runtime
  package and import status, and classifies the machine into `ms_config::AiInstallType`
  (`None` / `Base` / `Full`). Report parsing and classification are target-neutral; only the
  spawn half is `#[cfg(not(wasm32))]`. Edit here for a new probed package or a changed level
  rule; PERSISTING the level is the caller's job (`lib.rs`).
- `gpu_utils.rs`: NVIDIA presence, CUDA runtime and compute-capability versions (installer
  preflight, native CUDA gate), Windows DirectML accelerators (WMI
  `Win32_VideoController` names), and the WebGPU adapter enumeration whose returned index is
  used as Dawn's `device_id` (`vulkaninfo --summary` on Linux; WMI names on Windows, where the
  match with Dawn's DXGI order is an unproven assumption; empty on macOS). Also the
  build-aware runtime gates `native_cuda_build_available` / `native_openvino_runtime_available`.
  `run_command_bounded` (crate-private) is the crate's one bounded process runner: every
  `command_output` call goes through it with a 30 s hang guard, `system_facts` with shorter
  timeouts; a child past its timeout is killed and reaped.
  Edit here for a new accelerator/runtime probe.
- `python_manager.rs`: the only owner of Python interpreter discovery (`installer_files/venv`,
  `venv`, `installer_files/env`, `installer_files/python`), of the configured `Command`
  values that run it, and of the Windows Job Object that kills a spawned Python child with
  the Rust parent. Native-only: the file carries `#![cfg(not(target_arch = "wasm32"))]`.
  Where `ms_platform::PlatformFeature::PythonBackend` is unavailable (Android) every lookup
  fails first with the localized `Unavailable` message, so no caller can spawn Python there.
  Edit here for anything about locating or launching Python.
- `paste_image.rs`: `read_image_from_clipboard()` — one normalized RGBA image out of the
  system clipboard through `ms_platform::clipboard` (image, then a copied file list or an
  image path in the text/HTML), then the Wayland/X11 command-line helpers (`wl-paste`,
  `xclip`, `xsel`) on Linux. Compiled on every target; what is readable per platform is
  `ms-platform`'s answer, and each failed representation is logged. A host probe like `screen_capture`,
  and shared across crates (the typing and translation tabs, the launcher), which is why it
  is not in any one of them. Returns pixels only: spawning the worker and converting into
  egui/`image` types stays with the caller.
- `screen_capture.rs`: `query_virtual_desktop_bounds()` and `capture_screen_rect()` behind
  one RGBA contract, hiding the per-OS differences (Win32 GDI; `grim`/`maim`/`import` plus
  `xrandr`/`hyprctl`/`wlr-randr` on Linux; `screencapture` on macOS). Edit here for a new
  capture backend or a new compositor.

## Contracts and invariants
- Every public function here BLOCKS: it spawns a process, calls a Win32 API, or touches the
  filesystem. None of them may be called from the GUI thread; callers run them on workers
  and cache the result. `screen_capture` is the sharpest case — a full-screen grab.
- A probe that cannot answer returns `false` / `None` / an empty `Vec` / `Err(String)`. It
  must NEVER fabricate a plausible-looking adapter, version, or interpreter path: a missing
  or unparseable tool is "unknown", not "absent" and not "present". `detect_webgpu_adapters`
  returning empty is the reference behaviour.
- Parsing is separated from spawning wherever the output format is non-trivial (e.g.
  `parse_vulkaninfo_devices`), so the format can be unit-tested without the tool installed.
- Python is only DISCOVERED here, never installed. Downloads and dependency installation
  belong to `src/installer/`, which calls into this crate for the discovery contract.
- Crate boundary: dependencies are `ms-log` (diagnostics), `ms-i18n` (user-facing strings),
  `ms-config` (the `AiInstallType` level and the `torch_choice::GfxArch` vocabulary only), `ms-thread` (the AI probe's worker),
  `ms-memory` (`system_facts`' RAM, the workspace's one RAM probe),
  `image` (the capture contract), `serde`/`serde_json` (probe output, model markers),
  `sha2` + `thiserror` (`ai_models::external`), `ms-download` (`ai_models`, native-only: the resumable HTTP stream and the busy guard), `zip` (`ai_models::waifu2x`, native-only), `keyring` (`hf_token`, not wasm/Android), `ms-platform` (clipboard reads, capability table), `libc` on
  macOS / Android (`system_facts`: `sysctlbyname`, `__system_property_get`), and `windows-sys` on
  Windows. No probe may READ OR WRITE a config document, and the crate must NOT gain a
  dependency on the application's upper layers (`project`, `studio`, the tabs) or on egui —
  being a GUI-free leaf is what lets it type-check in parallel with the binary.
- The Windows feature list of `windows-sys` is this crate's own business. Building only
  inside the workspace hides a missing feature (cargo unifies features with the binary's
  larger list), so verify with `cargo clippy -p ms-sysprobe --target x86_64-pc-windows-gnu`.

## Editing map
- To add an AMD device id, or a field of the AMD adapter probe, see `amd_adapters/` (never a
  second id or name -> gfx table elsewhere).
- To add a fact to the system report (OS, CPU, RAM, GPU list), see `system_facts/`.
- To add a GPU / accelerator / runtime probe, see `gpu_utils.rs`; keep the "unknown is not
  absent" rule and add a pure parser plus its test for any new text format.
- To change where Python is looked for, or how a Python child is spawned or killed, see
  `python_manager.rs` — it is the single source, and no caller may build its own `Command`.
- To support a new compositor or capture tool, see `screen_capture.rs`.
- To probe another AI package, or to change what makes an install `Base` rather than `Full`,
  see `ai_install_probe.rs` (the snippet and `detect_ai_install_type_from_report`).
- To add a model or change which files one needs, see `ai_models/registry.rs`; a new caller must go
  through it rather than downloading into the model tree itself.
- To add or re-pin an external third-party model, see `ai_models/external_catalog.rs`;
  pinned download mechanics live in `ai_models/external.rs`, resolve URLs in
  `ai_models/hf_url.rs`, HTTP / resume / retry for both downloaders in `ms-download`
  (`crates/ms-download/src/resumable.rs`).
- To change how the Hugging Face token is stored or seeded, see `hf_token.rs` — and keep
  the rule that no message may interpolate the value.
- To let a new consumer reach these modules, no change is needed here: it already sees them
  as `ms_sysprobe::<module>` (the `src/lib.rs` shims `crate::ai_install_probe` /
  `crate::python_manager` / `crate::hf_token` still exist).
