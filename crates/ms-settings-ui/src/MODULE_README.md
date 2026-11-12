# Module: crates/ms-settings-ui/src

## Purpose
The settings surface ManhwaStudio's TWO shells share. The launcher's settings page and the
studio's Settings tab render the same General / AI-backend / Models / Tutorials panes and drive the
same AI-backend supervisor, so neither shell may own them. Re-exported by the binary under
the module names its call sites already use (`crate::settings_shared`,
`crate::general_settings_panel`, `crate::ai_backend_supervisor`,
`crate::tutorial`).

## Architecture
```text
        launcher settings page          studio Settings tab
                   \                           /
                    \                         /
                     settings_shared  (section registry + SharedSettingsPanels)
                              |
        +---------------------+---------------------+
        |                     |                     |
general_settings_panel   ai_backend_panel      tutorial::settings_pane
        |                     |                     |
   ms_config writers   ai_backend_supervisor   tutorial::{controller, progress}
                              |
                     ms_backend_ipc  ->  the Python AI backend process
```

Each pane uses the project's **double-interface** pattern (`egui-docs/04-widgets.md` §7):
one draw entry the launcher calls with its own frame, one the settings tab calls with
theirs. Adding a pane means adding a `SettingsSectionId` variant and both entries.

Layer position: above `ms-widgets` / `ms-config` / `ms-sysprobe` / `ms-backend-ipc` /
`ms-memory` / `ms-onnx` (native only) / `ms-sdcpp` + `ms-native-package` (native only: the sd.cpp
package and its progress type) / `ms-project` (the storage-mode driver) / `ms-os-integration`
(native only: the OS-record probe behind the registration warnings) and `ms-local-ai`
(`backend_health`: the health snapshot and probe-command model; `local_ai`: the process's
local-AI availability and effective runtime) / `ms-model-store` (native only: the Models pane's
job service, names and token row). It depends on NO tab crate, and the tabs never
depend back on this crate; if a reference in either direction appears, the layering is wrong,
not the dependency list.

## Files and submodules
- `lib.rs`: crate root and module list; the `tutorial` feature gate.
- `../examples/`: the `tutorial_test` overlay demo (`required-features = ["tutorial"]`); see
  `../examples/MODULE_README.md`.
- `settings_shared.rs`: the menu-level layer — `SettingsSectionId`, `sections_for`,
  `title_key`, `SharedSettingsPanels`, which owns the four shared panes, and
  `with_item_badge`, the one layout rule for an item's inline warning badge. The studio
  Settings tab shows seven sections: the shared General, AiBackend, Models and Tutorials (the last only
  with the `tutorial` feature) plus its own CanvasRibbon, Typesetting and Hotkeys; the launcher
  adds its own SystemInfo, AiComputations, TorchUpgrade, PythonEnvironment and (Windows and
  Linux only, a `cfg`-gated `SECTIONS` row) SystemRegistration, and (native only)
  PythonDependencies. `SettingsDeepLink`
  is declared in `ms_config::settings_deep_link` (the typing tab requests deep links and may not
  depend on this crate) and only re-exported here.
- `storage_mode_job.rs`: the ONE process-wide Dev/Prod conversion job (slot Idle / Pending /
  Running {done,total} / Finished {outcome}). The startup reconciliation (`lib.rs` records it
  pending; the main window starts it when it shows the launcher, or when a direct `--project`
  start finished loading — `src/shell/`) and the General pane's switch
  both run `ms_project::storage_mode::convert_globals` through it on a named worker
  (`docstore-reconcile` / `docstore-convert`), so two drivers never run at once. The
  Pending -> Running transition of the reconciliation is claimed in one critical section, so a
  user switch that superseded it always wins. The launcher's chapter conversion registers a
  `ChapterConversionLease` in the same slot: a global job and a chapter conversion exclude each
  other (the global job moves the chapter's target format). Failed documents are reported with
  their real file path (`failed_document_path`, resolved on the worker).
  `backend_autostart_blocked()` (anything Pending/Running or a live chapter lease) is the AI
  backend's autostart gate.
- `storage_mode_setting.rs`: the General pane's storage row (radio Prod/Dev, explanation,
  progress, failure list — the list is reused by the launcher main page). The shown mode is
  `ms_docstore::default_format()`; web builds show an explanation only (Dev-only store).
- `pending_config_writes.rs`: `PendingConfigWrite` tokens counting queued background
  `user_config` writes (General pane writer, launcher last-selection writer) and
  `wait_for_pending_config_writes`, the bounded wait the binary runs after the main window closed.
