/*
FILE OVERVIEW: crates/ms-settings-ui/src/lib.rs
Crate root of `ms-settings-ui`: the settings surface shared by BOTH application shells —
the launcher's settings page and the studio's Settings tab. The binary re-exports every
module under the name its call sites already use (`crate::settings_shared`,
`crate::general_settings_panel`, `crate::ai_backend_supervisor`,
`crate::tutorial`), so no path in `src/` had to change.

Main modules:
- `settings_shared`: the menu-level layer — the section registry
  (`SettingsSectionId` / `sections_for` / `title_key`) and `SharedSettingsPanels`, the
  container owning the four double-interface panels below.
- `general_settings_panel`: the "Общие" pane (projects root, storage mode, memory profile,
  UI language, UI scale, typesetting language, startup monitor) plus the process-wide
  UI-scale slot every `eframe::run_native` creator applies.
- `pending_config_writes`: the process-wide count of queued background `user_config` writes
  (General pane, launcher last selection) that the binary waits for after the window closed.
- `storage_mode_job` / `storage_mode_setting`: the process-wide Dev/Prod conversion job
  (named worker running `ms_project::storage_mode::convert_globals`) and its pane row.
- `ai_backend_panel`: the AI-backend pane (runtime selection, ONNX provider/device/build,
  model limit, health readout, ORT crash-guard reset).
- `models_panel` (native-only): the Models pane, every app-managed model with its state, size
  and Download / Resume / Verify / Delete, over `ms_model_store`.
- `large_models_panel`: the pane's «Большие модели» section (pool entries from the pushed
  health, the two hard caps, unload / reset learned limits).
- `ai_backend_supervisor`: the app-global handle both shells drive the Python AI backend
  through (`AiBackendHandle`), including its health probe, and the backend spawn
  preconditions (`check_backend_spawnable`).
- `ai_backend_maintenance`: the backend maintenance lease (`MaintenanceLease`, acquired through
  `AiBackendHandle::acquire_maintenance`) that keeps the backend stopped while a job changes the
  Python environment, its refusal types and the worker-side state machine.
- `onnx_caps` (native-only): the probed ONNX capabilities (`OnnxCaps`, `probe_onnx_caps`) and
  the EP device-id rule (`ep_device_ids`) the AI pane and inspection callers share.
- `native_builds` (native-only): every native ONNX build's verdict on this machine
  (`NativeBuildAvailability` over `ms_native_runtime::native_build_fallback_reason`), the build
  picker's groups and labels, and `native_fallback_reason_text`.
- `torch_build_text`: the localized texts of the backend's PyTorch build report
  (`torch_build_summary`, `torch_build_line`, `torch_build_kernel_warning`, …).
- `settings_warnings`: the per-setting warnings of the shared panes — keys, reasons and
  aggregation (`WarningSet`), the checks worker (`SettingsWarnings`) and the "!" badge.
- `tutorial` (feature-gated): the onboarding overlay engine, the per-surface controller,
  the persisted progress and the shared "Обучение" pane.

Why a crate: these surfaces are needed by the launcher AND by the studio settings
tab, so neither may own them. They sit ABOVE the primitive layers (`ms-widgets`,
`ms-config`, `ms-sysprobe`, `ms-backend-ipc`, `ms-local-ai` for the backend-health model and
the local-AI availability) and depend on no tab crate — the tabs never depend back.
*/

#![warn(clippy::all)]

// `t!` / `tf!` / `tp!` for every user-visible string of the settings surfaces.
#[macro_use]
extern crate ms_i18n;

// The backend maintenance lease: stops the backend and holds its starts while the Python
// environment is changed; enforced by the supervisor's process worker.
pub mod ai_backend_maintenance;
pub mod ai_backend_panel;
pub mod ai_backend_supervisor;
// «Большие модели» of the AI-backend pane: the large-model pool, its caps and actions.
pub mod large_models_panel;
// The Models pane (download / verify / delete of every app-managed model, disk use). Native-only:
// the model store has no files on the web.
#[cfg(not(target_arch = "wasm32"))]
pub mod models_panel;
pub mod general_settings_panel;
// Process-wide count of background `user_config` writes, waited for at process exit.
pub mod pending_config_writes;
// Native ONNX build catalog verdicts on this machine (availability, picker groups, labels,
// fallback-reason wording), over the native runtime's rule (native-only).
#[cfg(not(target_arch = "wasm32"))]
pub mod native_builds;
// Probed ONNX capabilities and the device-id rule over them (native-only probes).
#[cfg(not(target_arch = "wasm32"))]
pub mod onnx_caps;
pub mod settings_shared;
// Per-setting warnings ("!" badges): GUI-free model, native-only checks, the worker
// runtime and the badge painter.
pub mod settings_warnings;
// The process-wide Dev/Prod storage conversion job (startup reconciliation and the
// General pane's switch share it) and the pane row that drives it.
pub mod storage_mode_job;
pub mod storage_mode_setting;
// Localized texts of the backend's PyTorch build report (AI pane + launcher system info).
pub mod torch_build_text;

// The onboarding tutorial subsystem, behind the `tutorial` feature exactly as in the
// binary (off by default: the controller and its `mark` sites stay compiled but inert,
// and all autoplay/overlay rendering plus the settings pane are gated out). The root
// crate's own `tutorial` feature forwards to this one — they must never be enabled
// separately, or the tours silently disappear from one half of the app.
//
// The engine stays dependency-light (egui + std only); its demo is the `tutorial_test`
// example (`examples/tutorial_test/`), which imports `tutorial::engine` and therefore
// declares `required-features = ["tutorial"]`.
#[cfg(feature = "tutorial")]
pub mod tutorial;