- `general_settings_panel.rs`: projects root, storage mode, memory profile, UI language, UI scale,
  autosave policy (interval + action threshold, live in `ms_config::autosave_policy`), typesetting
  language, startup monitor, secondary windows, the touchscreen-gestures switch
  (`General.touch_gestures`, applied live to `ms_config::touch_gestures`; the row is drawn only
  where `PlatformFeature::CanvasTouchGestures` is available), the anonymous launch-statistics
  switch (`Telemetry.enabled`, applied live to `ms_config::telemetry`, written through the same
  writer as a `Telemetry`-section key; drawn only where `PlatformFeature::Telemetry` is
  available). Its UI-scale slider writes the
  process-wide slot owned by `ms_widgets::ui_scale` (re-exported here as `ui_scale_percent` /
  `apply_ui_scale` / `apply_ui_scale_to_context` / `seed_ui_scale_from_user_settings`; launcher
  and studio share the main window's `Context`, so a change rescales both). It also owns
  the locale-catalog helpers the launcher's first-run language modal reuses. Its projects-root
  "Browse" button uses the non-blocking `ms_platform::file_dialog` (`PickDirectoryPath`, polled
  each frame) and is drawn only where `PlatformFeature::PersistentDirectoryPicker` is available.
- `models_panel/`: the Models pane (own `MODULE_README.md`, native only, section order 45 on both
  surfaces): every registry model with its state, size and Download / Resume / Verify / Delete,
  disk use and leftovers, over `ms_model_store::jobs`. View state only; the job is process-global.
- `large_models_panel.rs`: the AI pane's «Большие модели» section, drawn under the small-model
  limit (`draw_model_manager`): one line per pool entry (from the PUSHED health snapshot,
  `AiBackendHealthSnapshot::large_pool` — no polling), the two hard caps (`ByteCapEdit`, sent
  debounced through `ms_local_ai::large_models::LimitsWriter`, ONE AXIS per edit with `Keep`
  for the other so the cleaning panel's edits are never undone; the backend is their only writer
  and this crate never writes those `user_config` keys), and «Выгрузить большие модели» /
  «Сбросить выученные ограничения» on a worker. Offline it draws no editor. A pending edit is
  sent by the section's own poll, or on a worker when the pane state is dropped.
- `ai_backend_panel/`: the AI pane (own `MODULE_README.md`): a shared model limit above three
  sub-tabs «Основной PyTorch» / «ONNXruntime» / «Stable-Diffusion.cpp» (each listed only where
  its platform feature exists; sd.cpp install / remove / status over `ms-sdcpp`); AI runtime
  selection, ONNX provider/device/build, model limit,
  backend health readout (incl. the PyTorch build line and its kernel-mismatch warning, read
  from `AiBackendHealthSnapshot::torch_build`, texts from `torch_build_text.rs`), ORT crash-guard reset. The provider list is the UNION of the offline
  native set and the providers the backend reports; backend-only providers (e.g. MIGraphX,
  ROCm) stay selectable for backend ONNX. Without `PlatformFeature::PythonBackend` (Android,
  web) it offers no "Backend" runtime and draws only the native ONNX selection (backend status,
  process control, log, PyTorch device and diagnostics hidden); the runtime it shows is the
  EFFECTIVE one (`ms_local_ai::local_ai::effective_ai_runtime`). Native build availability (picker groups,
  "(unavailable)" label, auto-download gate) is NOT decided here: it is
  `native_builds::NativeBuildAvailability` (over `ms_native_runtime::native_build_fallback_reason`
  and the caps probe's `NativeHardwareFacts`), so the panel shows what the runtime will do. Where nothing is
  downloadable (`ms_onnx_runtime::ort_downloads_offered_here() == false`, Android: every build
  is bundled in the APK) the picker lists only the runnable builds, and a bundled build never
  starts or offers a download (`build_source_kind_here`). The ORT auto-download runs on an
  `ort-download` worker (`maybe_start_ort_download`, one at a time) with a per-run cancel
  flag: the block shows the stage (including the retry countdown "attempt k/n") and a Cancel
  button; a cancelled build is not auto-restarted, its Resume button restarts it and the
  resolver resumes the kept `.part`. A concurrent native OCR load of the same build is
  serialized by the resolver itself (the block then shows "waiting"). Whether a build is
  installed (button state, auto-download gate) is `ms_onnx_runtime::ort_build_installed`,
  probed once per build on an `ort-build-presence` worker and cached in `ort_build_present`. EP tokens are written and read
  through `ms_native_runtime::{ort_provider_token, parse_ort_provider_token}`. The Backend-branch
  provider list's `native_available` flag is a separate local-capability heuristic (DirectML
  adapter detected, CUDA 12 probe) that only seeds the Backend default provider. Selections persist off-thread through
  `ms_config::save_onnx_provider_device` / `save_onnx_build` / `save_max_loaded_models` and work
  with no backend running.
- `onnx_caps.rs` (native-only): `OnnxCaps` (the probed CUDA / WebGPU / DirectML / OpenVINO
  capabilities and adapter names), `probe_onnx_caps()` (blocking, workers only) and
  `ep_device_ids(ep, &caps)`, the one rule for which `General.ai_onnx_device_id` values an EP
  offers (the AI pane's device combo zips its labels onto those ids), and
  `device_id_offered(ep, id, &caps)`, the one rule for whether a persisted id names an offered
  device — judged on the runtime's own parse (`ms_native_runtime::device_selection_for`), so
  an id the native load accepts (OpenVINO `"GPU.0"`) is never treated as missing. The pane's
  device reconcile and the settings device check both ask it. No UI here.
- `native_builds.rs` (native-only, GUI-free): `NativeBuildAvailability::evaluate(&facts)` —
  every catalog build's verdict (`NativeBuildStatus { slug, category, fallback }`) from the
  native runtime's rule —, `groups()` (Базовые / Специфичные / Недоступные, the picker's
  grouping incl. the bundled-only rule), `display_label()`, and `native_fallback_reason_text`,
  the localized wording of a `NativeFallbackReason` (via `From<NativeFallbackReason> for
  FallbackCause`, whose `label()` owns the text). Shared by the AI pane, the settings warnings
  and the launcher's system-information tab; it never decides availability itself.
- `torch_build_text.rs` (GUI-free): the localized texts of the backend's PyTorch build report —
  `torch_build_summary`, `torch_build_line`, `torch_build_unreadable_text`,
  `torch_build_kernel_warning` — shared by the AI pane and the launcher's system-information tab.
- `ai_backend_supervisor.rs`: `AiBackendHandle` — the app-global handle both shells drive
  the Python backend process through, plus its health probe and (on Windows) the loopback
  WebSocket handshake. `AiBackendSupervisor` is built once at startup
  (`ProcessServices::start_ai_backend_supervisor`, `src/startup/services.rs`) and outlives the
  launcher -> studio switch; the process itself (spawn, stdout/stderr reader threads, runtime
  log) is owned by the `AiBackendProcessRuntime` worker (`spawn_ai_backend_process_worker`). `start_with_autostart_gate` defers the persisted autostart until a
  gate opens (the binary passes `!storage_mode_job::backend_autostart_blocked()`); a user
  Start/Restart/Stop cancels a deferred autostart. The handle carries the process's
  `LocalAiAvailability` (`local_ai`, built by `src/startup/services.rs`: `--no-ai` switches off the backend AND
  native ONNX, the platform decides on its own). With the backend off no process worker and no
  probe start; the health snapshot is the fixed `AiBackendHealthSnapshot::unavailable` (checked,
  not connected, naming the reason) so backend routes are refused, and the capability hints are
  primed `Some(false)` for every runtime that is off (`None` = unknown otherwise). The sd.cpp
  route slot (`set_sdcpp_route_allowed`) is published from `AiRouteKind::SdCpp.availability`,
  and an open route starts one `ms_sdcpp::request_refresh` at startup, so the `AiButton` sd.cpp
  gate knows the install state without a Settings visit. The process worker also owns the
  "backend starting" fact (`set_backend_starting`): an armed autostart (gate pending included) or
  a launch (stamped after a Restart's stop) until the first connect reported after it
  (`settle_start_watch` over the health snapshot), the launch failing, the process exiting, a
  Stop, or `BACKEND_START_WATCH_DEADLINE` (180 s: a hung backend must not block the sd.cpp
  fallback forever).
  **Backend log forwarding**: the supervisor installs the process-wide remote-log sink of
  `ms_backend_ipc` at start and mints a FRESH random launch id before every spawn
  (`--launch-id`, published via `set_own_backend_launch_id`), so the client's `hello` tells the
  backend whether it is our own child (`"own"`, nothing forwarded — its stderr already reaches
  `last.log`) or a backend this app did not spawn (`"on"`: its `logging` records arrive as `log`
  events). That sink is a bounded `RemoteLogBuffer` (`REMOTE_LOG_BUFFER_CAPACITY`, drop-oldest in
  the reader, never a blocking send), and the process worker drains it on each tick
  (`REMOTE_LOG_LINES_PER_TICK`) into `append_process_log`, so the records become
  `[remote] <LEVEL> <logger>: <message>` lines (a traceback follows line by line, a lost-record
  frame — the backend's queue overflow or the client sink's own evictions — becomes one
  `[remote] … N log records dropped` line) in both the panel ring and `last.log` under the
  `AI_BACKEND` tag. The line format is `remote_log_lines` (pure, tested); the per-tick bound plus
  the sink's own capacity keep a logging storm from delaying the worker's commands or growing the
  app's memory. The code is platform-neutral, but on Windows an external backend is unreachable
  (its endpoint is published only by our own child), so the feature is effectively unix/macOS.
- `ai_backend_maintenance.rs`: the backend **maintenance lease** for jobs that change the Python
  environment (`MaintenanceHolder`: Python-dependencies repair, PyTorch upgrade, the launcher's Python
  console for as long as its shell runs).
  `AiBackendHandle::acquire_maintenance(holder)` (blocking, worker threads only, bounded by
  `MAINTENANCE_ACQUIRE_TIMEOUT`) sends `AcquireMaintenance` to the process worker, which stops its
  own backend (kill + reap) and answers; the returned `MaintenanceLease` is RAII and its `Drop`
  (panic unwinding included) sends `ReleaseMaintenance`. While held, the worker refuses Start /
  Restart with a `BackendStartRefusal` (status + log line, autostart NOT cancelled), skips the
  autostart poll (it stays armed and fires after the release; meanwhile it does not count as
  "backend starting"), and a user Stop cancels the restore. On release the backend is started
  again iff it ran at acquisition and no Stop came since. Errors are `MaintenanceRefusal`
  (`AlreadyHeld`, `SupervisorGone`, `Timeout` — the own token is released so a late grant cannot
  leak — and `ExternalBackendRunning`). After the grant, a raw AF_UNIX connect to the fixed
  backend socket (not `BackendClient::connect`, whose `hello` read has no timeout) detects a
  backend this app did not spawn; on Windows that backend is undetectable and the probe reports
  none. Without a process worker (`--no-ai`, Android) the lease is inert. `LeaseToken` /
  `MaintenanceRequest` have no public constructor, so a release cannot be forged.
  `AiBackendHandle::start_refusal` (one snapshot lock, GUI-safe) is what the UI reads.
- `settings_warnings/`: per-setting warnings ("!" badges) of the shared panes — the
  GUI-free model (`SettingKey`, `WarningReason` owning the level, `WarningSet`
  aggregation), the native-only checks, the `SettingsWarnings` worker runtime
  (generation-based latest-wins rechecks driven by `SettingChange`) and the badge
  painter. It consumes the detectors above (`check_backend_spawnable`, `onnx_caps`,
  `ms_native_runtime::evaluate_native_selection`, `ms_os_integration::report::probe`) and
  never owns their rules. See its own
  `MODULE_README.md`.
- `tutorial/`: the onboarding subsystem, behind the `tutorial` feature. See its own
  `MODULE_README.md`.

## Contracts and invariants
- **GUI thread.** No pane probes, spawns, downloads or writes config on the GUI thread:
  every such step goes to a named `ms_thread` worker and reports back over a channel.
- **Config writes** go through the `ms_config` section writers (`save_ai_runtime`,
  `save_onnx_provider_device`, `save_onnx_build`, `save_max_loaded_models`,
  `save_text_language`) or through `ms_config::update_user_config_file` (the serialized,
  atomic user-config read-modify-write: `persist_config_keys`, `save_ai_backend_autostart`),
  never by `std::fs` on `user_config.json` here; reads use the ms-config readers
  (`load_user_config`, `ort_load_guard::read_user_config_root`). A malformed file is surfaced
  and never overwritten. That is also why those writers live in `ms-config` and not in the
  studio settings tab. The General pane never writes on the GUI thread: its keys go through
  its per-state `ConfigKeyWriter` worker (FIFO, results applied at the next draw or
  `GeneralSettingsPanelState::take_finished_writes`). Known exception to the GUI-thread rule:
  the launcher's first-run language modal still calls `persist_config_keys` synchronously.
- **The `tutorial` feature is NOT inherited.** The root crate forwards it
  (`tutorial = ["ms-settings-ui/tutorial"]`). Enabling one without the other silently drops
  the tours from half the app.
- `tutorial/engine.rs` stays dependency-light: egui + std only, no config, no logging, no
  `t!`. The `tutorial_test` demo (`../examples/tutorial_test/`) imports it as
  `ms_settings_ui::tutorial::engine` under the `tutorial` feature, like every other consumer.
- **Backend spawn guard.** `start_ai_backend_process` is the single spawn point (autostart,
  Start, Restart, the restore after a maintenance lease); all of them run on the process worker,
  which refuses each while a maintenance lease is held (`ai_backend_maintenance.rs`). Its preconditions have one owner, `check_backend_spawnable(app_dir)`
  (`BackendSpawnBlocker`: `ai_backend.py` missing; a Python payload without `docstore.py`,
  since a pre-docstore `config.py` would recreate `user_config.json` beside the `.db`, KG-017;
  no resolvable interpreter). It is silent and stats the disk; the spawn adds the error texts
  and the log line, and an inspection caller asks the same function on a worker.
  The autostart gate is polled on the supervisor worker, never on the GUI thread.
- **Outcomes carry changed settings.** `SharedSectionOutcome::changed_settings` (fed by
  `GeneralSettingsOutcome` and `AiBackendPanelOutcome`) lists the checked settings whose
  write ran this frame: the General pane's background saves (projects root, UI language)
  once the write returned (drained at the pane's draw or by
  `GeneralSettingsPanelState::take_finished_writes`); the AI pane's off-thread saves (runtime, build, EP/device, ORT guard reset)
  only after the write returned, over the state's completion channel (`PendingChanges`),
  drained on every shared-section draw and by `SharedSettingsPanels::take_landed_changes`
  (no draw; the launcher calls it every frame, so a write landing while a launcher-only tab
  or another page is shown is still reported); autostart (persisted by the supervisor worker) on
  the click, carrying the new value. A write is reported whether it succeeded or failed (the
  recheck re-reads the disk). The launcher forwards them to its warning rechecks; the studio
  ignores them.
- **Item badges are launcher-only.** `SharedSettingsPanels::draw` takes
  `warnings: Option<&WarningSet>`. The studio passes `None`, which must draw the exact
  pre-badge widget tree; every badged item goes through `settings_shared::with_item_badge`
  (or appends `item_warning_badge` inside an existing row), never a bespoke layout.
- No literal user-visible strings: `t!` / `tf!` / `tp!` only, and a stable `id_salt` on any
  localized label.
- Native-only pieces (ORT runtime, monitor list, backend subprocess) keep their
  `cfg(not(target_arch = "wasm32"))` gates INSIDE the files; the matching crates are
  declared in the target table of `Cargo.toml`.

## Editing map
- To add or change a settings warning (check, severity, badge), see `settings_warnings/`;
  to badge a new item or report a new `SettingChange` from a pane, see the pane file and
  `settings_shared.rs` (`with_item_badge`, `SharedSectionOutcome`).
- To change the storage-mode switch UI, see `storage_mode_setting.rs`; its job lifecycle,
  `storage_mode_job.rs`; which documents convert and in what order, `ms-project`'s
  `storage_mode.rs`.
- To add a settings section, see `settings_shared.rs` (`SettingsSectionId`, `sections_for`,
  `title_key`) and add both halves of the double interface in the new pane.
- To change what the Models pane shows or does, see `models_panel/MODULE_README.md`.
- To change what the large-model section shows or does, see `large_models_panel.rs` (the wire
  client and its types are `ms_local_ai::large_models`).
- To change how native builds are grouped or labelled, or the wording of a fallback reason, see
  `native_builds.rs` (and `settings_warnings/model.rs` `FallbackCause::label`); how a PyTorch
  build report is worded, `torch_build_text.rs`.
- To change what the AI pane offers or reports, see `ai_backend_panel/` (its editing map); which device ids
  an EP offers or what the capability probe gathers, `onnx_caps.rs`; how the backend process
  is started, watched or stopped (and what blocks a spawn), how a forwarded backend log record
  is formatted or drained into the process log, `ai_backend_supervisor.rs` (the wire itself is
  `ms_backend_ipc::remote_log`); what holds the backend while the Python environment is changed
  (lease, refusals, restore), `ai_backend_maintenance.rs` plus the worker's
  `apply_acquire_maintenance` / `apply_release_maintenance`.
- To change a persisted settings key, add the writer in `ms-config` first, then call it here.
- To change the tours, see `tutorial/` (`id.rs` for the stable keys, the per-surface step
  scripts live with their surfaces in the launcher).
